//! Local stdio and remote Streamable HTTP MCP client/runtime.
//!
//! Configured local/remote MCP servers from the merged raw config
//! (`config::base_config_for`) are started once per `(directory, name)`,
//! negotiated with a JSON-RPC handshake (`initialize` -> response ->
//! `notifications/initialized`), and cached with capability-gated paginated
//! `tools/list`, `resources/list`, `resources/templates/list` and
//! `prompts/list`. Local children use bounded framing/stderr/timeouts;
//! remote servers use bounded Streamable HTTP exchange with session tracking
//! and SSE parsing. Calls are multiplexed by unique JSON-RPC ids with
//! startup/catalog/execution timeouts; dead handles are respawned/reconnected
//! safely on the next `ensure`/call; explicit lifecycle hooks
//! (`connect_server`, `disconnect_server`, `remove_server`, `add_server`,
//! `shutdown_all`, `shutdown_for_directory`) clean up state.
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
use sha2::{Digest, Sha256};
use std::{
    collections::{BTreeMap, HashMap, HashSet, VecDeque},
    fmt::Write as _,
    io::{BufRead, BufReader, Read, Write},
    path::{Path, PathBuf},
    process::{Child, ChildStderr, ChildStdin, ChildStdout, Command, ExitStatus, Stdio},
    sync::{
        Arc, Condvar, LazyLock, Mutex, MutexGuard, OnceLock, Weak,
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
/// Pagination caps for catalog list methods.
const MAX_TOOL_PAGES: usize = 100;
const MAX_TOOLS: usize = 4096;
const MAX_RESOURCE_PAGES: usize = 100;
const MAX_RESOURCE_TEMPLATE_PAGES: usize = 100;
const MAX_PROMPT_PAGES: usize = 100;
const MAX_RESOURCES: usize = 4096;
const MAX_RESOURCE_TEMPLATES: usize = 2048;
const MAX_PROMPTS: usize = 2048;
/// Bounded content limits for `resources/read` and `prompts/get`.
pub const MAX_RESOURCE_URI_BYTES: usize = 8192;
pub const MAX_RESOURCE_CONTENT_BYTES: usize = 1024 * 1024;
const MAX_RESOURCE_CONTENT_PARTS: usize = 64;
const MAX_PROMPT_MESSAGES: usize = 256;
pub const MAX_PROMPT_CONTENT_BYTES: usize = 1024 * 1024;
const MAX_PROMPT_ARGUMENTS: usize = 64;
const MAX_PROMPT_ARGUMENT_BYTES: usize = 16 * 1024;
const MAX_RESOURCE_UPDATES: usize = 64;
/// Default phase timeouts (milliseconds), mirroring upstream defaults
/// (execution default kept to the documented 60 s sane default here).
const DEFAULT_STARTUP_MS: u64 = 30_000;
const DEFAULT_CATALOG_MS: u64 = 30_000;
const DEFAULT_EXECUTION_MS: u64 = 60_000;
/// Bounded startup grace callers (the prompt loop) use per step.
pub const DEFAULT_STARTUP_GRACE: Duration = Duration::from_millis(2_000);

const PROTOCOL_VERSION: &str = "2025-11-25";
const MODERN_PROTOCOL_VERSION: &str = "2026-07-28";
const EVENTS_EXTENSION: &str = "io.modelcontextprotocol/events";
const CLIENT_NAME: &str = "opencode-rust";
const CLIENT_VERSION: &str = env!("CARGO_PKG_VERSION");
const MAX_EVENT_PAGES: usize = 100;
const MAX_EVENTS: usize = 2048;
const MAX_EVENT_CURSOR_BYTES: usize = 4096;
const EVENT_REPLAY_DEFAULT_MS: u64 = 60 * 60 * 1000;
const EVENT_HEARTBEAT_DEFAULT: Duration = Duration::from_secs(90);
/// Modern `subscriptions/listen` reconnection bounds and cancellation slice.
const LISTEN_BACKOFF_INITIAL_MS: u64 = 1_000;
const LISTEN_BACKOFF_MAX_MS: u64 = 30_000;
const LISTEN_POLL: Duration = Duration::from_millis(50);
/// Coalescing listener queue bound (only fixed event kinds are retained).
const LISTEN_QUEUE_CAPACITY: usize = 16;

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
    /// Whether an active OAuth credential can authenticate this server
    /// (upstream `oauth !== false`).
    oauth_enabled: bool,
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

static MCP_CREDENTIAL_DB: OnceLock<Arc<crate::storage::Db>> = OnceLock::new();
static MCP_CREDENTIAL_BUS: OnceLock<crate::events::EventBus> = OnceLock::new();

/// Attach the server database so MCP OAuth token refresh can persist rotated
/// credentials and keep the process-wide active credential map current.
pub fn configure_credential_db(db: Arc<crate::storage::Db>) {
    let _ = MCP_CREDENTIAL_DB.set(db);
}

/// Attach the global event bus so OAuth credential removal publishes the
/// same `credential.updated`/`credential.switched` events as the credential
/// routes (upstream `Credential.remove`).
pub fn configure_credential_bus(bus: crate::events::EventBus) {
    let _ = MCP_CREDENTIAL_BUS.set(bus);
}

fn publish_credential_event(event_type: &str, integration_id: &str, credential_id: Option<&str>) {
    let Some(bus) = MCP_CREDENTIAL_BUS.get() else {
        return;
    };
    bus.publish(bus.envelope(
        event_type,
        None,
        json!({
            "integrationID": integration_id,
            "credentialID": credential_id.map_or(Value::Null, |id| Value::String(id.to_owned())),
        }),
    ));
}

fn mcp_server_headers(config: &RemoteServerConfig) -> Vec<(String, String)> {
    config.headers.iter().map(|(name, value)| (name.clone(), value.clone())).collect()
}

fn apply_mcp_bearer(headers: &mut reqwest::header::HeaderMap, token: Option<&str>) -> Result<(), String> {
    let Some(token) = token.filter(|token| !token.is_empty()) else {
        return Ok(());
    };
    if headers.contains_key(reqwest::header::AUTHORIZATION) {
        return Ok(());
    }
    let value = reqwest::header::HeaderValue::from_str(&format!("Bearer {token}"))
        .map_err(|_| "MCP OAuth access token is not a valid header value".to_string())?;
    headers.insert(reqwest::header::AUTHORIZATION, value);
    Ok(())
}

/// Build the HTTP headers shared by remote MCP event/listen streams:
/// configured headers, OAuth bearer (unless an Authorization header is
/// configured), JSON content type, accept, optional protocol version and
/// optional legacy session id.
fn build_mcp_stream_headers(
    server_name: &str,
    config: &RemoteServerConfig,
    bearer: Option<&str>,
    accept: &'static str,
    protocol_version: Option<&str>,
    session_id: Option<&str>,
) -> Result<reqwest::header::HeaderMap, String> {
    let mut headers = reqwest::header::HeaderMap::new();
    for (name, value) in &config.headers {
        let Ok(name) = reqwest::header::HeaderName::from_bytes(name.as_bytes()) else {
            return Err(format!("MCP server '{server_name}' has an invalid configured header name"));
        };
        let Ok(value) = reqwest::header::HeaderValue::from_str(value) else {
            return Err(format!("MCP server '{server_name}' has an invalid configured header value"));
        };
        headers.insert(name, value);
    }
    apply_mcp_bearer(&mut headers, bearer)?;
    headers.insert(
        reqwest::header::CONTENT_TYPE,
        reqwest::header::HeaderValue::from_static("application/json"),
    );
    headers.insert(reqwest::header::ACCEPT, reqwest::header::HeaderValue::from_static(accept));
    if let Some(version) = protocol_version.filter(|version| !version.is_empty()) {
        let Ok(value) = reqwest::header::HeaderValue::from_str(version) else {
            return Err(format!("MCP server '{server_name}' negotiated an invalid protocol version header"));
        };
        headers.insert(reqwest::header::HeaderName::from_static("mcp-protocol-version"), value);
    }
    if let Some(session_id) = session_id.filter(|session| !session.is_empty()) {
        let Ok(value) = reqwest::header::HeaderValue::from_str(session_id) else {
            return Err(format!("MCP server '{server_name}' returned an invalid session id header"));
        };
        headers.insert(reqwest::header::HeaderName::from_static("mcp-session-id"), value);
    }
    Ok(headers)
}

fn persist_refreshed_mcp_credential(
    credential_id: &str,
    original_value: &Value,
    tokens: &crate::oauth_flow::OAuthTokens,
) -> Option<String> {
    let Some(db) = MCP_CREDENTIAL_DB.get() else {
        return Some(tokens.access.clone());
    };
    let mut value = original_value.clone();
    value["access"] = Value::String(tokens.access.clone());
    if !tokens.refresh.is_empty() {
        value["refresh"] = Value::String(tokens.refresh.clone());
    }
    value["expires"] = json!(tokens.expires);
    if !value.get("metadata").is_some_and(Value::is_object) {
        value["metadata"] = json!({});
    }
    if let Some(metadata) = value.get_mut("metadata").and_then(Value::as_object_mut) {
        metadata.remove("rejected");
    }
    if let (Some(metadata), Some(extra)) = (
        value.get_mut("metadata").and_then(Value::as_object_mut),
        tokens.metadata.as_object(),
    ) {
        for (key, item) in extra {
            metadata.entry(key.clone()).or_insert_with(|| item.clone());
        }
    }
    if let Err(error) = db.update_credential_fields(credential_id, None, Some(&value)) {
        tracing::warn!("failed to persist refreshed MCP OAuth credential {credential_id}: {error:#}");
    }
    if let Ok(entries) = db.list_credentials() {
        crate::providers::apply_active_credentials(&entries);
    }
    Some(tokens.access.clone())
}

/// Invalidate a refused refresh in place: keep the row selected so no other
/// saved account takes over, but drop its tokens until a new sign-in replaces it.
fn invalidate_mcp_credential(credential_id: &str, integration_id: &str, original_value: &Value, drop_client: bool) {
    let Some(db) = MCP_CREDENTIAL_DB.get() else {
        return;
    };
    let mut value = original_value.clone();
    value["access"] = Value::String(String::new());
    value["refresh"] = Value::String(String::new());
    value["expires"] = json!(0);
    if !value.get("metadata").is_some_and(Value::is_object) {
        value["metadata"] = json!({});
    }
    if let Some(metadata) = value.get_mut("metadata").and_then(Value::as_object_mut) {
        metadata.insert("rejected".to_owned(), Value::Bool(true));
        if drop_client {
            metadata.remove("client");
        }
    }
    if let Err(error) = db.update_credential_fields(credential_id, None, Some(&value)) {
        tracing::warn!("failed to invalidate rejected MCP OAuth credential {credential_id}: {error:#}");
    }
    if let Ok(entries) = db.list_credentials() {
        crate::providers::apply_active_credentials(&entries);
    }
    if !integration_id.is_empty() {
        publish_credential_event("credential.updated", integration_id, Some(credential_id));
    }
}

/// Resolve the active OAuth bearer token for a remote MCP server, refreshing
/// within 30 seconds of expiry or after a server 401 when `force_refresh` is
/// set. Mirrors upstream `McpOAuth.connectProvider` token handling.
async fn resolve_mcp_oauth_token(server_name: &str, config: &RemoteServerConfig, force_refresh: bool) -> Option<String> {
    if !config.oauth_enabled {
        return None;
    }
    let integration_id = crate::routes_misc::mcp_integration_id(server_name, &config.url);
    let entry = crate::providers::active_credential_entry(&integration_id)?;
    let value = entry.get("value")?;
    if value.get("type").and_then(Value::as_str) != Some("oauth") {
        return None;
    }
    let credential_id = entry.get("id").and_then(Value::as_str)?;
    let access = value
        .get("access")
        .and_then(Value::as_str)
        .filter(|access| !access.is_empty())
        .map(str::to_owned);
    let refresh = value.get("refresh").and_then(Value::as_str).unwrap_or("");
    let expires = value.get("expires").and_then(Value::as_i64).unwrap_or(0);
    let now = crate::types::now_ms();
    // Upstream only refreshes ahead of expiry when the login saved discovery
    // state; otherwise the current token goes out and a 401 decides.
    let has_discovery = value.pointer("/metadata/discovery").is_some_and(Value::is_object);
    let needs_refresh = force_refresh || (has_discovery && expires <= now.saturating_add(30_000));
    if !needs_refresh {
        return access;
    }
    if refresh.is_empty() {
        // Upstream `onUnauthorized`: without a refresh token the current
        // credential stays and this attempt fails needing a new login.
        return if force_refresh { None } else { access };
    }
    let headers = mcp_server_headers(config);
    match crate::oauth_flow::refresh_mcp_credential(value, &config.url, &headers).await {
        Ok(tokens) => persist_refreshed_mcp_credential(credential_id, value, &tokens),
        Err(crate::oauth_flow::RefreshCredentialError::NoClient) => {
            if force_refresh {
                invalidate_mcp_credential(credential_id, &integration_id, value, false);
                None
            } else {
                access
            }
        }
        Err(crate::oauth_flow::RefreshCredentialError::Revoked { client }) => {
            if force_refresh {
                invalidate_mcp_credential(credential_id, &integration_id, value, client);
                None
            } else {
                access
            }
        }
        Err(crate::oauth_flow::RefreshCredentialError::Unavailable) => {
            if force_refresh {
                None
            } else {
                access
            }
        }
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

/// Negotiated server capabilities from the MCP `initialize` result.
/// Feature groups are enabled strictly from what the server advertised;
/// legacy initialize results without a `capabilities` object keep tools
/// enabled for backwards compatibility.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ServerCapabilities {
    pub tools: bool,
    pub tools_list_changed: bool,
    pub resources: bool,
    pub resources_subscribe: bool,
    pub resources_list_changed: bool,
    pub prompts: bool,
    pub prompts_list_changed: bool,
    pub logging: bool,
    pub completions: bool,
    pub apps: bool,
    pub events: bool,
}

impl ServerCapabilities {
    /// Stable diagnostic projection for status/capability surfaces.
    #[must_use]
    pub fn to_json(&self) -> Value {
        json!({
            "tools": self.tools,
            "toolsListChanged": self.tools_list_changed,
            "resources": self.resources,
            "resourcesSubscribe": self.resources_subscribe,
            "resourcesListChanged": self.resources_list_changed,
            "prompts": self.prompts,
            "promptsListChanged": self.prompts_list_changed,
            "logging": self.logging,
            "completions": self.completions,
            "apps": self.apps,
            "events": self.events,
        })
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ListKind {
    Tools,
    Resources,
    Prompts,
}

impl ListKind {
    fn notification_method(self) -> &'static str {
        match self {
            Self::Tools => "notifications/tools/list_changed",
            Self::Resources => "notifications/resources/list_changed",
            Self::Prompts => "notifications/prompts/list_changed",
        }
    }

    fn from_notification_method(method: &str) -> Option<Self> {
        [Self::Tools, Self::Resources, Self::Prompts]
            .into_iter()
            .find(|kind| kind.notification_method() == method)
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
struct ListKinds {
    tools: bool,
    resources: bool,
    prompts: bool,
}

impl ListKinds {
    fn from_capabilities(capabilities: &ServerCapabilities) -> Self {
        Self {
            tools: capabilities.tools && capabilities.tools_list_changed,
            resources: capabilities.resources && capabilities.resources_list_changed,
            prompts: capabilities.prompts && capabilities.prompts_list_changed,
        }
    }

    fn only(kind: ListKind) -> Self {
        match kind {
            ListKind::Tools => Self {
                tools: true,
                ..Self::default()
            },
            ListKind::Resources => Self {
                resources: true,
                ..Self::default()
            },
            ListKind::Prompts => Self {
                prompts: true,
                ..Self::default()
            },
        }
    }

    fn is_empty(self) -> bool {
        !(self.tools || self.resources || self.prompts)
    }

    fn contains(self, kind: ListKind) -> bool {
        match kind {
            ListKind::Tools => self.tools,
            ListKind::Resources => self.resources,
            ListKind::Prompts => self.prompts,
        }
    }

    fn filter_json(self) -> Value {
        let mut filter = serde_json::Map::new();
        if self.tools {
            filter.insert("toolsListChanged".to_string(), Value::Bool(true));
        }
        if self.resources {
            filter.insert("resourcesListChanged".to_string(), Value::Bool(true));
        }
        if self.prompts {
            filter.insert("promptsListChanged".to_string(), Value::Bool(true));
        }
        Value::Object(filter)
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
enum ListListenEvent {
    Ack,
    Changed(ListKind),
    Closed,
    Cancelled,
    Refused(String),
    Failed(String),
}

impl ListListenEvent {
    fn is_terminal(&self) -> bool {
        matches!(self, Self::Closed | Self::Cancelled | Self::Refused(_) | Self::Failed(_))
    }

    fn is_changed(&self) -> bool {
        matches!(self, Self::Changed(_))
    }
}

fn list_filter_flag(object: &serde_json::Map<String, Value>, key: &str) -> Option<bool> {
    match object.get(key) {
        None => Some(false),
        Some(Value::Bool(value)) => Some(*value),
        Some(_) => None,
    }
}

fn parse_list_filter(value: &Value) -> Option<ListKinds> {
    let object = value.as_object()?;
    Some(ListKinds {
        tools: list_filter_flag(object, "toolsListChanged")?,
        resources: list_filter_flag(object, "resourcesListChanged")?,
        prompts: list_filter_flag(object, "promptsListChanged")?,
    })
}

fn capability_present(value: Option<&Value>) -> bool {
    value.is_some_and(|value| !value.is_null() && value.as_bool() != Some(false))
}

fn capability_flag(caps: &serde_json::Map<String, Value>, group: &str, flag: &str) -> bool {
    caps.get(group)
        .and_then(Value::as_object)
        .and_then(|object| object.get(flag))
        .and_then(Value::as_bool)
        .unwrap_or(false)
}

fn parse_server_capabilities(init: &Value) -> Result<ServerCapabilities, String> {
    let Some(caps_value) = init.get("capabilities") else {
        // Older servers sometimes omit capabilities; keep tools enabled as
        // the pre-capability runtime did, but do not assume resources/prompts.
        return Ok(ServerCapabilities {
            tools: true,
            ..ServerCapabilities::default()
        });
    };
    let Some(caps) = caps_value.as_object() else {
        return Err("capabilities was not an object".to_string());
    };
    let apps = caps.get("experimental").and_then(Value::as_object).is_some_and(|object| {
        object.keys().any(|key| {
            let lower = key.to_ascii_lowercase();
            lower.contains("ui") || lower.contains("app")
        })
    }) || caps
        .get("extensions")
        .and_then(Value::as_object)
        .is_some_and(|object| object.keys().any(|key| key.to_ascii_lowercase().contains("ui")))
        || capability_present(caps.get("apps"));
    let events = caps
        .get("extensions")
        .and_then(Value::as_object)
        .is_some_and(|object| object.keys().any(|key| key == "io.modelcontextprotocol/events"));
    Ok(ServerCapabilities {
        tools: capability_present(caps.get("tools")),
        tools_list_changed: capability_flag(caps, "tools", "listChanged"),
        resources: capability_present(caps.get("resources")),
        resources_subscribe: capability_flag(caps, "resources", "subscribe"),
        resources_list_changed: capability_flag(caps, "resources", "listChanged"),
        prompts: capability_present(caps.get("prompts")),
        prompts_list_changed: capability_flag(caps, "prompts", "listChanged"),
        logging: capability_present(caps.get("logging")),
        completions: capability_present(caps.get("completions")),
        apps,
        events,
    })
}

fn valid_event_type(value: &Value) -> bool {
    let Some(object) = value.as_object() else {
        return false;
    };
    let Some(name) = object.get("name").and_then(Value::as_str) else {
        return false;
    };
    if name.is_empty() || name.len() > 256 {
        return false;
    }
    let Some(delivery) = object.get("delivery").and_then(Value::as_array) else {
        return false;
    };
    if delivery.is_empty() || !delivery.iter().all(|item| item.as_str().is_some_and(|mode| !mode.is_empty())) {
        return false;
    }
    if object.get("title").is_some_and(|value| !value.is_string()) {
        return false;
    }
    if object.get("description").is_some_and(|value| !value.is_string()) {
        return false;
    }
    matches!(object.get("inputSchema"), Some(Value::Object(_))) && matches!(object.get("payloadSchema"), Some(Value::Object(_)))
}

fn schema_type_matches(type_name: &str, value: &Value) -> bool {
    match type_name {
        "object" => value.is_object(),
        "array" => value.is_array(),
        "string" => value.is_string(),
        "number" => value.is_number(),
        "integer" => value.as_i64().is_some() || value.as_u64().is_some(),
        "boolean" => value.is_boolean(),
        "null" => value.is_null(),
        _ => true,
    }
}

fn schema_matches(schema: &Value, value: &Value) -> bool {
    let Some(schema_obj) = schema.as_object() else {
        return true;
    };
    if let Some(type_value) = schema_obj.get("type") {
        let type_ok = match type_value {
            Value::String(type_name) => schema_type_matches(type_name, value),
            Value::Array(types) => types
                .iter()
                .any(|item| item.as_str().is_some_and(|type_name| schema_type_matches(type_name, value))),
            _ => true,
        };
        if !type_ok {
            return false;
        }
    }
    if let Some(enum_values) = schema_obj.get("enum").and_then(Value::as_array)
        && !enum_values.iter().any(|candidate| candidate == value)
    {
        return false;
    }
    if let Some(const_value) = schema_obj.get("const")
        && const_value != value
    {
        return false;
    }
    if let Some(any_of) = schema_obj.get("anyOf").and_then(Value::as_array)
        && !any_of.iter().any(|branch| schema_matches(branch, value))
    {
        return false;
    }
    if let Some(one_of) = schema_obj.get("oneOf").and_then(Value::as_array) {
        let count = one_of.iter().filter(|branch| schema_matches(branch, value)).count();
        if count != 1 {
            return false;
        }
    }
    if let Some(not_schema) = schema_obj.get("not")
        && schema_matches(not_schema, value)
    {
        return false;
    }
    let has_object_constraints =
        schema_obj.contains_key("properties") || schema_obj.contains_key("required") || schema_obj.contains_key("additionalProperties");
    if let Some(object) = value.as_object() {
        if let Some(required) = schema_obj.get("required").and_then(Value::as_array) {
            for key in required.iter().filter_map(Value::as_str) {
                if !object.contains_key(key) {
                    return false;
                }
            }
        }
        let properties = schema_obj.get("properties").and_then(Value::as_object);
        if let Some(properties) = properties {
            for (key, property_schema) in properties {
                if let Some(property_value) = object.get(key)
                    && !schema_matches(property_schema, property_value)
                {
                    return false;
                }
            }
        }
        if schema_obj.get("additionalProperties") == Some(&Value::Bool(false)) {
            let allowed = properties;
            if object.keys().any(|key| allowed.is_none_or(|allowed| !allowed.contains_key(key))) {
                return false;
            }
        }
    } else if has_object_constraints {
        return false;
    }
    if let Some(items) = schema_obj.get("items") {
        match value.as_array() {
            Some(array) => {
                if !array.iter().all(|item| schema_matches(items, item)) {
                    return false;
                }
            }
            None if schema_obj.get("type").is_none() => return false,
            None => {}
        }
    }
    true
}

fn valid_event_timestamp(value: &str) -> bool {
    // Upstream ISO_8601:
    // ^\d{4}-(0[1-9]|1[0-2])-(0[1-9]|[12]\d|3[01])T([01]\d|2[0-3]):[0-5]\d(:[0-5]\d(\.\d+)?)?(Z|[+-](0\d|1[0-4]):[0-5]\d)$
    let bytes = value.as_bytes();
    if bytes.len() < 16 {
        return false;
    }
    let digits = |range: std::ops::Range<usize>| -> Option<u32> {
        let slice = value.get(range)?;
        if slice.bytes().all(|byte| byte.is_ascii_digit()) {
            slice.parse().ok()
        } else {
            None
        }
    };
    let Some(year) = digits(0..4) else { return false };
    let _ = year;
    if bytes[4] != b'-' || bytes[7] != b'-' || bytes[10] != b'T' || bytes[13] != b':' {
        return false;
    }
    let Some(month) = digits(5..7) else { return false };
    let Some(day) = digits(8..10) else { return false };
    let Some(hour) = digits(11..13) else { return false };
    let Some(minute) = digits(14..16) else { return false };
    if !(1..=12).contains(&month) || !(1..=31).contains(&day) || hour > 23 || minute > 59 {
        return false;
    }
    let mut index = 16;
    if bytes.get(index) == Some(&b':') {
        let Some(second) = digits(index + 1..index + 3) else { return false };
        if second > 59 {
            return false;
        }
        index += 3;
        if bytes.get(index) == Some(&b'.') {
            index += 1;
            let start = index;
            while bytes.get(index).is_some_and(u8::is_ascii_digit) {
                index += 1;
            }
            if index == start {
                return false;
            }
        }
    }
    match bytes.get(index) {
        Some(b'Z') => index + 1 == bytes.len(),
        Some(b'+') | Some(b'-') => {
            if bytes.len() != index + 6 || bytes.get(index + 3) != Some(&b':') {
                return false;
            }
            let Some(hours) = digits(index + 1..index + 3) else { return false };
            let Some(mins) = digits(index + 4..index + 6) else { return false };
            hours <= 14 && mins <= 59
        }
        _ => false,
    }
}

fn optional_cursor(value: Option<&Value>) -> Option<String> {
    match value {
        Some(Value::String(cursor)) if cursor.len() <= MAX_EVENT_CURSOR_BYTES => Some(cursor.clone()),
        _ => None,
    }
}

fn event_subscription_id(params: &Value) -> Option<u64> {
    let id = params
        .get("_meta")
        .and_then(Value::as_object)?
        .get("io.modelcontextprotocol/subscriptionId")?;
    match id {
        Value::Number(number) => number.as_u64(),
        Value::String(text) => text.parse::<u64>().ok(),
        _ => None,
    }
}

fn parse_event_error(error: &Value) -> (Option<i64>, String, Option<Value>) {
    let code = error.get("code").and_then(Value::as_i64);
    let message = error
        .get("message")
        .and_then(Value::as_str)
        .filter(|message| !message.is_empty())
        .unwrap_or("MCP event stream error")
        .to_owned();
    let data = error.get("data").filter(|data| !data.is_null()).cloned();
    (code, message, data)
}

fn parse_event_update(method: &str, params: &Value, expected_name: &str, payload_schema: &Value) -> Option<(McpEventStreamUpdate, bool)> {
    let kind = method.strip_prefix("notifications/events/")?;
    match kind {
        "active" => {
            let heartbeat_ok = params.get("heartbeatMs").and_then(Value::as_u64).is_some_and(|ms| ms > 0);
            if !heartbeat_ok {
                return None;
            }
            Some((
                McpEventStreamUpdate::Active {
                    cursor: optional_cursor(params.get("cursor")),
                    truncated: params.get("truncated").and_then(Value::as_bool).unwrap_or(false),
                },
                false,
            ))
        }
        "event" => {
            let id = params.get("eventId").and_then(Value::as_str)?.to_owned();
            let name = params.get("name").and_then(Value::as_str)?.to_owned();
            let timestamp = params.get("timestamp").and_then(Value::as_str)?.to_owned();
            let data = params.get("data")?.clone();
            if !data.is_object() || name != expected_name || !valid_event_timestamp(&timestamp) || !schema_matches(payload_schema, &data) {
                return None;
            }
            Some((
                McpEventStreamUpdate::Event {
                    id,
                    name,
                    timestamp,
                    data,
                    cursor: optional_cursor(params.get("cursor")),
                },
                false,
            ))
        }
        "heartbeat" => Some((
            McpEventStreamUpdate::Heartbeat {
                cursor: optional_cursor(params.get("cursor")),
            },
            false,
        )),
        "error" => {
            let error = params.get("error")?;
            let (code, message, data) = parse_event_error(error);
            Some((McpEventStreamUpdate::Error { code, message, data }, false))
        }
        "terminated" => {
            let error = params.get("error")?;
            let (code, message, data) = parse_event_error(error);
            Some((McpEventStreamUpdate::Terminated { code, message, data }, true))
        }
        _ => None,
    }
}

fn event_stream_process_json(
    value: &Value,
    expected_id: u64,
    expected_name: &str,
    payload_schema: &Value,
    tx: &tokio::sync::mpsc::UnboundedSender<McpEventStreamUpdate>,
) -> bool {
    match value {
        Value::Array(items) => items
            .iter()
            .any(|item| event_stream_process_json(item, expected_id, expected_name, payload_schema, tx)),
        Value::Object(object) => {
            if let Some(method) = object.get("method").and_then(Value::as_str) {
                if !method.starts_with("notifications/events/") {
                    return false;
                }
                let params = object.get("params").cloned().unwrap_or(Value::Null);
                if event_subscription_id(&params) != Some(expected_id) {
                    return false;
                }
                if params
                    .get("cursor")
                    .and_then(Value::as_str)
                    .is_some_and(|cursor| cursor.len() > MAX_EVENT_CURSOR_BYTES)
                {
                    let _ = tx.send(McpEventStreamUpdate::StreamError(
                        "The MCP server sent an oversized event cursor.".to_string(),
                    ));
                    return true;
                }
                if let Some((update, terminal)) = parse_event_update(method, &params, expected_name, payload_schema) {
                    let _ = tx.send(update);
                    return terminal;
                }
                return false;
            }
            let id_matches = match object.get("id") {
                Some(Value::Number(number)) => number.as_u64() == Some(expected_id),
                Some(Value::String(text)) => text == &expected_id.to_string(),
                _ => false,
            };
            if !id_matches {
                return false;
            }
            if let Some(error) = object.get("error").filter(|error| !error.is_null()) {
                let (code, message, _) = parse_event_error(error);
                let _ = tx.send(McpEventStreamUpdate::Rejected { code, message });
                return true;
            }
            if object.get("result").is_some() {
                let _ = tx.send(McpEventStreamUpdate::End);
                return true;
            }
            false
        }
        _ => false,
    }
}

const POLL_INTERVAL_FLOOR_MS: u64 = 3_000;
const EVENT_STREAM_REJECTED_CODES: [i64; 5] = [-32601, -32602, -32023, -32024, -32026];

struct PollEvent {
    id: String,
    name: String,
    timestamp: String,
    data: Value,
}

struct PollBatch {
    events: Vec<PollEvent>,
    cursor: Option<String>,
    truncated: bool,
    has_more: bool,
    next_poll_ms: u64,
}

fn parse_poll_result(value: &Value) -> Result<PollBatch, String> {
    let object = value
        .as_object()
        .ok_or_else(|| "MCP events/poll returned an invalid result".to_string())?;
    let raw_events = object
        .get("events")
        .and_then(Value::as_array)
        .ok_or_else(|| "MCP events/poll returned an invalid result".to_string())?;
    let mut events = Vec::with_capacity(raw_events.len());
    for raw in raw_events {
        let event = raw
            .as_object()
            .ok_or_else(|| "MCP events/poll returned an invalid event".to_string())?;
        let id = event
            .get("eventId")
            .and_then(Value::as_str)
            .ok_or_else(|| "MCP events/poll returned an invalid event".to_string())?
            .to_owned();
        let name = event
            .get("name")
            .and_then(Value::as_str)
            .ok_or_else(|| "MCP events/poll returned an invalid event".to_string())?
            .to_owned();
        let timestamp = event
            .get("timestamp")
            .and_then(Value::as_str)
            .filter(|timestamp| valid_event_timestamp(timestamp))
            .ok_or_else(|| "MCP events/poll returned an invalid event".to_string())?
            .to_owned();
        let data = event
            .get("data")
            .filter(|data| data.is_object())
            .cloned()
            .ok_or_else(|| "MCP events/poll returned an invalid event".to_string())?;
        events.push(PollEvent { id, name, timestamp, data });
    }
    let cursor = match object.get("cursor") {
        None | Some(Value::Null) => None,
        Some(Value::String(cursor)) if cursor.len() <= MAX_EVENT_CURSOR_BYTES => Some(cursor.clone()),
        _ => return Err("MCP events/poll returned an invalid cursor".to_string()),
    };
    let truncated = object
        .get("truncated")
        .and_then(Value::as_bool)
        .ok_or_else(|| "MCP events/poll returned an invalid result".to_string())?;
    let has_more = object
        .get("hasMore")
        .and_then(Value::as_bool)
        .ok_or_else(|| "MCP events/poll returned an invalid result".to_string())?;
    let next_poll_ms = object
        .get("nextPollMs")
        .and_then(Value::as_i64)
        .filter(|ms| *ms >= 0)
        .ok_or_else(|| "MCP events/poll returned an invalid result".to_string())? as u64;
    Ok(PollBatch {
        events,
        cursor,
        truncated,
        has_more,
        next_poll_ms,
    })
}

fn parse_rpc_error_string(message: &str) -> Option<(i64, String)> {
    let rest = message.strip_prefix("MCP error ")?;
    let (code, text) = rest.split_once(": ")?;
    Some((code.parse().ok()?, text.to_owned()))
}

#[allow(clippy::too_many_arguments)]
fn poll_event_loop(
    handle: Arc<ServerHandle>,
    subscription_id: u64,
    event_name: String,
    arguments: Option<Value>,
    initial_cursor: Option<String>,
    payload_schema: Value,
    tx: tokio::sync::mpsc::UnboundedSender<McpEventStreamUpdate>,
    cancel: Arc<AtomicBool>,
) {
    let mut cursor = initial_cursor.clone();
    let mut initial = true;
    loop {
        if cancel.load(Ordering::SeqCst) {
            break;
        }
        let mut params = json!({"name": event_name, "cursor": cursor.clone()});
        if let Some(arguments) = &arguments {
            params["arguments"] = arguments.clone();
        }
        if initial && initial_cursor.is_some() {
            params["maxAgeMs"] = json!(EVENT_REPLAY_DEFAULT_MS);
        }
        if handle.is_modern() {
            params = with_modern_meta(&params);
        }
        let timeout = handle.timeouts().catalog;
        let request_id = handle.next_id.fetch_add(1, Ordering::SeqCst);
        let result = if handle.is_remote() {
            handle.send_remote_rpc("events/poll", Some(&params), Some(request_id), timeout, Some(&cancel))
        } else {
            handle.request_with_cancel("events/poll", &params, timeout, Some(&cancel))
        };
        let value = match result {
            Ok(value) => value,
            Err(error) => {
                if cancel.load(Ordering::SeqCst) {
                    break;
                }
                if let Some((code, message)) = parse_rpc_error_string(&error)
                    && EVENT_STREAM_REJECTED_CODES.contains(&code)
                {
                    let _ = tx.send(McpEventStreamUpdate::Rejected { code: Some(code), message });
                } else {
                    let _ = tx.send(McpEventStreamUpdate::StreamError(format!(
                        "MCP server {} failed to poll events: {error}",
                        handle.name
                    )));
                }
                break;
            }
        };
        let batch = match parse_poll_result(&value) {
            Ok(batch) => batch,
            Err(error) => {
                let _ = tx.send(McpEventStreamUpdate::StreamError(error));
                break;
            }
        };
        let prior = cursor.clone();
        if initial || batch.truncated {
            let _ = tx.send(McpEventStreamUpdate::Active {
                cursor: if batch.events.is_empty() {
                    batch.cursor.clone()
                } else {
                    prior.clone()
                },
                truncated: batch.truncated,
            });
        }
        let last_index = batch.events.len().saturating_sub(1);
        for (index, event) in batch.events.iter().enumerate() {
            if event.name != event_name || !schema_matches(&payload_schema, &event.data) {
                continue;
            }
            let _ = tx.send(McpEventStreamUpdate::Event {
                id: event.id.clone(),
                name: event.name.clone(),
                timestamp: event.timestamp.clone(),
                data: event.data.clone(),
                cursor: if index == last_index { batch.cursor.clone() } else { prior.clone() },
            });
        }
        let _ = tx.send(McpEventStreamUpdate::Heartbeat {
            cursor: batch.cursor.clone(),
        });
        let progress = !batch.events.is_empty() || batch.cursor != prior;
        initial = false;
        cursor = batch.cursor;
        if !batch.has_more || !progress {
            let delay = Duration::from_millis(POLL_INTERVAL_FLOOR_MS.max(batch.next_poll_ms));
            let deadline = Instant::now() + delay;
            while Instant::now() < deadline {
                if cancel.load(Ordering::SeqCst) {
                    break;
                }
                let remaining = deadline.saturating_duration_since(Instant::now());
                thread::sleep(remaining.min(Duration::from_millis(25)));
            }
            if cancel.load(Ordering::SeqCst) {
                break;
            }
        }
    }
    lock(&handle.event_cancels).remove(&subscription_id);
}

fn request_id_matches(value: &Value, expected: u64) -> bool {
    match value {
        Value::Number(number) => number.as_u64() == Some(expected),
        Value::String(text) => text == &expected.to_string(),
        _ => false,
    }
}

fn json_rpc_id_matches(id: Option<&Value>, expected: u64) -> bool {
    id.is_some_and(|id| request_id_matches(id, expected))
}

fn listen_subscription_id(params: &Value) -> Option<u64> {
    event_subscription_id(params).or_else(|| match params.get("subscriptionId") {
        Some(Value::Number(number)) => number.as_u64(),
        Some(Value::String(text)) => text.parse::<u64>().ok(),
        _ => None,
    })
}

fn listen_notification_matches(params: Option<&Value>, expected_id: u64) -> bool {
    params.is_some_and(|params| listen_subscription_id(params) == Some(expected_id))
}

fn with_modern_listen_meta(kinds: ListKinds) -> Value {
    with_modern_meta(&json!({"notifications": kinds.filter_json()}))
}

/// Route one JSON-RPC value from a `subscriptions/listen` stream. Returns
/// true when the value belonged to this listen subscription and was consumed.
fn list_listen_process_json(value: &Value, expected_id: u64, emit: &mut dyn FnMut(ListListenEvent)) -> bool {
    match value {
        Value::Array(items) => {
            let mut consumed = false;
            for item in items {
                consumed |= list_listen_process_json(item, expected_id, &mut *emit);
            }
            consumed
        }
        Value::Object(object) => {
            if let Some(method) = object.get("method").and_then(Value::as_str) {
                let params = object.get("params");
                if matches!(method, "notifications/subscriptions/acknowledged" | "subscriptions/acknowledged") {
                    if !listen_notification_matches(params, expected_id) {
                        return false;
                    }
                    let Some(filter) = params.and_then(|params| params.get("notifications")) else {
                        return false;
                    };
                    if parse_list_filter(filter).is_none() {
                        return false;
                    }
                    emit(ListListenEvent::Ack);
                    return true;
                }
                if method == "notifications/cancelled" {
                    let Some(request_id) = params.and_then(|params| params.get("requestId")) else {
                        return false;
                    };
                    if !request_id_matches(request_id, expected_id) {
                        return false;
                    }
                    emit(ListListenEvent::Cancelled);
                    return true;
                }
                if let Some(kind) = ListKind::from_notification_method(method) {
                    if !listen_notification_matches(params, expected_id) {
                        return false;
                    }
                    emit(ListListenEvent::Changed(kind));
                    return true;
                }
                return false;
            }
            if !json_rpc_id_matches(object.get("id"), expected_id) {
                return false;
            }
            if let Some(error) = object.get("error").filter(|error| !error.is_null()) {
                emit(ListListenEvent::Refused(format_rpc_error(error)));
                return true;
            }
            if object.get("result").is_some() {
                emit(ListListenEvent::Closed);
                return true;
            }
            false
        }
        _ => false,
    }
}

fn event_active_heartbeat_ms(value: &Value) -> Option<u64> {
    if value.get("method").and_then(Value::as_str) != Some("notifications/events/active") {
        return None;
    }
    value.get("params")?.get("heartbeatMs")?.as_u64().filter(|ms| *ms > 0)
}

/// Convert arbitrary frame bytes to UTF-8, using SIMD validation on the common
/// valid path and `from_utf8_lossy`'s replacement behavior on malformed input.
fn lossy_string(bytes: &[u8]) -> String {
    match simdutf8::basic::from_utf8(bytes) {
        Ok(text) => text.to_owned(),
        Err(_) => String::from_utf8_lossy(bytes).into_owned(),
    }
}

struct LiveSseParser {
    line: Vec<u8>,
    data_lines: Vec<String>,
    data_bytes: usize,
}

impl LiveSseParser {
    fn new() -> Self {
        Self {
            line: Vec::new(),
            data_lines: Vec::new(),
            data_bytes: 0,
        }
    }

    fn on_line(&mut self, line: &str, out: &mut Vec<String>) -> Result<(), String> {
        if line.is_empty() {
            if !self.data_lines.is_empty() {
                let data = self.data_lines.join("\n");
                self.data_lines.clear();
                self.data_bytes = 0;
                if !data.trim().is_empty() && data.trim() != "[DONE]" {
                    out.push(data);
                }
            }
            return Ok(());
        }
        if line.starts_with(':') {
            return Ok(());
        }
        let (field, value) = match line.split_once(':') {
            Some((field, value)) => (field, value.strip_prefix(' ').unwrap_or(value)),
            None => (line, ""),
        };
        if field == "data" {
            self.data_bytes = self.data_bytes.saturating_add(value.len() + 1);
            if self.data_bytes > MAX_FRAME_BYTES {
                return Err(format!("MCP SSE event exceeded {MAX_FRAME_BYTES} bytes"));
            }
            self.data_lines.push(value.to_string());
        }
        Ok(())
    }

    fn feed(&mut self, bytes: &[u8], out: &mut Vec<String>) -> Result<(), String> {
        let mut start = 0usize;
        for pos in memchr::memchr_iter(b'\n', bytes) {
            let segment = &bytes[start..pos];
            if self.line.len().saturating_add(segment.len()) > MAX_FRAME_BYTES {
                return Err(format!("MCP SSE line exceeded {MAX_FRAME_BYTES} bytes"));
            }
            self.line.extend_from_slice(segment);
            if self.line.last() == Some(&b'\r') {
                self.line.pop();
            }
            let text = lossy_string(&self.line);
            self.line.clear();
            self.on_line(&text, out)?;
            start = pos + 1;
        }
        let tail = &bytes[start..];
        if !tail.is_empty() {
            if self.line.len().saturating_add(tail.len()) > MAX_FRAME_BYTES {
                return Err(format!("MCP SSE line exceeded {MAX_FRAME_BYTES} bytes"));
            }
            self.line.extend_from_slice(tail);
        }
        Ok(())
    }

    fn finish(&mut self, out: &mut Vec<String>) -> Result<(), String> {
        if !self.line.is_empty() {
            if self.line.last() == Some(&b'\r') {
                self.line.pop();
            }
            let text = lossy_string(&self.line);
            self.line.clear();
            self.on_line(&text, out)?;
        }
        self.on_line("", out)
    }
}

#[allow(clippy::too_many_arguments)]
async fn remote_event_stream_loop(
    config: RemoteServerConfig,
    server_name: String,
    server_label: String,
    protocol_version: Option<String>,
    body: Value,
    expected_id: u64,
    open_timeout: Duration,
    expected_name: String,
    payload_schema: Value,
    tx: tokio::sync::mpsc::UnboundedSender<McpEventStreamUpdate>,
    cancel: Arc<AtomicBool>,
) {
    let fail = |message: String| {
        let _ = tx.send(McpEventStreamUpdate::StreamError(message));
    };
    let client = match crate::client_builder().redirect(reqwest::redirect::Policy::limited(10)).build() {
        Ok(client) => client,
        Err(error) => {
            fail(format!(
                "failed to initialize HTTP client for MCP server '{server_name}': {}",
                sanitize_error_text(&error.to_string())
            ));
            return;
        }
    };
    let started = Instant::now();
    let mut bearer = resolve_mcp_oauth_token(&server_name, &config, false).await;
    let mut retried_auth = false;
    let response = loop {
        let headers = match build_mcp_stream_headers(
            &server_name,
            &config,
            bearer.as_deref(),
            "text/event-stream",
            protocol_version.as_deref(),
            None,
        ) {
            Ok(headers) => headers,
            Err(message) => {
                fail(message);
                return;
            }
        };
        let request = client.post(&config.url).headers(headers).json(&body).send();
        tokio::pin!(request);
        let response = loop {
            if cancel.load(Ordering::SeqCst) {
                return;
            }
            let remaining = open_timeout.saturating_sub(started.elapsed());
            if remaining.is_zero() {
                let _ = tx.send(McpEventStreamUpdate::Rejected {
                    code: None,
                    message: format!(
                        "MCP request events/stream to '{server_name}' timed out after {} ms",
                        open_timeout.as_millis()
                    ),
                });
                return;
            }
            tokio::select! {
                result = &mut request => break result,
                () = tokio::time::sleep(remaining.min(Duration::from_millis(100))) => {}
            }
        };
        match response {
            Ok(response) => {
                let status = response.status().as_u16();
                if matches!(status, 401 | 403) && bearer.is_some() && !retried_auth {
                    retried_auth = true;
                    if let Some(refreshed) = resolve_mcp_oauth_token(&server_name, &config, true).await {
                        bearer = Some(refreshed);
                        continue;
                    }
                }
                break response;
            }
            Err(error) => {
                let message = if error.is_connect() {
                    format!("MCP server '{server_name}' connection failed while opening events/stream")
                } else {
                    format!(
                        "MCP request events/stream to '{server_name}' failed: {}",
                        sanitize_error_text(&error.without_url().to_string())
                    )
                };
                let _ = tx.send(McpEventStreamUpdate::StreamError(message));
                return;
            }
        }
    };
    let mut response = response;
    let status = response.status();
    if !status.is_success() {
        let bytes = read_bounded_body_async(&mut response, MAX_FRAME_BYTES).await.unwrap_or_default();
        if let Some(error) = parse_rpc_error_from_body(&bytes) {
            let (code, message, _) = parse_event_error(&error);
            let _ = tx.send(McpEventStreamUpdate::Rejected { code, message });
        } else {
            let _ = tx.send(McpEventStreamUpdate::Rejected {
                code: None,
                message: format!("MCP server '{server_name}' returned HTTP {} for events/stream", status.as_u16()),
            });
        }
        return;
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
    if content_type == "application/json" || content_type.ends_with("+json") {
        let bytes = match read_bounded_body_async(&mut response, MAX_FRAME_BYTES).await {
            Ok(bytes) => bytes,
            Err(error) => {
                fail(format!("MCP events/stream response read failed: {error}"));
                return;
            }
        };
        match serde_json::from_slice::<Value>(&bytes) {
            Ok(value) => {
                if !event_stream_process_json(&value, expected_id, &expected_name, &payload_schema, &tx) {
                    let _ = tx.send(McpEventStreamUpdate::End);
                }
            }
            Err(_) => fail(format!("MCP server '{server_name}' returned invalid JSON for events/stream")),
        }
        return;
    }
    if content_type != "text/event-stream" {
        fail(format!(
            "MCP server '{server_name}' returned unsupported content-type '{}' for events/stream",
            sanitize_error_text(&content_type)
        ));
        return;
    }
    let mut parser = LiveSseParser::new();
    let mut silence = EVENT_HEARTBEAT_DEFAULT;
    let mut deadline = Instant::now() + silence;
    loop {
        if cancel.load(Ordering::SeqCst) {
            return;
        }
        let now = Instant::now();
        if now >= deadline {
            let _ = tx.send(McpEventStreamUpdate::StreamError(format!(
                "MCP server {server_name} stopped sending event stream heartbeats"
            )));
            return;
        }
        let wait = (deadline - now).min(Duration::from_millis(100));
        let chunk_result = tokio::time::timeout(wait, response.chunk()).await;
        match chunk_result {
            Err(_) => continue,
            Ok(Err(error)) => {
                let _ = tx.send(McpEventStreamUpdate::StreamError(format!(
                    "MCP event stream read for {server_label} failed: {}",
                    sanitize_error_text(&error.without_url().to_string())
                )));
                return;
            }
            Ok(Ok(None)) => {
                let mut data_frames = Vec::new();
                if let Err(error) = parser.finish(&mut data_frames) {
                    let _ = tx.send(McpEventStreamUpdate::StreamError(error));
                    return;
                }
                let mut terminal = false;
                for data in data_frames {
                    if let Ok(value) = serde_json::from_str::<Value>(&data) {
                        if event_stream_process_json(&value, expected_id, &expected_name, &payload_schema, &tx) {
                            terminal = true;
                        }
                    }
                }
                if !terminal {
                    let _ = tx.send(McpEventStreamUpdate::End);
                }
                return;
            }
            Ok(Ok(Some(chunk))) => {
                let mut data_frames = Vec::new();
                if let Err(error) = parser.feed(&chunk, &mut data_frames) {
                    let _ = tx.send(McpEventStreamUpdate::StreamError(error));
                    return;
                }
                deadline = Instant::now() + silence;
                let mut terminal = false;
                for data in data_frames {
                    if let Ok(value) = serde_json::from_str::<Value>(&data) {
                        if let Some(ms) = event_active_heartbeat_ms(&value) {
                            silence = Duration::from_millis(ms.saturating_mul(3));
                            deadline = Instant::now() + silence;
                        }
                        if event_stream_process_json(&value, expected_id, &expected_name, &payload_schema, &tx) {
                            terminal = true;
                        }
                    }
                }
                if terminal {
                    return;
                }
            }
        }
    }
}

fn list_listen_process_frame(value: &Value, expected_id: u64, queue: &ListListenQueue) -> Option<bool> {
    let mut terminal = false;
    let consumed = {
        let mut emit = |event: ListListenEvent| {
            if matches!(
                &event,
                ListListenEvent::Closed | ListListenEvent::Cancelled | ListListenEvent::Refused(_)
            ) {
                terminal = true;
            }
            queue.push(event);
        };
        list_listen_process_json(value, expected_id, &mut emit)
    };
    consumed.then_some(terminal)
}

#[allow(clippy::too_many_arguments)]
async fn remote_listen_stream_loop(
    config: RemoteServerConfig,
    server_name: String,
    session_id: Option<String>,
    protocol_version: Option<String>,
    body: Value,
    expected_id: u64,
    open_timeout: Duration,
    queue: Arc<ListListenQueue>,
    cancel: Arc<AtomicBool>,
) {
    let fail = |message: String| {
        queue.push(ListListenEvent::Failed(message));
    };
    let client = match crate::client_builder().redirect(reqwest::redirect::Policy::limited(10)).build() {
        Ok(client) => client,
        Err(error) => {
            fail(format!(
                "failed to initialize HTTP client for MCP server '{server_name}': {}",
                sanitize_error_text(&error.to_string())
            ));
            return;
        }
    };
    let started = Instant::now();
    let mut bearer = resolve_mcp_oauth_token(&server_name, &config, false).await;
    let mut retried_auth = false;
    let response = loop {
        let headers = match build_mcp_stream_headers(
            &server_name,
            &config,
            bearer.as_deref(),
            "application/json, text/event-stream",
            protocol_version.as_deref(),
            session_id.as_deref(),
        ) {
            Ok(headers) => headers,
            Err(message) => {
                fail(message);
                return;
            }
        };
        let request = client.post(&config.url).headers(headers).json(&body).send();
        tokio::pin!(request);
        let response = loop {
            if cancel.load(Ordering::SeqCst) {
                return;
            }
            let remaining = open_timeout.saturating_sub(started.elapsed());
            if remaining.is_zero() {
                queue.push(ListListenEvent::Failed(format!(
                    "MCP subscriptions/listen to '{server_name}' timed out after {} ms",
                    open_timeout.as_millis()
                )));
                return;
            }
            tokio::select! {
                result = &mut request => break result,
                () = tokio::time::sleep(remaining.min(LISTEN_POLL)) => {}
            }
        };
        match response {
            Ok(response) => {
                let status = response.status().as_u16();
                if matches!(status, 401 | 403) && bearer.is_some() && !retried_auth {
                    retried_auth = true;
                    if let Some(refreshed) = resolve_mcp_oauth_token(&server_name, &config, true).await {
                        bearer = Some(refreshed);
                        continue;
                    }
                }
                break response;
            }
            Err(error) => {
                if cancel.load(Ordering::SeqCst) {
                    return;
                }
                let message = if error.is_connect() {
                    format!("MCP server '{server_name}' connection failed while opening subscriptions/listen")
                } else {
                    format!(
                        "MCP subscriptions/listen to '{server_name}' failed: {}",
                        sanitize_error_text(&error.without_url().to_string())
                    )
                };
                queue.push(ListListenEvent::Failed(message));
                return;
            }
        }
    };
    let mut response = response;
    let status = response.status();
    if !status.is_success() {
        let bytes = read_bounded_body_async(&mut response, MAX_FRAME_BYTES).await.unwrap_or_default();
        if cancel.load(Ordering::SeqCst) {
            return;
        }
        if let Some(error) = parse_rpc_error_from_body(&bytes) {
            queue.push(ListListenEvent::Refused(format_rpc_error(&error)));
        } else {
            let message = format!(
                "MCP server '{server_name}' returned HTTP {} for subscriptions/listen",
                status.as_u16()
            );
            if status.is_client_error() {
                queue.push(ListListenEvent::Refused(message));
            } else {
                queue.push(ListListenEvent::Failed(message));
            }
        }
        return;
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
    if content_type == "application/json" || content_type.ends_with("+json") {
        let bytes = match read_bounded_body_async(&mut response, MAX_FRAME_BYTES).await {
            Ok(bytes) => bytes,
            Err(error) => {
                fail(format!("MCP subscriptions/listen response read failed: {error}"));
                return;
            }
        };
        if cancel.load(Ordering::SeqCst) {
            return;
        }
        let value: Value = match serde_json::from_slice(&bytes) {
            Ok(value) => value,
            Err(_) => {
                fail(format!("MCP server '{server_name}' returned invalid JSON for subscriptions/listen"));
                return;
            }
        };
        match list_listen_process_frame(&value, expected_id, &queue) {
            Some(true) => {}
            Some(false) => fail(format!("MCP server '{server_name}' ended subscriptions/listen without a result")),
            None => fail(format!(
                "MCP server '{server_name}' returned no JSON-RPC response for subscriptions/listen"
            )),
        }
        return;
    }
    if content_type != "text/event-stream" {
        fail(format!(
            "MCP server '{server_name}' returned unsupported content-type '{}' for subscriptions/listen",
            sanitize_error_text(&content_type)
        ));
        return;
    }
    let mut parser = LiveSseParser::new();
    loop {
        if cancel.load(Ordering::SeqCst) {
            return;
        }
        match tokio::time::timeout(LISTEN_POLL, response.chunk()).await {
            Err(_) => continue,
            Ok(Err(error)) => {
                if cancel.load(Ordering::SeqCst) {
                    return;
                }
                queue.push(ListListenEvent::Failed(format!(
                    "MCP subscriptions/listen stream read for '{server_name}' failed: {}",
                    sanitize_error_text(&error.without_url().to_string())
                )));
                return;
            }
            Ok(Ok(None)) => {
                let mut data_frames = Vec::new();
                if let Err(error) = parser.finish(&mut data_frames) {
                    queue.push(ListListenEvent::Failed(error));
                    return;
                }
                let mut terminal = false;
                for data in data_frames {
                    if let Ok(value) = serde_json::from_str::<Value>(&data)
                        && list_listen_process_frame(&value, expected_id, &queue) == Some(true)
                    {
                        terminal = true;
                        break;
                    }
                }
                if !terminal {
                    queue.push(ListListenEvent::Failed(format!(
                        "MCP subscriptions/listen stream for '{server_name}' ended before a response"
                    )));
                }
                return;
            }
            Ok(Ok(Some(chunk))) => {
                let mut data_frames = Vec::new();
                if let Err(error) = parser.feed(&chunk, &mut data_frames) {
                    queue.push(ListListenEvent::Failed(error));
                    return;
                }
                for data in data_frames {
                    if let Ok(value) = serde_json::from_str::<Value>(&data)
                        && list_listen_process_frame(&value, expected_id, &queue) == Some(true)
                    {
                        return;
                    }
                }
            }
        }
    }
}

struct ListListenQueue {
    state: Mutex<ListListenQueueState>,
    cv: Condvar,
}

struct ListListenQueueState {
    events: VecDeque<ListListenEvent>,
    closed: bool,
}

impl ListListenQueue {
    fn new() -> Self {
        Self {
            state: Mutex::new(ListListenQueueState {
                events: VecDeque::new(),
                closed: false,
            }),
            cv: Condvar::new(),
        }
    }

    fn push(&self, event: ListListenEvent) {
        let mut state = lock(&self.state);
        if state.closed {
            return;
        }
        if (event.is_changed() || matches!(&event, ListListenEvent::Ack)) && state.events.contains(&event) {
            return;
        }
        if event.is_terminal() && state.events.iter().any(|queued| queued.is_terminal()) {
            return;
        }
        while state.events.len() >= LISTEN_QUEUE_CAPACITY {
            if let Some(position) = state.events.iter().position(ListListenEvent::is_changed) {
                state.events.remove(position);
            } else {
                return;
            }
        }
        state.events.push_back(event);
        self.cv.notify_all();
    }

    fn pop_timeout(&self, timeout: Duration) -> Option<ListListenEvent> {
        let mut state = lock(&self.state);
        if state.events.is_empty() && !state.closed {
            let (guard, _) = self
                .cv
                .wait_timeout(state, timeout)
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            state = guard;
        }
        state.events.pop_front()
    }

    fn close(&self) {
        let mut state = lock(&self.state);
        state.closed = true;
        self.cv.notify_all();
    }
}

struct ListListenAttempt {
    id: u64,
    events: Arc<ListListenQueue>,
    cancel: Arc<AtomicBool>,
    remote: bool,
}

struct Inner {
    phase: Phase,
    modern: bool,
    capabilities: ServerCapabilities,
    tools: Arc<Vec<Value>>,
    tools_dirty: bool,
    resources: Vec<Value>,
    resource_templates: Vec<Value>,
    resources_dirty: bool,
    prompts: Vec<Value>,
    prompts_dirty: bool,
    resource_updates: Vec<Value>,
    pending: HashMap<u64, mpsc::SyncSender<Result<Value, String>>>,
}

struct RemoteRuntime {
    session_id: Mutex<Option<String>>,
    protocol_version: Mutex<Option<String>>,
}

struct LocalEventSub {
    tx: tokio::sync::mpsc::UnboundedSender<McpEventStreamUpdate>,
    expected_name: String,
    payload_schema: Value,
    activity: Arc<Mutex<Instant>>,
    silence: Arc<Mutex<Duration>>,
}

enum EventCancel {
    Local,
    Remote(Arc<AtomicBool>),
    Poll(Arc<AtomicBool>),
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
    event_subs: Mutex<HashMap<u64, LocalEventSub>>,
    event_cancels: Mutex<HashMap<u64, EventCancel>>,
    listen_attempt: Mutex<Option<ListListenAttempt>>,
    listen_stopped: AtomicBool,
}

/// Upstream stdio transport capacity: a child that stops reading stdin must
/// not make the host queue unbounded frames.
const WRITER_QUEUE_CAPACITY: usize = 64;

/// One update delivered by an MCP `events/stream` connection.
#[derive(Debug, Clone, PartialEq)]
pub enum McpEventStreamUpdate {
    Active {
        cursor: Option<String>,
        truncated: bool,
    },
    Event {
        id: String,
        name: String,
        timestamp: String,
        data: Value,
        cursor: Option<String>,
    },
    Heartbeat {
        cursor: Option<String>,
    },
    Error {
        code: Option<i64>,
        message: String,
        data: Option<Value>,
    },
    Terminated {
        code: Option<i64>,
        message: String,
        data: Option<Value>,
    },
    Rejected {
        code: Option<i64>,
        message: String,
    },
    End,
    StreamError(String),
}

/// Live MCP event stream handle. Dropping it cancels the underlying
/// `events/stream` request (stdio cancellation notification or closing the
/// HTTP response stream).
pub struct McpEventStream {
    handle: Arc<ServerHandle>,
    request_id: u64,
    rx: tokio::sync::mpsc::UnboundedReceiver<McpEventStreamUpdate>,
    closed: bool,
}

impl McpEventStream {
    pub async fn recv(&mut self) -> Option<McpEventStreamUpdate> {
        self.rx.recv().await
    }

    pub fn close(&mut self) {
        if !self.closed {
            self.closed = true;
            self.handle.cancel_event_stream(self.request_id);
        }
    }
}

impl Drop for McpEventStream {
    fn drop(&mut self) {
        self.close();
    }
}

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

fn base_timeouts_for_dir(dir: &str) -> McpTimeouts {
    let cfg = crate::config::base_config_for_shared(dir);
    let mcp = cfg.get("mcp").and_then(Value::as_object);
    mcp.map_or_else(McpTimeouts::default, |m| top_level_timeouts(&cfg, m))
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
        oauth_enabled: server.get("oauth").and_then(Value::as_bool) != Some(false),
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
    let cfg = crate::config::base_config_for_shared(dir);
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
/// excluding tombstoned entries. Used for force-connect details.
fn raw_configured_entry(dir: &str, name: &str) -> Option<Value> {
    let key = (dir.to_string(), name.to_string());
    if lock(&*TOMBSTONES).contains(&key) {
        return None;
    }
    if let Some(value) = lock(&*OVERRIDES).get(&key).cloned() {
        return Some(value);
    }
    let cfg = crate::config::base_config_for_shared(dir);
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

fn is_method_not_found_error(error: &str) -> bool {
    error.contains("-32601") || error.to_ascii_lowercase().contains("method not found")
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
        if let Some(pos) = memchr::memchr(b'\n', available) {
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

fn with_modern_meta(params: &Value) -> Value {
    let mut out = if params.is_object() { params.clone() } else { json!({}) };
    if let Some(object) = out.as_object_mut() {
        let meta = object.entry("_meta".to_string()).or_insert_with(|| json!({}));
        if !meta.is_object() {
            *meta = json!({});
        }
        if let Some(meta_obj) = meta.as_object_mut() {
            meta_obj
                .entry("io.modelcontextprotocol/protocolVersion".to_string())
                .or_insert_with(|| json!(MODERN_PROTOCOL_VERSION));
        }
    }
    out
}

fn mix_listen_seed(mut value: u64) -> u64 {
    value = value.wrapping_add(0x9e37_79b9_7f4a_7c15);
    let mut mixed = value;
    mixed = (mixed ^ (mixed >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
    mixed = (mixed ^ (mixed >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
    mixed ^ (mixed >> 31)
}

fn listen_jitter_seed(name: &str, id: u64) -> u64 {
    let mut seed = id ^ (u64::from(std::process::id()) << 32);
    for byte in name.bytes() {
        seed = seed.rotate_left(5) ^ u64::from(byte);
        seed = seed.wrapping_mul(0x0000_0100_0000_01b3);
    }
    seed
}

fn listen_backoff_delay(attempt: u32, jitter_seed: u64) -> Duration {
    let exponent = attempt.min(20);
    let base_ms = LISTEN_BACKOFF_INITIAL_MS
        .saturating_mul(1u64 << exponent)
        .min(LISTEN_BACKOFF_MAX_MS);
    let jitter_span = base_ms / 2;
    let jitter = mix_listen_seed(jitter_seed ^ u64::from(attempt)) % (jitter_span + 1);
    Duration::from_millis(base_ms - jitter_span + jitter)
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
                modern: false,
                capabilities: ServerCapabilities::default(),
                tools: Arc::new(Vec::new()),
                tools_dirty: false,
                resources: Vec::new(),
                resource_templates: Vec::new(),
                resources_dirty: false,
                prompts: Vec::new(),
                prompts_dirty: false,
                resource_updates: Vec::new(),
                pending: HashMap::new(),
            }),
            cv: Condvar::new(),
            next_id: AtomicU64::new(1),
            child: Mutex::new(None),
            writer_tx: Mutex::new(None),
            stderr_tail: Arc::new(Mutex::new(String::new())),
            remote,
            event_subs: Mutex::new(HashMap::new()),
            event_cancels: Mutex::new(HashMap::new()),
            listen_attempt: Mutex::new(None),
            listen_stopped: AtomicBool::new(false),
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

    fn is_modern(&self) -> bool {
        lock(&self.inner).modern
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
        let modern_params = self.is_modern().then(|| with_modern_meta(params));
        let params = modern_params.as_ref().unwrap_or(params);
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
                    let client = match crate::client_builder().redirect(reqwest::redirect::Policy::limited(10)).build() {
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
                                resources_changed: false,
                                prompts_changed: false,
                                resource_updates: Vec::new(),
                            };
                        }
                    };
                    let timeout_exchange = RemoteExchange {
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
                        resources_changed: false,
                        prompts_changed: false,
                        resource_updates: Vec::new(),
                    };
                    let bearer = resolve_mcp_oauth_token(&server_name, &config, false).await;
                    let mut outcome = match tokio::time::timeout(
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
                            bearer.as_deref(),
                        ),
                    )
                    .await
                    {
                        Ok(outcome) => outcome,
                        Err(_) => timeout_exchange,
                    };
                    let auth_failed = matches!(
                        &outcome.result,
                        Err(failure) if failure.message.contains("authentication failed")
                    );
                    if bearer.is_some()
                        && auth_failed
                        && let Some(refreshed) = resolve_mcp_oauth_token(&server_name, &config, true).await
                    {
                        outcome = match tokio::time::timeout(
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
                                Some(refreshed.as_str()),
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
                                resources_changed: false,
                                prompts_changed: false,
                                resource_updates: Vec::new(),
                            },
                        };
                    }
                    outcome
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
                    resources_changed: false,
                    prompts_changed: false,
                    resource_updates: Vec::new(),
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
        if outcome.resources_changed {
            self.mark_resources_dirty();
        }
        if outcome.prompts_changed {
            self.mark_prompts_dirty();
        }
        for update in &outcome.resource_updates {
            self.record_resource_update(update.clone());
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

    fn stop_process(&self, cancellation_queued: bool) {
        // Own the child before closing stdin so EOF on the reader cannot
        // race us to kill the process while the writer drains its queue.
        let child = self.take_child();
        drop(lock(&self.writer_tx).take());
        let Some(mut child) = child else {
            return;
        };
        if cancellation_queued {
            // A successful send_frame only enqueues the notification. Let
            // cooperative servers consume it and exit on EOF, but never
            // wait indefinitely on a blocked writer or unresponsive child.
            let deadline = Instant::now() + Duration::from_millis(150);
            while Instant::now() < deadline {
                match child.try_wait() {
                    Ok(Some(_)) => return,
                    Ok(None) => thread::sleep(Duration::from_millis(5)),
                    Err(_) => break,
                }
            }
        }
        terminate_child_tree(&mut child);
    }

    fn stop_child_with_status(&self) -> Option<ExitStatus> {
        let mut child = self.take_child()?;
        terminate_child_tree(&mut child)
    }

    #[allow(clippy::needless_pass_by_value)]
    fn fail_common(&self, error: String, dead: bool) -> bool {
        let mut inner = lock(&self.inner);
        // A catalog refresh can fail because stop_handle just cancelled
        // its pending request. Shutdown already owns cleanup in this phase;
        // racing it here would kill the child before cancellation drains.
        if matches!(inner.phase, Phase::Disconnected) {
            return false;
        }
        let active = inner.phase.is_active();
        if active {
            inner.phase = if dead {
                Phase::Dead(error.clone())
            } else {
                Phase::Failed(error.clone())
            };
            inner.tools = Arc::new(Vec::new());
            inner.tools_dirty = false;
            inner.resources.clear();
            inner.resource_templates.clear();
            inner.resources_dirty = false;
            inner.prompts.clear();
            inner.prompts_dirty = false;
        }
        let pending = std::mem::take(&mut inner.pending);
        drop(inner);
        self.stop_list_listener();
        self.clear_event_streams(&error);
        for (_, tx) in pending {
            let _ = tx.send(Err(error.clone()));
        }
        self.cv.notify_all();
        self.stop_process(false);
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

    fn mark_resources_dirty(&self) {
        let mut inner = lock(&self.inner);
        if inner.phase.is_active() {
            inner.resources_dirty = true;
        }
    }

    fn mark_prompts_dirty(&self) {
        let mut inner = lock(&self.inner);
        if inner.phase.is_active() {
            inner.prompts_dirty = true;
        }
    }

    fn record_resource_update(&self, params: Value) {
        let mut inner = lock(&self.inner);
        if !inner.phase.is_active() {
            return;
        }
        if inner.resource_updates.len() >= MAX_RESOURCE_UPDATES {
            inner.resource_updates.remove(0);
        }
        inner.resource_updates.push(params);
    }

    fn capabilities_snapshot(&self) -> ServerCapabilities {
        lock(&self.inner).capabilities.clone()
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

    fn listen_should_continue(&self) -> bool {
        !self.listen_stopped.load(Ordering::SeqCst) && matches!(self.phase(), Phase::Connected)
    }

    /// Returns true if the local writer accepted a cancellation notification.
    fn stop_list_listener(&self) -> bool {
        let attempt = {
            let mut slot = lock(&self.listen_attempt);
            self.listen_stopped.store(true, Ordering::SeqCst);
            slot.take()
        };
        if let Some(attempt) = attempt {
            attempt.cancel.store(true, Ordering::SeqCst);
            attempt.events.close();
            if !attempt.remote {
                let frame = json!({
                    "jsonrpc": "2.0",
                    "method": "notifications/cancelled",
                    "params": {"requestId": attempt.id},
                });
                return self.send_frame(&frame).is_ok();
            }
        }
        false
    }

    fn clear_listen_attempt(&self, id: u64) {
        let mut attempt = lock(&self.listen_attempt);
        if attempt.as_ref().is_some_and(|attempt| attempt.id == id) {
            *attempt = None;
        }
    }

    fn mark_list_kinds_dirty(&self, kinds: ListKinds) {
        let mut inner = lock(&self.inner);
        if inner.phase.is_active() {
            inner.tools_dirty |= kinds.tools;
            inner.resources_dirty |= kinds.resources;
            inner.prompts_dirty |= kinds.prompts;
        }
    }

    fn route_listen_json(&self, value: &Value) -> bool {
        let active = lock(&self.listen_attempt)
            .as_ref()
            .map(|attempt| (attempt.id, Arc::clone(&attempt.events)));
        let Some((id, events)) = active else {
            return false;
        };
        let mut emit = |event: ListListenEvent| events.push(event);
        list_listen_process_json(value, id, &mut emit)
    }

    fn spawn_remote_listen_attempt(
        &self,
        id: u64,
        kinds: ListKinds,
        events: Arc<ListListenQueue>,
        cancel: Arc<AtomicBool>,
    ) -> Result<thread::JoinHandle<()>, String> {
        let Some(remote) = self.remote.as_ref() else {
            return Err(format!("MCP server '{}' is not a remote server", self.name));
        };
        let config = match &self.config {
            ServerConfig::Remote(config) => config.clone(),
            ServerConfig::Local(_) => {
                return Err(format!("MCP server '{}' is not a remote server", self.name));
            }
        };
        let session_id = lock(&remote.session_id).clone();
        let protocol_version = lock(&remote.protocol_version).clone();
        let body = json!({
            "jsonrpc": "2.0",
            "id": id,
            "method": "subscriptions/listen",
            "params": with_modern_listen_meta(kinds),
        });
        let server_name = self.name.clone();
        let open_timeout = self.timeouts().catalog;
        thread::Builder::new()
            .name(format!("mcp-listen-http-{server_name}"))
            .spawn(move || match tokio::runtime::Builder::new_current_thread().enable_all().build() {
                Ok(runtime) => runtime.block_on(remote_listen_stream_loop(
                    config,
                    server_name,
                    session_id,
                    protocol_version,
                    body,
                    id,
                    open_timeout,
                    events,
                    cancel,
                )),
                Err(error) => events.push(ListListenEvent::Failed(format!(
                    "failed to start HTTP runtime for MCP subscriptions/listen: {}",
                    sanitize_error_text(&error.to_string())
                ))),
            })
            .map_err(|error| format!("failed to start HTTP listener thread for MCP server '{}': {error}", self.name))
    }

    fn sleep_listen_backoff(&self, delay: Duration) -> bool {
        let deadline = Instant::now() + delay;
        loop {
            if !self.listen_should_continue() || self.listen_stopped.load(Ordering::SeqCst) {
                return false;
            }
            let remaining = deadline.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                return true;
            }
            thread::sleep(remaining.min(LISTEN_POLL));
        }
    }

    fn run_list_listener(self: Arc<Self>, kinds: ListKinds) {
        let mut backoff_attempt: u32 = 0;
        let mut seed_counter: u64 = 0;
        loop {
            if !self.listen_should_continue() || self.listen_stopped.load(Ordering::SeqCst) {
                break;
            }
            let id = self.next_id.fetch_add(1, Ordering::SeqCst);
            let events = Arc::new(ListListenQueue::new());
            let cancel = Arc::new(AtomicBool::new(false));
            let remote = self.is_remote();
            {
                let mut slot = lock(&self.listen_attempt);
                *slot = Some(ListListenAttempt {
                    id,
                    events: Arc::clone(&events),
                    cancel: Arc::clone(&cancel),
                    remote,
                });
            }
            if !self.listen_should_continue() || cancel.load(Ordering::SeqCst) {
                events.close();
                self.clear_listen_attempt(id);
                break;
            }
            let mut remote_thread: Option<thread::JoinHandle<()>> = None;
            if remote {
                match self.spawn_remote_listen_attempt(id, kinds, Arc::clone(&events), Arc::clone(&cancel)) {
                    Ok(thread) => remote_thread = Some(thread),
                    Err(error) => events.push(ListListenEvent::Failed(error)),
                }
            } else {
                let frame = json!({
                    "jsonrpc": "2.0",
                    "id": id,
                    "method": "subscriptions/listen",
                    "params": with_modern_listen_meta(kinds),
                });
                if let Err(error) = self.send_frame(&frame) {
                    events.push(ListListenEvent::Failed(error));
                }
            }
            let ack_deadline = Instant::now() + self.timeouts().catalog;
            let mut acked = false;
            let mut reconnect = true;
            loop {
                if self.listen_stopped.load(Ordering::SeqCst) || cancel.load(Ordering::SeqCst) || !matches!(self.phase(), Phase::Connected)
                {
                    reconnect = false;
                    break;
                }
                let Some(event) = events.pop_timeout(LISTEN_POLL) else {
                    if !acked && Instant::now() >= ack_deadline {
                        tracing::debug!("{} subscriptions/listen acknowledgement timed out", self.log_prefix());
                        break;
                    }
                    continue;
                };
                match event {
                    ListListenEvent::Ack => {
                        if !acked {
                            acked = true;
                            backoff_attempt = 0;
                            self.mark_list_kinds_dirty(kinds);
                            self.refresh_dirty_catalogs();
                        }
                    }
                    ListListenEvent::Changed(kind) => {
                        if acked && kinds.contains(kind) {
                            self.mark_list_kinds_dirty(ListKinds::only(kind));
                            self.refresh_dirty_catalogs();
                        }
                    }
                    ListListenEvent::Closed | ListListenEvent::Cancelled => break,
                    ListListenEvent::Refused(message) => {
                        tracing::warn!("{} subscriptions/listen refused: {message}", self.log_prefix());
                        self.listen_stopped.store(true, Ordering::SeqCst);
                        reconnect = false;
                        break;
                    }
                    ListListenEvent::Failed(message) => {
                        tracing::debug!("{} subscriptions/listen failed: {message}", self.log_prefix());
                        break;
                    }
                }
            }
            cancel.store(true, Ordering::SeqCst);
            events.close();
            if let Some(thread) = remote_thread.take() {
                let _ = thread.join();
            }
            self.clear_listen_attempt(id);
            if !reconnect || !self.listen_should_continue() {
                break;
            }
            seed_counter = seed_counter.wrapping_add(1);
            let seed = listen_jitter_seed(&self.name, id.wrapping_add(seed_counter));
            let delay = listen_backoff_delay(backoff_attempt, seed);
            backoff_attempt = backoff_attempt.saturating_add(1);
            if !self.sleep_listen_backoff(delay) {
                break;
            }
        }
    }

    fn start_list_listener(self: &Arc<Self>, kinds: ListKinds) {
        if kinds.is_empty() || self.listen_stopped.load(Ordering::SeqCst) || !self.listen_should_continue() {
            return;
        }
        let handle = Arc::clone(self);
        let name = self.name.clone();
        if let Err(error) = thread::Builder::new()
            .name(format!("mcp-listen-{name}"))
            .spawn(move || handle.run_list_listener(kinds))
        {
            tracing::warn!("{} failed to start subscriptions/listen worker: {error}", self.log_prefix());
        }
    }

    fn startup_handshake(self: Arc<Self>) {
        let capabilities = if self.is_remote() { json!({"roots": {}}) } else { json!({}) };
        let init_params = json!({
            "protocolVersion": PROTOCOL_VERSION,
            "capabilities": capabilities,
            "clientInfo": {"name": CLIENT_NAME, "version": CLIENT_VERSION},
        });
        // Fetch-bridge mode mirrors the upstream stateless client: try
        // `server/discover` first, fall back to `initialize` below.
        let discovered_first = if self.is_remote() && crate::fetch_bridge::enabled() {
            let discover_params = json!({
                "_meta": {
                    "io.modelcontextprotocol/clientInfo": {"name": CLIENT_NAME, "version": CLIENT_VERSION},
                    "io.modelcontextprotocol/clientCapabilities": {"extensions": {EVENTS_EXTENSION: {}}},
                }
            });
            self.request("server/discover", &discover_params, self.timeouts().startup)
                .ok()
                .filter(|result| result.is_object())
                .and_then(|discovered| {
                    let supports_modern = discovered
                        .get("supportedVersions")
                        .and_then(Value::as_array)
                        .is_some_and(|versions| versions.iter().any(|version| version.as_str() == Some(MODERN_PROTOCOL_VERSION)));
                    supports_modern.then(|| {
                        if let Some(remote) = &self.remote {
                            *lock(&remote.protocol_version) = Some(MODERN_PROTOCOL_VERSION.to_string());
                        }
                        let mut normalized = json!({
                            "protocolVersion": MODERN_PROTOCOL_VERSION,
                            "capabilities": discovered.get("capabilities").cloned().unwrap_or_else(|| json!({})),
                        });
                        if let Some(meta) = discovered.get("_meta") {
                            normalized["_meta"] = meta.clone();
                        }
                        normalized
                    })
                })
        } else {
            None
        };
        let (init, modern, discovered) = match discovered_first {
            Some(normalized) => (normalized, true, true),
            None => match self.request("initialize", &init_params, self.timeouts().startup) {
                Ok(result) => {
                    if !result.is_object() {
                        self.fail_startup("initialize failed: result was not an object".to_string());
                        return;
                    }
                    if let Some(remote) = &self.remote {
                        if let Err(error) = validate_remote_initialize_result(&result) {
                            self.fail_startup(format!("initialize failed: {error}"));
                            return;
                        }
                        if let Some(version) = result.get("protocolVersion").and_then(Value::as_str) {
                            *lock(&remote.protocol_version) = Some(version.to_string());
                        }
                    }
                    let modern = result.get("protocolVersion").and_then(Value::as_str) == Some(MODERN_PROTOCOL_VERSION);
                    (result, modern, false)
                }
                Err(error) => {
                    if !initialize_supports_modern_fallback(&error) {
                        self.fail_startup(format!("initialize failed: {error}"));
                        return;
                    }
                    let discover_params = json!({
                        "_meta": {
                            "io.modelcontextprotocol/clientInfo": {"name": CLIENT_NAME, "version": CLIENT_VERSION},
                            "io.modelcontextprotocol/clientCapabilities": {"extensions": {EVENTS_EXTENSION: {}}},
                        }
                    });
                    let discovered = match self.request("server/discover", &discover_params, self.timeouts().startup) {
                        Ok(result) => result,
                        Err(discover_error) => {
                            self.fail_startup(format!("initialize failed: {error}; server/discover failed: {discover_error}"));
                            return;
                        }
                    };
                    if !discovered.is_object() {
                        self.fail_startup("server/discover failed: result was not an object".to_string());
                        return;
                    }
                    let supports_modern = discovered
                        .get("supportedVersions")
                        .and_then(Value::as_array)
                        .is_some_and(|versions| versions.iter().any(|version| version.as_str() == Some(MODERN_PROTOCOL_VERSION)));
                    if !supports_modern {
                        self.fail_startup(format!(
                            "server/discover failed: server does not support protocol {MODERN_PROTOCOL_VERSION}"
                        ));
                        return;
                    }
                    if let Some(remote) = &self.remote {
                        *lock(&remote.protocol_version) = Some(MODERN_PROTOCOL_VERSION.to_string());
                    }
                    let mut normalized = json!({
                        "protocolVersion": MODERN_PROTOCOL_VERSION,
                        "capabilities": discovered.get("capabilities").cloned().unwrap_or_else(|| json!({})),
                    });
                    if let Some(meta) = discovered.get("_meta") {
                        normalized["_meta"] = meta.clone();
                    }
                    (normalized, true, true)
                }
            },
        };
        let _ = discovered;
        let capabilities = match parse_server_capabilities(&init) {
            Ok(capabilities) => capabilities,
            Err(error) => {
                self.fail_startup(format!("initialize failed: {error}"));
                return;
            }
        };
        {
            let mut inner = lock(&self.inner);
            inner.modern = modern;
            inner.capabilities = capabilities.clone();
        }
        if !modern {
            if self.is_remote() {
                if let Err(error) = self.send_remote_rpc("notifications/initialized", None, None, self.timeouts().startup, None) {
                    self.fail_startup(format!("notifications/initialized failed: {error}"));
                    return;
                }
            } else {
                self.notify("notifications/initialized", None);
            }
        }
        let tools = if capabilities.tools {
            match self.list_all_tools() {
                Ok(tools) => tools,
                Err(error) => {
                    self.fail_startup(format!("tools/list failed: {error}"));
                    return;
                }
            }
        } else {
            Vec::new()
        };
        let (resources, resource_templates) = if capabilities.resources {
            let resources = match self.list_all_resources() {
                Ok(resources) => resources,
                Err(error) => {
                    self.fail_startup(format!("resources/list failed: {error}"));
                    return;
                }
            };
            let templates = match self.list_all_resource_templates() {
                Ok(templates) => templates,
                Err(error) if is_method_not_found_error(&error) => Vec::new(),
                Err(error) => {
                    self.fail_startup(format!("resources/templates/list failed: {error}"));
                    return;
                }
            };
            (resources, templates)
        } else {
            (Vec::new(), Vec::new())
        };
        let prompts = if capabilities.prompts {
            match self.list_all_prompts() {
                Ok(prompts) => prompts,
                Err(error) => {
                    self.fail_startup(format!("prompts/list failed: {error}"));
                    return;
                }
            }
        } else {
            Vec::new()
        };
        let connected = {
            let mut inner = lock(&self.inner);
            if matches!(inner.phase, Phase::Starting) {
                let (tools_dirty, resources_dirty, prompts_dirty) = (inner.tools_dirty, inner.resources_dirty, inner.prompts_dirty);
                inner.phase = Phase::Connected;
                inner.tools = Arc::new(tools);
                inner.tools_dirty = tools_dirty;
                inner.resources = resources;
                inner.resource_templates = resource_templates;
                inner.resources_dirty = resources_dirty;
                inner.prompts = prompts;
                inner.prompts_dirty = prompts_dirty;
                true
            } else {
                false
            }
        };
        if connected {
            self.cv.notify_all();
            tracing::debug!("{} connected", self.log_prefix());
            if modern {
                let kinds = ListKinds::from_capabilities(&capabilities);
                if !kinds.is_empty() {
                    self.start_list_listener(kinds);
                }
            }
        }
    }

    fn list_paginated(
        &self,
        method: &str,
        field: &str,
        max_pages: usize,
        max_items: usize,
        item_label: &str,
        validate: impl Fn(&Value) -> bool,
    ) -> Result<Vec<Value>, String> {
        let mut out = Vec::new();
        let mut cursor: Option<String> = None;
        let mut seen_cursors: HashSet<String> = HashSet::new();
        for page_index in 0..max_pages {
            let params = match &cursor {
                Some(cursor) => json!({"cursor": cursor}),
                None => json!({}),
            };
            let result = self.request(method, &params, self.timeouts().catalog)?;
            let Some(page) = result.get(field).and_then(Value::as_array) else {
                return Err(format!("{method} result missing {field} array"));
            };
            for item in page {
                if validate(item) {
                    out.push(item.clone());
                    if out.len() > max_items {
                        return Err(format!("{method} exceeded {max_items} {item_label}"));
                    }
                }
            }
            let next = result
                .get("nextCursor")
                .and_then(Value::as_str)
                .filter(|cursor| !cursor.is_empty())
                .map(str::to_string);
            match next {
                None => return Ok(out),
                Some(next) => {
                    if !seen_cursors.insert(next.clone()) {
                        return Err(format!("{method} repeated cursor on page {}", page_index + 2));
                    }
                    cursor = Some(next);
                }
            }
        }
        Err(format!("{method} pagination exceeded {max_pages} pages"))
    }

    fn list_all_tools(&self) -> Result<Vec<Value>, String> {
        self.list_paginated("tools/list", "tools", MAX_TOOL_PAGES, MAX_TOOLS, "tools", |tool| {
            tool.is_object()
                && tool.get("name").and_then(Value::as_str).is_some_and(|name| !name.is_empty())
                && tool.get("inputSchema").is_some_and(Value::is_object)
        })
    }

    fn list_all_resources(&self) -> Result<Vec<Value>, String> {
        self.list_paginated(
            "resources/list",
            "resources",
            MAX_RESOURCE_PAGES,
            MAX_RESOURCES,
            "resources",
            |resource| {
                resource.is_object()
                    && resource
                        .get("uri")
                        .and_then(Value::as_str)
                        .is_some_and(|uri| !uri.is_empty() && uri.len() <= MAX_RESOURCE_URI_BYTES)
            },
        )
    }

    fn list_all_resource_templates(&self) -> Result<Vec<Value>, String> {
        self.list_paginated(
            "resources/templates/list",
            "resourceTemplates",
            MAX_RESOURCE_TEMPLATE_PAGES,
            MAX_RESOURCE_TEMPLATES,
            "resource templates",
            |template| {
                template.is_object()
                    && template
                        .get("uriTemplate")
                        .and_then(Value::as_str)
                        .is_some_and(|template| !template.is_empty() && template.len() <= MAX_RESOURCE_URI_BYTES)
            },
        )
    }

    fn list_all_prompts(&self) -> Result<Vec<Value>, String> {
        self.list_paginated("prompts/list", "prompts", MAX_PROMPT_PAGES, MAX_PROMPTS, "prompts", |prompt| {
            prompt.is_object() && prompt.get("name").and_then(Value::as_str).is_some_and(|name| !name.is_empty())
        })
    }

    fn has_events(&self) -> bool {
        let inner = lock(&self.inner);
        matches!(inner.phase, Phase::Connected) && inner.modern && inner.capabilities.events
    }

    fn list_all_event_types(&self) -> Result<Vec<Value>, String> {
        self.list_paginated(
            "events/list",
            "events",
            MAX_EVENT_PAGES,
            MAX_EVENTS,
            "event types",
            valid_event_type,
        )
    }

    fn resolve_push_event(&self, server_label: &str, event_name: &str, arguments: &Value) -> Result<Value, String> {
        if !self.has_events() {
            return Err(format!("MCP server {server_label} is not connected or offers no events"));
        }
        let types = self.list_all_event_types()?;
        let Some(event) = types
            .iter()
            .find(|event| event.get("name").and_then(Value::as_str) == Some(event_name))
        else {
            return Err(format!("No push or poll event type {event_name} on MCP server {server_label}"));
        };
        let supports_delivery = event.get("delivery").and_then(Value::as_array).is_some_and(|delivery| {
            delivery
                .iter()
                .any(|item| item.as_str() == Some("push") || item.as_str() == Some("poll"))
        });
        if !supports_delivery {
            return Err(format!("No push or poll event type {event_name} on MCP server {server_label}"));
        }
        let schema = event.get("inputSchema").unwrap_or(&Value::Null);
        if !schema_matches(schema, arguments) {
            return Err(format!("Arguments for {event_name} do not match its inputSchema"));
        }
        Ok(event.clone())
    }

    fn clear_event_streams(&self, reason: &str) {
        let subs = std::mem::take(&mut *lock(&self.event_subs));
        let cancels = std::mem::take(&mut *lock(&self.event_cancels));
        for (_, sub) in subs {
            let _ = sub.tx.send(McpEventStreamUpdate::StreamError(reason.to_string()));
        }
        for (_, cancel) in cancels {
            if let EventCancel::Remote(flag) | EventCancel::Poll(flag) = cancel {
                flag.store(true, Ordering::SeqCst);
            }
        }
    }

    fn cancel_event_stream(&self, id: u64) {
        let local = lock(&self.event_subs).remove(&id).is_some();
        let cancel = lock(&self.event_cancels).remove(&id);
        if local {
            let frame = json!({
                "jsonrpc": "2.0",
                "method": "notifications/cancelled",
                "params": {"requestId": id},
            });
            let _ = self.send_frame(&frame);
        } else if let Some(EventCancel::Remote(flag) | EventCancel::Poll(flag)) = cancel {
            flag.store(true, Ordering::SeqCst);
        }
    }

    fn handle_event_notification(&self, method: &str, params: Option<&Value>) {
        let Some(params) = params else {
            return;
        };
        let Some(id) = event_subscription_id(params) else {
            return;
        };
        let Some((tx, expected_name, payload_schema, activity, silence)) = lock(&self.event_subs).get(&id).map(|sub| {
            (
                sub.tx.clone(),
                sub.expected_name.clone(),
                sub.payload_schema.clone(),
                Arc::clone(&sub.activity),
                Arc::clone(&sub.silence),
            )
        }) else {
            return;
        };
        if params
            .get("cursor")
            .and_then(Value::as_str)
            .is_some_and(|cursor| cursor.len() > MAX_EVENT_CURSOR_BYTES)
        {
            let _ = tx.send(McpEventStreamUpdate::StreamError(
                "The MCP server sent an oversized event cursor.".to_string(),
            ));
            return;
        }
        let parsed = parse_event_update(method, params, &expected_name, &payload_schema);
        if let Some((update, _terminal)) = parsed {
            if method == "notifications/events/active" {
                if let Some(ms) = params.get("heartbeatMs").and_then(Value::as_u64).filter(|ms| *ms > 0) {
                    *lock(&silence) = Duration::from_millis(ms.saturating_mul(3));
                }
            }
            *lock(&activity) = Instant::now();
            let _ = tx.send(update);
            // Keep the subscription record until the consumer drops the
            // stream handle, so cancellation still notifies the server
            // after a server-sent `terminated` notification.
        }
    }

    fn start_event_stream(
        self: &Arc<Self>,
        server_label: &str,
        event_name: &str,
        arguments: Option<Value>,
        cursor: Option<String>,
    ) -> Result<McpEventStream, String> {
        let check_arguments = arguments.clone().unwrap_or_else(|| json!({}));
        if !check_arguments.is_object() {
            return Err(format!("Arguments for {event_name} do not match its inputSchema"));
        }
        let event_type = self.resolve_push_event(server_label, event_name, &check_arguments)?;
        let payload_schema = event_type.get("payloadSchema").cloned().unwrap_or_else(|| json!({}));
        if let Some(cursor) = &cursor
            && cursor.len() > MAX_EVENT_CURSOR_BYTES
        {
            return Err(format!(
                "MCP event cursor for '{server_label}' exceeds {MAX_EVENT_CURSOR_BYTES} bytes"
            ));
        }
        let offers_push = event_type
            .get("delivery")
            .and_then(Value::as_array)
            .is_some_and(|delivery| delivery.iter().any(|mode| mode.as_str() == Some("push")));
        if !offers_push {
            let id = self.next_id.fetch_add(1, Ordering::SeqCst);
            let (tx, rx) = tokio::sync::mpsc::unbounded_channel();
            let cancel = Arc::new(AtomicBool::new(false));
            lock(&self.event_cancels).insert(id, EventCancel::Poll(Arc::clone(&cancel)));
            let handle = Arc::clone(self);
            let event_name = event_name.to_owned();
            let server_name = self.name.clone();
            let arguments = arguments.clone();
            let initial_cursor = cursor.clone();
            let spawned = thread::Builder::new()
                .name(format!("mcp-events-poll-{server_name}"))
                .spawn(move || {
                    poll_event_loop(handle, id, event_name, arguments, initial_cursor, payload_schema, tx, cancel);
                });
            if let Err(error) = spawned {
                lock(&self.event_cancels).remove(&id);
                return Err(format!("failed to start MCP event poll thread: {error}"));
            }
            return Ok(McpEventStream {
                handle: Arc::clone(self),
                request_id: id,
                rx,
                closed: false,
            });
        }
        let mut params = json!({"name": event_name});
        if let Some(arguments) = &arguments {
            params["arguments"] = arguments.clone();
        }
        if let Some(cursor) = &cursor {
            params["cursor"] = json!(cursor);
            params["maxAgeMs"] = json!(EVENT_REPLAY_DEFAULT_MS);
        }
        if self.is_modern() {
            params = with_modern_meta(&params);
        }
        let id = self.next_id.fetch_add(1, Ordering::SeqCst);
        let (tx, rx) = tokio::sync::mpsc::unbounded_channel();
        if self.is_remote() {
            let remote = self.remote.as_ref().expect("remote runtime");
            let protocol_version = lock(&remote.protocol_version).clone();
            let config = match &self.config {
                ServerConfig::Remote(config) => config.clone(),
                ServerConfig::Local(_) => return Err("MCP server is not remote".to_string()),
            };
            let cancel = Arc::new(AtomicBool::new(false));
            lock(&self.event_cancels).insert(id, EventCancel::Remote(Arc::clone(&cancel)));
            let body = json!({
                "jsonrpc": "2.0",
                "id": id,
                "method": "events/stream",
                "params": params,
            });
            let server_name = self.name.clone();
            let server_label = server_label.to_owned();
            let expected_name = event_name.to_owned();
            let weak = Arc::downgrade(self);
            let open_timeout = self.timeouts().catalog;
            let spawned = thread::Builder::new().name(format!("mcp-events-{server_name}")).spawn(move || {
                let runtime = tokio::runtime::Builder::new_current_thread().enable_all().build();
                if let Ok(runtime) = runtime {
                    runtime.block_on(remote_event_stream_loop(
                        config,
                        server_name,
                        server_label,
                        protocol_version,
                        body,
                        id,
                        open_timeout,
                        expected_name,
                        payload_schema,
                        tx,
                        cancel,
                    ));
                }
                if let Some(handle) = weak.upgrade() {
                    lock(&handle.event_cancels).remove(&id);
                }
            });
            if let Err(error) = spawned {
                lock(&self.event_cancels).remove(&id);
                return Err(format!("failed to start MCP event stream thread: {error}"));
            }
        } else {
            let activity = Arc::new(Mutex::new(Instant::now()));
            let silence = Arc::new(Mutex::new(EVENT_HEARTBEAT_DEFAULT));
            lock(&self.event_subs).insert(
                id,
                LocalEventSub {
                    tx: tx.clone(),
                    expected_name: event_name.to_owned(),
                    payload_schema,
                    activity: Arc::clone(&activity),
                    silence: Arc::clone(&silence),
                },
            );
            lock(&self.event_cancels).insert(id, EventCancel::Local);
            let frame = json!({
                "jsonrpc": "2.0",
                "id": id,
                "method": "events/stream",
                "params": params,
            });
            if let Err(error) = self.send_frame(&frame) {
                lock(&self.event_subs).remove(&id);
                lock(&self.event_cancels).remove(&id);
                return Err(error);
            }
            let weak = Arc::downgrade(self);
            let server_name = self.name.clone();
            let watch_tx = tx.clone();
            let watchdog = thread::Builder::new().name(format!("mcp-events-wd-{server_name}")).spawn(move || {
                loop {
                    thread::sleep(Duration::from_millis(25));
                    let Some(handle) = weak.upgrade() else {
                        return;
                    };
                    if !lock(&handle.event_subs).contains_key(&id) {
                        return;
                    }
                    let last = *lock(&activity);
                    let allowed = *lock(&silence);
                    if Instant::now().duration_since(last) >= allowed {
                        let _ = watch_tx.send(McpEventStreamUpdate::StreamError(format!(
                            "MCP server {server_name} stopped sending event stream heartbeats"
                        )));
                        return;
                    }
                }
            });
            if let Err(error) = watchdog {
                lock(&self.event_subs).remove(&id);
                lock(&self.event_cancels).remove(&id);
                return Err(format!("failed to start MCP event stream watchdog: {error}"));
            }
        }
        Ok(McpEventStream {
            handle: Arc::clone(self),
            request_id: id,
            rx,
            closed: false,
        })
    }

    fn refresh_dirty_catalogs(&self) {
        let (refresh_tools, refresh_resources, refresh_prompts, capabilities) = {
            let mut inner = lock(&self.inner);
            if !matches!(inner.phase, Phase::Connected) {
                return;
            }
            let refresh_tools = inner.tools_dirty;
            let refresh_resources = inner.resources_dirty && inner.capabilities.resources;
            let refresh_prompts = inner.prompts_dirty && inner.capabilities.prompts;
            if refresh_tools {
                inner.tools_dirty = false;
            }
            if inner.resources_dirty {
                inner.resources_dirty = false;
            }
            if inner.prompts_dirty {
                inner.prompts_dirty = false;
            }
            (refresh_tools, refresh_resources, refresh_prompts, inner.capabilities.clone())
        };
        if refresh_tools {
            match self.list_all_tools() {
                Ok(tools) => {
                    let mut inner = lock(&self.inner);
                    if matches!(inner.phase, Phase::Connected) {
                        inner.tools = Arc::new(tools);
                    }
                    drop(inner);
                    self.cv.notify_all();
                }
                Err(error) => {
                    let active = self.fail_common(format!("tools/list refresh failed: {error}"), self.is_remote());
                    if active {
                        tracing::warn!("{} tools/list refresh failed: {error}", self.log_prefix());
                    }
                    return;
                }
            }
        }
        if refresh_resources && capabilities.resources {
            let resources = match self.list_all_resources() {
                Ok(resources) => resources,
                Err(error) => {
                    let active = self.fail_common(format!("resources/list refresh failed: {error}"), self.is_remote());
                    if active {
                        tracing::warn!("{} resources/list refresh failed: {error}", self.log_prefix());
                    }
                    return;
                }
            };
            let templates = match self.list_all_resource_templates() {
                Ok(templates) => templates,
                Err(error) if is_method_not_found_error(&error) => Vec::new(),
                Err(error) => {
                    let active = self.fail_common(format!("resources/templates/list refresh failed: {error}"), self.is_remote());
                    if active {
                        tracing::warn!("{} resources/templates/list refresh failed: {error}", self.log_prefix());
                    }
                    return;
                }
            };
            let mut inner = lock(&self.inner);
            if matches!(inner.phase, Phase::Connected) {
                inner.resources = resources;
                inner.resource_templates = templates;
            }
            drop(inner);
            self.cv.notify_all();
        }
        if refresh_prompts && capabilities.prompts {
            match self.list_all_prompts() {
                Ok(prompts) => {
                    let mut inner = lock(&self.inner);
                    if matches!(inner.phase, Phase::Connected) {
                        inner.prompts = prompts;
                    }
                    drop(inner);
                    self.cv.notify_all();
                }
                Err(error) => {
                    let active = self.fail_common(format!("prompts/list refresh failed: {error}"), self.is_remote());
                    if active {
                        tracing::warn!("{} prompts/list refresh failed: {error}", self.log_prefix());
                    }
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
            } else {
                if self.route_listen_json(&value) {
                    return;
                }
                if method.starts_with("notifications/events/") {
                    self.handle_event_notification(method, object.get("params"));
                    return;
                }
                match method {
                    "notifications/tools/list_changed" => self.mark_tools_dirty(),
                    "notifications/resources/list_changed" => self.mark_resources_dirty(),
                    "notifications/resources/updated" => {
                        self.record_resource_update(object.get("params").cloned().unwrap_or_else(|| json!({})));
                    }
                    "notifications/prompts/list_changed" => self.mark_prompts_dirty(),
                    _ => {}
                }
            }
            return;
        }
        if self.route_listen_json(&value) {
            return;
        }
        let Some(id) = object.get("id").and_then(Value::as_u64) else {
            return;
        };
        if let Some(tx) = lock(&self.event_subs).get(&id).map(|sub| sub.tx.clone()) {
            if let Some(error) = object.get("error").filter(|value| !value.is_null()) {
                let (code, message, _) = parse_event_error(error);
                let _ = tx.send(McpEventStreamUpdate::Rejected { code, message });
            } else {
                let _ = tx.send(McpEventStreamUpdate::End);
            }
            return;
        }
        let Some(sender) = lock(&self.inner).pending.remove(&id) else {
            tracing::debug!("{} unmatched MCP response", self.log_prefix());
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

#[derive(Default, Debug, Clone)]
struct RemoteNotifications {
    tools_changed: bool,
    resources_changed: bool,
    prompts_changed: bool,
    resource_updates: Vec<Value>,
}

impl RemoteNotifications {
    fn absorb(&mut self, other: RemoteNotifications) {
        self.tools_changed |= other.tools_changed;
        self.resources_changed |= other.resources_changed;
        self.prompts_changed |= other.prompts_changed;
        for update in other.resource_updates {
            if self.resource_updates.len() >= MAX_RESOURCE_UPDATES {
                self.resource_updates.remove(0);
            }
            self.resource_updates.push(update);
        }
    }
}

struct RemoteExchange {
    result: Result<Value, RemoteFailure>,
    session_id: Option<String>,
    clear_session: bool,
    tools_changed: bool,
    resources_changed: bool,
    prompts_changed: bool,
    resource_updates: Vec<Value>,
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

fn initialize_supports_modern_fallback(error: &str) -> bool {
    let lower = error.to_ascii_lowercase();
    lower.contains("-32601")
        || lower.contains("method not found")
        || lower.contains("unknown method")
        || lower.contains("unsupported")
        || lower.contains("http 400")
        || lower.contains("http 404")
        || lower.contains("not initialized")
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
    if !matches!(version, "2024-11-05" | "2025-03-26" | "2025-06-18" | "2025-11-25" | "2026-07-28") {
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

fn record_rpc_notification(method: &str, params: Option<&Value>, notifications: &mut RemoteNotifications) {
    match method {
        "notifications/tools/list_changed" => notifications.tools_changed = true,
        "notifications/resources/list_changed" => notifications.resources_changed = true,
        "notifications/prompts/list_changed" => notifications.prompts_changed = true,
        "notifications/resources/updated" => {
            if notifications.resource_updates.len() >= MAX_RESOURCE_UPDATES {
                notifications.resource_updates.remove(0);
            }
            notifications.resource_updates.push(params.cloned().unwrap_or_else(|| json!({})));
        }
        _ => {}
    }
}

fn inspect_rpc_message(
    value: &Value,
    expected_id: Option<u64>,
    notifications: &mut RemoteNotifications,
) -> Option<Result<Value, RemoteFailure>> {
    match value {
        Value::Array(items) => {
            let mut found = None;
            for item in items {
                if let Some(result) = inspect_rpc_message(item, expected_id, notifications)
                    && found.is_none()
                {
                    found = Some(result);
                }
            }
            found
        }
        Value::Object(object) => {
            if let Some(method) = object.get("method").and_then(Value::as_str) {
                if object.get("id").is_none_or(Value::is_null) {
                    record_rpc_notification(method, object.get("params"), notifications);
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
    resources_changed: bool,
    prompts_changed: bool,
    resource_updates: Vec<Value>,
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
        let mut notifications = RemoteNotifications::default();
        if let Some(result) = inspect_rpc_message(&value, Some(expected_id), &mut notifications) {
            self.response = Some(result);
        }
        self.tools_changed |= notifications.tools_changed;
        self.resources_changed |= notifications.resources_changed;
        self.prompts_changed |= notifications.prompts_changed;
        for update in notifications.resource_updates {
            if self.resource_updates.len() >= MAX_RESOURCE_UPDATES {
                self.resource_updates.remove(0);
            }
            self.resource_updates.push(update);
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
    let mut start = 0usize;
    for pos in memchr::memchr_iter(b'\n', bytes) {
        let segment = &bytes[start..pos];
        if line.len().saturating_add(segment.len()) > MAX_FRAME_BYTES {
            acc.failure = Some(RemoteFailure {
                message: format!("MCP SSE frame for {method} exceeded {MAX_FRAME_BYTES} bytes"),
                dead: true,
            });
            return;
        }
        line.extend_from_slice(segment);
        if line.last() == Some(&b'\r') {
            line.pop();
        }
        let text = lossy_string(line);
        line.clear();
        acc.on_line(&text, expected_id);
        if acc.response.is_some() || acc.failure.is_some() {
            return;
        }
        start = pos + 1;
    }
    let tail = &bytes[start..];
    if !tail.is_empty() {
        if line.len().saturating_add(tail.len()) > MAX_FRAME_BYTES {
            acc.failure = Some(RemoteFailure {
                message: format!("MCP SSE frame for {method} exceeded {MAX_FRAME_BYTES} bytes"),
                dead: true,
            });
            return;
        }
        line.extend_from_slice(tail);
    }
}

fn finish_sse_parser(acc: &mut SseAccumulator, line: &mut Vec<u8>, expected_id: u64, method: &str) {
    if !line.is_empty() {
        if line.last() == Some(&b'\r') {
            line.pop();
        }
        let text = lossy_string(line);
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

/// Buffered-body SSE parse for bridged exchanges: same accumulator and
/// event feeding as the streaming path, over one complete body.
fn parse_sse_response_bytes(bytes: &[u8], expected_id: u64, method: &str) -> SseAccumulator {
    let mut acc = SseAccumulator::default();
    if bytes.len() > MAX_FRAME_BYTES {
        acc.failure = Some(RemoteFailure {
            message: format!("MCP SSE response for {method} exceeded {MAX_FRAME_BYTES} bytes"),
            dead: true,
        });
        return acc;
    }
    let mut line = Vec::new();
    feed_sse_bytes(&mut acc, &mut line, bytes, expected_id, method);
    if acc.response.is_none() && acc.failure.is_none() {
        finish_sse_parser(&mut acc, &mut line, expected_id, method);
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

#[allow(clippy::too_many_arguments)]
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
    bearer: Option<&str>,
) -> RemoteExchange {
    let fail = |message: String, dead: bool, clear_session: bool| RemoteExchange {
        result: Err(RemoteFailure { message, dead }),
        session_id: None,
        clear_session,
        tools_changed: false,
        resources_changed: false,
        prompts_changed: false,
        resource_updates: Vec::new(),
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
    if let Err(message) = apply_mcp_bearer(&mut headers, bearer) {
        return fail(message, true, false);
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
    // Fetch-bridge branch (env-gated test seam): outbound delegation to
    // the embedder fetch in the shim process; downstream parsing shared.
    enum ExchangeIo {
        Live(reqwest::Response),
        Bridged(u16, reqwest::header::HeaderMap, Vec<u8>),
    }
    let mut io = if crate::fetch_bridge::enabled() {
        let header_pairs: Vec<(String, String)> = headers
            .iter()
            .map(|(name, value)| (name.as_str().to_string(), value.to_str().unwrap_or("").to_string()))
            .collect();
        let body_bytes = serde_json::to_vec(body).unwrap_or_default();
        match crate::fetch_bridge::outbound_fetch("POST", &config.url, &header_pairs, &body_bytes, timeout).await {
            Some(Ok((status, pairs, bytes))) => {
                let mut map = reqwest::header::HeaderMap::new();
                for (name, value) in pairs {
                    if let (Ok(name), Ok(value)) = (
                        reqwest::header::HeaderName::from_bytes(name.as_bytes()),
                        reqwest::header::HeaderValue::from_str(&value),
                    ) {
                        map.insert(name, value);
                    }
                }
                ExchangeIo::Bridged(status, map, bytes)
            }
            Some(Err(error)) => {
                return fail(format!("MCP request {method} to '{server_name}' failed: {error}"), true, false);
            }
            None => {
                return fail(
                    format!("MCP request {method} to '{server_name}' failed: fetch bridge unavailable"),
                    true,
                    false,
                );
            }
        }
    } else {
        match client.post(&config.url).headers(headers).timeout(timeout).json(body).send().await {
            Ok(response) => ExchangeIo::Live(response),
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
        }
    };
    let header_str = |io: &ExchangeIo, name: &str| -> Option<String> {
        let value = match io {
            ExchangeIo::Live(response) => response.headers().get(name),
            ExchangeIo::Bridged(_, headers, _) => headers.get(name),
        };
        value.and_then(|v| v.to_str().ok()).filter(|v| !v.is_empty()).map(str::to_string)
    };
    let io_status = match &io {
        ExchangeIo::Live(response) => response.status().as_u16(),
        ExchangeIo::Bridged(status, _, _) => *status,
    };
    let session_header = header_str(&io, "mcp-session-id");
    let mut outcome = RemoteExchange {
        result: Ok(Value::Null),
        session_id: session_header,
        clear_session: false,
        tools_changed: false,
        resources_changed: false,
        prompts_changed: false,
        resource_updates: Vec::new(),
    };
    let status = reqwest::StatusCode::from_u16(io_status).unwrap_or(reqwest::StatusCode::INTERNAL_SERVER_ERROR);
    if !status.is_success() {
        let body_bytes = match &mut io {
            ExchangeIo::Live(response) => read_bounded_body_async(response, MAX_FRAME_BYTES).await.unwrap_or_default(),
            ExchangeIo::Bridged(_, _, bytes) => bytes.clone(),
        };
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
    let content_type_owned = header_str(&io, "content-type")
        .unwrap_or_default()
        .split(';')
        .next()
        .unwrap_or("")
        .trim()
        .to_ascii_lowercase();
    let content_type = content_type_owned.as_str();
    if expected_id.is_none() {
        if content_type == "application/json" || content_type.ends_with("+json") {
            let body_bytes = match &mut io {
                ExchangeIo::Live(response) => match read_bounded_body_async(response, MAX_FRAME_BYTES).await {
                    Ok(bytes) => bytes,
                    Err(error) => {
                        outcome.result = Err(RemoteFailure {
                            message: format!("MCP notification {method} response read failed: {error}"),
                            dead: true,
                        });
                        return outcome;
                    }
                },
                ExchangeIo::Bridged(_, _, bytes) => bytes.clone(),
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
        let body_bytes = match &mut io {
            ExchangeIo::Live(response) => match read_bounded_body_async(response, MAX_FRAME_BYTES).await {
                Ok(bytes) => bytes,
                Err(error) => {
                    outcome.result = Err(RemoteFailure {
                        message: sanitize_error_text(&error),
                        dead: true,
                    });
                    return outcome;
                }
            },
            ExchangeIo::Bridged(_, _, bytes) => bytes.clone(),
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
        let mut notifications = RemoteNotifications::default();
        if let Some(result) = inspect_rpc_message(&value, Some(expected_id), &mut notifications) {
            outcome.result = result;
        } else {
            outcome.result = Err(RemoteFailure {
                message: format!("MCP server '{server_name}' returned no JSON-RPC response for {method}"),
                dead: true,
            });
        }
        outcome.tools_changed = notifications.tools_changed;
        outcome.resources_changed = notifications.resources_changed;
        outcome.prompts_changed = notifications.prompts_changed;
        outcome.resource_updates = notifications.resource_updates;
        return outcome;
    }
    if content_type == "text/event-stream" {
        let parsed = match &mut io {
            ExchangeIo::Live(response) => parse_sse_response_async(response, expected_id, method).await,
            ExchangeIo::Bridged(_, _, bytes) => parse_sse_response_bytes(bytes, expected_id, method),
        };
        outcome.tools_changed = parsed.tools_changed;
        outcome.resources_changed = parsed.resources_changed;
        outcome.prompts_changed = parsed.prompts_changed;
        outcome.resource_updates = parsed.resource_updates;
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
        self.stop_list_listener();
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
    // Capture the active subscription before a phase change lets the
    // listener clear its request ID.
    let cancellation_queued = handle.stop_list_listener();
    {
        let mut inner = lock(&handle.inner);
        let pending = std::mem::take(&mut inner.pending);
        inner.phase = Phase::Disconnected;
        inner.tools = Arc::new(Vec::new());
        inner.tools_dirty = false;
        inner.resources.clear();
        inner.resource_templates.clear();
        inner.resources_dirty = false;
        inner.prompts.clear();
        inner.prompts_dirty = false;
        drop(inner);
        let stopped = format!("MCP server '{}' stopped", handle.name);
        handle.clear_event_streams(&stopped);
        for (_, tx) in pending {
            let _ = tx.send(Err(stopped.clone()));
        }
        handle.cv.notify_all();
    }
    handle.stop_process(cancellation_queued);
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
pub fn local_mcp_tools_shared(dir: &str) -> Vec<(String, Arc<Vec<Value>>)> {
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
        handle.refresh_dirty_catalogs();
        let tools = {
            let inner = lock(&handle.inner);
            if matches!(inner.phase, Phase::Connected) && inner.capabilities.tools {
                Arc::clone(&inner.tools)
            } else {
                Arc::new(Vec::new())
            }
        };
        if !tools.is_empty() {
            out.push((handle.name.clone(), tools));
        }
    }
    out
}

pub fn local_mcp_tools(dir: &str) -> Vec<(String, Vec<Value>)> {
    local_mcp_tools_shared(dir)
        .into_iter()
        .map(|(name, tools)| (name, tools.as_ref().clone()))
        .collect()
}

fn sorted_handles_for_dir(dir: &str) -> Vec<Arc<ServerHandle>> {
    let mut handles: Vec<Arc<ServerHandle>> = {
        let registry = lock(&*REGISTRY);
        registry
            .iter()
            .filter(|((d, _), _)| d == dir)
            .map(|(_, handle)| Arc::clone(handle))
            .collect()
    };
    handles.sort_by(|a, b| a.name.cmp(&b.name));
    handles
}

fn resource_catalog_entry(server: &str, resource: &Value) -> Option<Value> {
    let uri = resource.get("uri").and_then(Value::as_str).filter(|uri| !uri.is_empty())?;
    let name = resource
        .get("name")
        .and_then(Value::as_str)
        .filter(|name| !name.is_empty())
        .unwrap_or(uri);
    let mut out = serde_json::Map::new();
    out.insert("server".to_string(), json!(server));
    out.insert("name".to_string(), json!(name));
    out.insert("uri".to_string(), json!(uri));
    if let Some(description) = resource.get("description").and_then(Value::as_str) {
        out.insert("description".to_string(), json!(description));
    }
    if let Some(mime_type) = resource.get("mimeType").and_then(Value::as_str) {
        out.insert("mimeType".to_string(), json!(mime_type));
    }
    Some(Value::Object(out))
}

fn resource_template_catalog_entry(server: &str, template: &Value) -> Option<Value> {
    let uri_template = template
        .get("uriTemplate")
        .and_then(Value::as_str)
        .filter(|template| !template.is_empty())?;
    let name = template
        .get("name")
        .and_then(Value::as_str)
        .filter(|name| !name.is_empty())
        .unwrap_or(uri_template);
    let mut out = serde_json::Map::new();
    out.insert("server".to_string(), json!(server));
    out.insert("name".to_string(), json!(name));
    out.insert("uriTemplate".to_string(), json!(uri_template));
    if let Some(description) = template.get("description").and_then(Value::as_str) {
        out.insert("description".to_string(), json!(description));
    }
    if let Some(mime_type) = template.get("mimeType").and_then(Value::as_str) {
        out.insert("mimeType".to_string(), json!(mime_type));
    }
    Some(Value::Object(out))
}

fn resource_catalog_for_filter(dir: &str, server_filter: Option<&str>) -> Value {
    let mut resources = Vec::new();
    let mut templates = Vec::new();
    for handle in sorted_handles_for_dir(dir) {
        if server_filter.is_some_and(|server| server != handle.name) {
            continue;
        }
        handle.refresh_dirty_catalogs();
        let inner = lock(&handle.inner);
        if !matches!(inner.phase, Phase::Connected) || !inner.capabilities.resources {
            continue;
        }
        for resource in &inner.resources {
            if let Some(entry) = resource_catalog_entry(&handle.name, resource) {
                resources.push(entry);
            }
        }
        for template in &inner.resource_templates {
            if let Some(entry) = resource_template_catalog_entry(&handle.name, template) {
                templates.push(entry);
            }
        }
    }
    json!({"resources": resources, "templates": templates})
}

/// Spec-shaped `Mcp.ResourceCatalog` (`{resources, templates}`) across all
/// connected local/remote servers for `dir`; lazy-refreshes dirty catalogs.
pub fn local_mcp_resource_catalog(dir: &str) -> Value {
    resource_catalog_for_filter(dir, None)
}

/// Filtered resource catalog for one server (or all when `server` is None).
pub fn local_mcp_resource_catalog_for(dir: &str, server: Option<&str>) -> Value {
    resource_catalog_for_filter(dir, server)
}

fn prompt_catalog_for_filter(dir: &str, server_filter: Option<&str>) -> Value {
    let mut prompts = Vec::new();
    for handle in sorted_handles_for_dir(dir) {
        if server_filter.is_some_and(|server| server != handle.name) {
            continue;
        }
        handle.refresh_dirty_catalogs();
        let inner = lock(&handle.inner);
        if !matches!(inner.phase, Phase::Connected) || !inner.capabilities.prompts {
            continue;
        }
        for prompt in &inner.prompts {
            let Some(name) = prompt.get("name").and_then(Value::as_str).filter(|name| !name.is_empty()) else {
                continue;
            };
            let mut entry = serde_json::Map::new();
            entry.insert("server".to_string(), json!(handle.name));
            entry.insert("name".to_string(), json!(name));
            if let Some(title) = prompt.get("title").and_then(Value::as_str) {
                entry.insert("title".to_string(), json!(title));
            }
            if let Some(description) = prompt.get("description").and_then(Value::as_str) {
                entry.insert("description".to_string(), json!(description));
            }
            if let Some(arguments) = prompt.get("arguments").filter(|arguments| arguments.is_array()) {
                entry.insert("arguments".to_string(), arguments.clone());
            }
            prompts.push(Value::Object(entry));
        }
    }
    json!({"prompts": prompts})
}

/// Diagnostic prompt catalog across connected servers (`{prompts:[...]}`).
pub fn local_mcp_prompt_catalog(dir: &str) -> Value {
    prompt_catalog_for_filter(dir, None)
}

/// Prompt catalog filtered to one server when supplied.
pub fn local_mcp_prompt_catalog_for(dir: &str, server: Option<&str>) -> Value {
    prompt_catalog_for_filter(dir, server)
}

/// Cached tools for one connected server; `None` when not connected.
pub fn local_mcp_server_tools(dir: &str, server: &str) -> Option<Vec<Value>> {
    let handle = {
        let registry = lock(&*REGISTRY);
        registry.get(&(dir.to_string(), server.to_string())).cloned()?
    };
    handle.detect_exit();
    handle.refresh_dirty_catalogs();
    let inner = lock(&handle.inner);
    if matches!(inner.phase, Phase::Connected) && inner.capabilities.tools {
        Some(inner.tools.as_ref().clone())
    } else if matches!(inner.phase, Phase::Connected) {
        Some(Vec::new())
    } else {
        None
    }
}

/// Server capabilities for all connected servers of `dir`, sorted by name.
pub fn local_mcp_capabilities(dir: &str) -> Vec<(String, ServerCapabilities)> {
    let mut out = Vec::new();
    for handle in sorted_handles_for_dir(dir) {
        handle.refresh_dirty_catalogs();
        let inner = lock(&handle.inner);
        if matches!(inner.phase, Phase::Connected) {
            out.push((handle.name.clone(), inner.capabilities.clone()));
        }
    }
    out
}

/// Recorded capabilities for one server (starts/waits for configured servers).
pub fn server_capabilities_blocking(dir: &str, server: &str) -> Result<ServerCapabilities, String> {
    let handle = handle_for_call(dir, server)?;
    let deadline = Instant::now() + handle.timeouts().startup + handle.timeouts().catalog + Duration::from_millis(100);
    handle.wait_until_ready(deadline)?;
    Ok(handle.capabilities_snapshot())
}

/// Recent `notifications/resources/updated` params for one server.
pub fn mcp_resource_updates(dir: &str, server: &str) -> Vec<Value> {
    let handle = {
        let registry = lock(&*REGISTRY);
        registry.get(&(dir.to_string(), server.to_string())).cloned()
    };
    handle
        .map(|handle| lock(&handle.inner).resource_updates.clone())
        .unwrap_or_default()
}

fn validate_base64_payload(blob: &str, label: &str, max_bytes: usize) -> Result<(), String> {
    // Compact base64 check: only standard base64url/base64 alphabet plus
    // optional padding whitespace; reject oversized payloads before decode.
    let trimmed = blob.trim();
    if trimmed.len() > max_bytes.saturating_mul(4).div_ceil(3).saturating_add(4) {
        return Err(format!("{label} exceeds {max_bytes} bytes"));
    }
    if trimmed.len() % 4 == 1 {
        return Err(format!("{label} is not valid base64"));
    }
    let mut seen_pad = false;
    for ch in trimmed.chars() {
        match ch {
            '=' => seen_pad = true,
            c if c.is_ascii_alphanumeric() || matches!(c, '+' | '/' | '-' | '_') => {
                if seen_pad {
                    return Err(format!("{label} is not valid base64"));
                }
            }
            c if c.is_ascii_whitespace() => {}
            _ => return Err(format!("{label} is not valid base64")),
        }
    }
    Ok(())
}

fn normalize_resource_content(server: &str, requested_uri: &str, result: &Value) -> Result<Value, String> {
    let Some(raw_contents) = result.get("contents").and_then(Value::as_array) else {
        return Err("resources/read result missing contents array".to_string());
    };
    if raw_contents.len() > MAX_RESOURCE_CONTENT_PARTS {
        return Err(format!(
            "resources/read returned more than {MAX_RESOURCE_CONTENT_PARTS} content parts"
        ));
    }
    let mut contents = Vec::with_capacity(raw_contents.len());
    let mut total_bytes = 0usize;
    for raw in raw_contents {
        let Some(object) = raw.as_object() else {
            return Err("resources/read content part was not an object".to_string());
        };
        let uri = object
            .get("uri")
            .and_then(Value::as_str)
            .filter(|uri| !uri.is_empty())
            .unwrap_or(requested_uri);
        if uri.len() > MAX_RESOURCE_URI_BYTES {
            return Err(format!("resource content URI exceeds {MAX_RESOURCE_URI_BYTES} bytes"));
        }
        let mut part = serde_json::Map::new();
        part.insert("uri".to_string(), json!(uri));
        if let Some(mime_type) = object.get("mimeType").and_then(Value::as_str) {
            part.insert("mimeType".to_string(), json!(mime_type));
        }
        if let Some(meta) = object.get("_meta").filter(|meta| meta.is_object()) {
            part.insert("_meta".to_string(), meta.clone());
        }
        if let Some(text) = object.get("text").and_then(Value::as_str) {
            let size = text.len();
            total_bytes = total_bytes.saturating_add(size);
            if size > MAX_RESOURCE_CONTENT_BYTES || total_bytes > MAX_RESOURCE_CONTENT_BYTES {
                return Err(format!("resource content exceeds {MAX_RESOURCE_CONTENT_BYTES} bytes"));
            }
            part.insert("type".to_string(), json!("text"));
            part.insert("text".to_string(), json!(text));
        } else if let Some(blob) = object.get("blob").and_then(Value::as_str) {
            validate_base64_payload(blob, "resource blob content", MAX_RESOURCE_CONTENT_BYTES)?;
            let size = blob.trim().len();
            total_bytes = total_bytes.saturating_add(size);
            if total_bytes > MAX_RESOURCE_CONTENT_BYTES.saturating_mul(2) {
                return Err(format!("resource content exceeds {MAX_RESOURCE_CONTENT_BYTES} bytes"));
            }
            part.insert("type".to_string(), json!("blob"));
            part.insert("blob".to_string(), json!(blob));
        } else {
            return Err("resources/read content part missing text or blob".to_string());
        }
        contents.push(Value::Object(part));
    }
    Ok(json!({"server": server, "uri": requested_uri, "contents": contents}))
}

/// Flatten normalized `Mcp.ResourceContent` into model-readable text.
pub fn resource_content_text(content: &Value) -> String {
    let mut texts = Vec::new();
    if let Some(parts) = content.get("contents").and_then(Value::as_array) {
        for part in parts {
            match part.get("type").and_then(Value::as_str) {
                Some("text") => {
                    if let Some(text) = part.get("text").and_then(Value::as_str) {
                        texts.push(text.to_string());
                    }
                }
                Some("blob") => {
                    if let Some(blob) = part.get("blob").and_then(Value::as_str) {
                        let mime = part.get("mimeType").and_then(Value::as_str).unwrap_or("application/octet-stream");
                        texts.push(format!("data:{mime};base64,{blob}"));
                    }
                }
                _ => {}
            }
        }
    }
    texts.join("\n")
}

/// Blocking `resources/read` for one server. Bounded by URI/text/blob limits
/// and the configured execution timeout.
pub fn read_resource_blocking(directory: &str, server: &str, uri: &str) -> Result<Value, String> {
    if directory.is_empty() || server.is_empty() {
        return Err("MCP resource read requires a directory and server".to_string());
    }
    if uri.trim().is_empty() {
        return Err("MCP resource URI must not be empty".to_string());
    }
    if uri.len() > MAX_RESOURCE_URI_BYTES {
        return Err(format!("MCP resource URI exceeds {MAX_RESOURCE_URI_BYTES} bytes"));
    }
    let handle = handle_for_call(directory, server)?;
    let wait_deadline = Instant::now() + handle.timeouts().startup + handle.timeouts().catalog + Duration::from_millis(100);
    handle.wait_until_ready(wait_deadline)?;
    if !handle.capabilities_snapshot().resources {
        return Err(format!("MCP server '{server}' does not support resources"));
    }
    let result = handle.request("resources/read", &json!({"uri": uri}), handle.timeouts().execution)?;
    normalize_resource_content(server, uri, &result)
}

/// Async-friendly `resources/read` wrapper offloading to `spawn_blocking`.
pub async fn read_resource(directory: &str, server: &str, uri: &str) -> Result<Value, String> {
    let directory = directory.to_string();
    let server = server.to_string();
    let uri = uri.to_string();
    tokio::task::spawn_blocking(move || read_resource_blocking(&directory, &server, &uri))
        .await
        .map_err(|error| format!("MCP resource read task failed: {error}"))?
}

fn normalize_prompt_result(result: &Value) -> Result<Value, String> {
    let Some(object) = result.as_object() else {
        return Err("prompts/get result was not an object".to_string());
    };
    let Some(raw_messages) = object.get("messages").and_then(Value::as_array) else {
        return Err("prompts/get result missing messages array".to_string());
    };
    if raw_messages.len() > MAX_PROMPT_MESSAGES {
        return Err(format!("prompts/get returned more than {MAX_PROMPT_MESSAGES} messages"));
    }
    let mut messages = Vec::with_capacity(raw_messages.len());
    let mut total_bytes = 0usize;
    for raw in raw_messages {
        let Some(message) = raw.as_object() else {
            return Err("prompts/get message was not an object".to_string());
        };
        let role = message
            .get("role")
            .and_then(Value::as_str)
            .filter(|role| matches!(*role, "user" | "assistant"))
            .ok_or_else(|| "prompts/get message role must be user or assistant".to_string())?;
        let Some(content) = message.get("content").and_then(Value::as_object) else {
            return Err("prompts/get message content was not an object".to_string());
        };
        let content_type = content.get("type").and_then(Value::as_str).unwrap_or("");
        let mut normalized_content = serde_json::Map::new();
        normalized_content.insert("type".to_string(), json!(content_type));
        match content_type {
            "text" => {
                let text = content
                    .get("text")
                    .and_then(Value::as_str)
                    .ok_or_else(|| "prompt text content missing text".to_string())?;
                if text.len() > MAX_PROMPT_CONTENT_BYTES {
                    return Err(format!("prompt content exceeds {MAX_PROMPT_CONTENT_BYTES} bytes"));
                }
                total_bytes = total_bytes.saturating_add(text.len());
                if total_bytes > MAX_PROMPT_CONTENT_BYTES.saturating_mul(2) {
                    return Err(format!("prompt content exceeds {MAX_PROMPT_CONTENT_BYTES} bytes"));
                }
                normalized_content.insert("text".to_string(), json!(text));
            }
            "image" | "audio" => {
                let data = content
                    .get("data")
                    .and_then(Value::as_str)
                    .ok_or_else(|| "prompt media content missing data".to_string())?;
                validate_base64_payload(data, "prompt media content", MAX_PROMPT_CONTENT_BYTES)?;
                let mime = content
                    .get("mimeType")
                    .and_then(Value::as_str)
                    .filter(|mime| !mime.is_empty())
                    .ok_or_else(|| "prompt media content missing mimeType".to_string())?;
                total_bytes = total_bytes.saturating_add(data.len());
                if total_bytes > MAX_PROMPT_CONTENT_BYTES.saturating_mul(2) {
                    return Err(format!("prompt content exceeds {MAX_PROMPT_CONTENT_BYTES} bytes"));
                }
                normalized_content.insert("data".to_string(), json!(data));
                normalized_content.insert("mimeType".to_string(), json!(mime));
            }
            "resource" => {
                let Some(resource) = content.get("resource").and_then(Value::as_object) else {
                    return Err("prompt resource content missing resource object".to_string());
                };
                let uri = resource
                    .get("uri")
                    .and_then(Value::as_str)
                    .filter(|uri| !uri.is_empty())
                    .ok_or_else(|| "prompt resource content missing uri".to_string())?;
                if uri.len() > MAX_RESOURCE_URI_BYTES {
                    return Err(format!("prompt resource URI exceeds {MAX_RESOURCE_URI_BYTES} bytes"));
                }
                let mut normalized_resource = serde_json::Map::new();
                normalized_resource.insert("uri".to_string(), json!(uri));
                if let Some(mime) = resource.get("mimeType").and_then(Value::as_str) {
                    normalized_resource.insert("mimeType".to_string(), json!(mime));
                }
                if let Some(text) = resource.get("text").and_then(Value::as_str) {
                    if text.len() > MAX_PROMPT_CONTENT_BYTES {
                        return Err(format!("prompt content exceeds {MAX_PROMPT_CONTENT_BYTES} bytes"));
                    }
                    total_bytes = total_bytes.saturating_add(text.len());
                    if total_bytes > MAX_PROMPT_CONTENT_BYTES.saturating_mul(2) {
                        return Err(format!("prompt content exceeds {MAX_PROMPT_CONTENT_BYTES} bytes"));
                    }
                    normalized_resource.insert("text".to_string(), json!(text));
                } else if let Some(blob) = resource.get("blob").and_then(Value::as_str) {
                    validate_base64_payload(blob, "prompt resource blob", MAX_PROMPT_CONTENT_BYTES)?;
                    normalized_resource.insert("blob".to_string(), json!(blob));
                } else {
                    return Err("prompt resource content missing text or blob".to_string());
                }
                normalized_content.insert("resource".to_string(), Value::Object(normalized_resource));
            }
            "resource_link" => {
                let uri = content
                    .get("uri")
                    .and_then(Value::as_str)
                    .filter(|uri| !uri.is_empty())
                    .ok_or_else(|| "prompt resource_link missing uri".to_string())?;
                if uri.len() > MAX_RESOURCE_URI_BYTES {
                    return Err(format!("prompt resource_link URI exceeds {MAX_RESOURCE_URI_BYTES} bytes"));
                }
                normalized_content.insert("uri".to_string(), json!(uri));
                for key in ["name", "description", "mimeType"] {
                    if let Some(value) = content.get(key).and_then(Value::as_str) {
                        normalized_content.insert(key.to_string(), json!(value));
                    }
                }
            }
            _ => {
                return Err(format!("unsupported prompt content type '{content_type}'"));
            }
        }
        messages.push(json!({"role": role, "content": Value::Object(normalized_content)}));
    }
    let mut out = serde_json::Map::new();
    out.insert("messages".to_string(), Value::Array(messages));
    if let Some(description) = object.get("description").and_then(Value::as_str) {
        out.insert("description".to_string(), json!(description));
    }
    if let Some(meta) = object.get("_meta").filter(|meta| meta.is_object()) {
        out.insert("_meta".to_string(), meta.clone());
    }
    Ok(Value::Object(out))
}

/// Flatten a normalized `prompts/get` result into model-readable text.
pub fn prompt_result_text(result: &Value) -> String {
    let mut parts = Vec::new();
    if let Some(messages) = result.get("messages").and_then(Value::as_array) {
        for message in messages {
            let Some(content) = message.get("content") else {
                continue;
            };
            let text = match content.get("type").and_then(Value::as_str) {
                Some("text") => content.get("text").and_then(Value::as_str).unwrap_or("").to_string(),
                Some("image") | Some("audio") => {
                    let ty = content.get("type").and_then(Value::as_str).unwrap_or("media");
                    let mime = content
                        .get("mimeType")
                        .and_then(Value::as_str)
                        .unwrap_or("application/octet-stream");
                    format!("[{ty}: {mime}]")
                }
                Some("resource") => content
                    .pointer("/resource/text")
                    .and_then(Value::as_str)
                    .map(str::to_string)
                    .or_else(|| content.pointer("/resource/uri").and_then(Value::as_str).map(str::to_string))
                    .unwrap_or_default(),
                Some("resource_link") => content.get("uri").and_then(Value::as_str).unwrap_or("").to_string(),
                _ => String::new(),
            };
            if !text.is_empty() {
                parts.push(text);
            }
        }
    }
    parts.join("\n\n")
}

/// Blocking `prompts/get` for one server. Arguments must be strings; result
/// messages/content are bounded and normalized.
pub fn get_prompt_blocking(directory: &str, server: &str, name: &str, arguments: &Value) -> Result<Value, String> {
    if directory.is_empty() || server.is_empty() {
        return Err("MCP prompt get requires a directory and server".to_string());
    }
    if name.trim().is_empty() {
        return Err("MCP prompt name must not be empty".to_string());
    }
    let mut params = json!({"name": name});
    match arguments {
        Value::Null => {}
        Value::Object(arguments) => {
            if arguments.len() > MAX_PROMPT_ARGUMENTS {
                return Err(format!("prompt arguments exceed {MAX_PROMPT_ARGUMENTS} entries"));
            }
            let mut clean = serde_json::Map::new();
            for (key, value) in arguments {
                if key.is_empty() {
                    return Err("prompt argument name must not be empty".to_string());
                }
                let Some(value) = value.as_str() else {
                    return Err(format!("prompt argument '{key}' must be a string"));
                };
                if key.len() > 256 || value.len() > MAX_PROMPT_ARGUMENT_BYTES {
                    return Err(format!("prompt argument '{key}' is too large"));
                }
                clean.insert(key.clone(), json!(value));
            }
            params["arguments"] = Value::Object(clean);
        }
        _ => return Err("prompt arguments must be an object of strings".to_string()),
    }
    let handle = handle_for_call(directory, server)?;
    let wait_deadline = Instant::now() + handle.timeouts().startup + handle.timeouts().catalog + Duration::from_millis(100);
    handle.wait_until_ready(wait_deadline)?;
    if !handle.capabilities_snapshot().prompts {
        return Err(format!("MCP server '{server}' does not support prompts"));
    }
    let result = handle.request("prompts/get", &params, handle.timeouts().execution)?;
    normalize_prompt_result(&result)
}

/// Async-friendly `prompts/get` wrapper offloading to `spawn_blocking`.
pub async fn get_prompt(directory: &str, server: &str, name: &str, arguments: Value) -> Result<Value, String> {
    let directory = directory.to_string();
    let server = server.to_string();
    let name = name.to_string();
    tokio::task::spawn_blocking(move || get_prompt_blocking(&directory, &server, &name, &arguments))
        .await
        .map_err(|error| format!("MCP prompt get task failed: {error}"))?
}

fn resource_subscription_request(directory: &str, server: &str, uri: &str, method: &str) -> Result<Value, String> {
    if directory.is_empty() || server.is_empty() || uri.trim().is_empty() {
        return Err("MCP resource subscription requires a directory, server, and URI".to_string());
    }
    if uri.len() > MAX_RESOURCE_URI_BYTES {
        return Err(format!("MCP resource URI exceeds {MAX_RESOURCE_URI_BYTES} bytes"));
    }
    let handle = handle_for_call(directory, server)?;
    let wait_deadline = Instant::now() + handle.timeouts().startup + handle.timeouts().catalog + Duration::from_millis(100);
    handle.wait_until_ready(wait_deadline)?;
    let capabilities = handle.capabilities_snapshot();
    if !capabilities.resources {
        return Err(format!("MCP server '{server}' does not support resources"));
    }
    if !capabilities.resources_subscribe {
        return Err(format!("MCP server '{server}' does not support resource subscriptions"));
    }
    handle.request(method, &json!({"uri": uri}), handle.timeouts().catalog)
}

/// Subscribe to updates for `uri` when the server advertises
/// `resources.subscribe`.
pub fn subscribe_resource_blocking(directory: &str, server: &str, uri: &str) -> Result<Value, String> {
    resource_subscription_request(directory, server, uri, "resources/subscribe")
}

/// Unsubscribe from updates for `uri` when the server advertises
/// `resources.subscribe`.
pub fn unsubscribe_resource_blocking(directory: &str, server: &str, uri: &str) -> Result<Value, String> {
    resource_subscription_request(directory, server, uri, "resources/unsubscribe")
}

/// Version digest for an MCP-origin skill. Mirrors upstream
/// `McpSkillPlugin.parseEntry` (`sha256:` over length-prefixed server,
/// skill URI and sorted file digests): here the server, prompt URI and
/// canonical prompt manifest together change the version whenever the
/// server's prompt listing for the skill changes.
fn prompt_skill_version(server: &str, path: &str, prompt: &Value) -> String {
    let manifest = serde_json::to_string(prompt).unwrap_or_default();
    let parts = [server.to_owned(), path.to_owned(), manifest];
    let mut hasher = Sha256::new();
    for part in parts {
        hasher.update(format!("{}:", part.len()).as_bytes());
        hasher.update(part.as_bytes());
    }
    format!("sha256:{:x}", hasher.finalize())
}

fn prompt_skill_entry(server: &str, prompt: &Value) -> Option<(Value, String)> {
    let name = prompt.get("name").and_then(Value::as_str).filter(|name| !name.is_empty())?;
    let display_name = prompt
        .get("title")
        .and_then(Value::as_str)
        .filter(|title| !title.is_empty())
        .unwrap_or(name);
    let description = prompt.get("description").and_then(Value::as_str).unwrap_or("");
    let path = format!("mcp://{server}/prompts/{name}");
    let version = prompt_skill_version(server, &path, prompt);
    Some((
        json!({
            "id": format!("mcp:{server}:{name}"),
            "name": display_name,
            "description": description,
            "path": path,
            "content": "",
        }),
        version,
    ))
}

fn local_mcp_skills_with_versions(dir: &str) -> Vec<(Value, String)> {
    let mut out = Vec::new();
    for handle in sorted_handles_for_dir(dir) {
        handle.refresh_dirty_catalogs();
        let inner = lock(&handle.inner);
        if !matches!(inner.phase, Phase::Connected) || !inner.capabilities.prompts {
            continue;
        }
        for prompt in &inner.prompts {
            if let Some(skill) = prompt_skill_entry(&handle.name, prompt) {
                out.push(skill);
            }
        }
    }
    out
}

/// MCP prompt-backed skills for `dir` (always enabled on 2.6).
/// Skills carry empty `content`; their body is fetched on demand from
/// `prompts/get`.
pub fn local_mcp_skills(dir: &str) -> Vec<Value> {
    local_mcp_skills_with_versions(dir).into_iter().map(|(skill, _)| skill).collect()
}

/// Version digest of the MCP-origin skill `id` when currently listed for
/// `dir`; `None` for filesystem skills or unknown ids.
pub(crate) fn mcp_skill_version(dir: &str, id: &str) -> Option<String> {
    if !id.starts_with("mcp:") {
        return None;
    }
    local_mcp_skills_with_versions(dir)
        .into_iter()
        .find(|(skill, _)| skill.get("id").and_then(Value::as_str) == Some(id))
        .map(|(_, version)| version)
}

/// Pure shape of upstream `Skill.approval`: filesystem skills assert and
/// save their plain id; MCP-origin skills assert `[id, id@version]` and
/// save only the exact `id@version` so a changed skill asks again.
pub(crate) fn skill_permission_approval_with_version(id: &str, version: Option<&str>) -> (Vec<String>, Vec<String>) {
    match version {
        Some(version) => {
            let versioned = format!("{id}@{version}");
            (vec![id.to_string(), versioned.clone()], vec![versioned])
        }
        None => (vec![id.to_string()], vec![id.to_string()]),
    }
}

/// Upstream `Skill.approval(skill.id)` for the skill tool's permission
/// assertion. The directory is the server/session project directory that
/// owns the configured MCP prompt catalog.
pub(crate) fn skill_permission_approval(dir: &str, id: &str) -> (Vec<String>, Vec<String>) {
    let version = mcp_skill_version(dir, id);
    skill_permission_approval_with_version(id, version.as_deref())
}

/// Built-in skills + filesystem config skills + MCP prompt-backed skills
/// (deduped by id). Upstream order: opencode/report first, then disk/MCP
/// skills (which may override same ids), then the browser skill unless a
/// skill with that id already exists.
pub fn all_skills(dir: &str) -> Vec<Value> {
    let mut skills = crate::config::discover_skills(dir);
    for skill in local_mcp_skills(dir) {
        let id = skill.get("id").and_then(Value::as_str);
        if !skills.iter().any(|existing| existing.get("id").and_then(Value::as_str) == id) {
            skills.push(skill);
        }
    }
    let mut builtins = crate::skills_builtin::builtin_skills(dir);
    // Browser is appended last and never overrides an existing id.
    let browser = builtins.pop();
    for builtin in builtins {
        let id = builtin.get("id").and_then(Value::as_str);
        if !skills.iter().any(|existing| existing.get("id").and_then(Value::as_str) == id) {
            skills.insert(0, builtin);
        }
    }
    // Keep opencode/report first in upstream order.
    let order = |id: &str| match id {
        "opencode" => Some(0),
        "report" => Some(1),
        _ => None,
    };
    skills.sort_by_key(|skill| {
        let id = skill.get("id").and_then(Value::as_str).unwrap_or("");
        order(id).unwrap_or(usize::MAX)
    });
    if let Some(browser) = browser
        && let Some(id) = browser.get("id").and_then(Value::as_str)
        && !skills.iter().any(|existing| existing.get("id").and_then(Value::as_str) == Some(id))
    {
        skills.push(browser);
    }
    skills
}

/// Resolved skill body ready for prompt/session attachment.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ResolvedSkill {
    pub id: String,
    pub name: String,
    pub text: String,
    pub path: String,
    pub server: Option<String>,
    pub prompt: Option<String>,
}

/// Resolve a local filesystem skill or an MCP prompt skill (`mcp:<server>:<name>`)
/// and fetch its body. Must be called from a blocking context.
pub fn resolve_skill_blocking(directory: &str, id: &str, arguments: Option<&Value>) -> Result<Option<ResolvedSkill>, String> {
    if let Some(skill) = all_skills(directory)
        .into_iter()
        .find(|skill| skill.get("id").and_then(Value::as_str) == Some(id) || skill.get("name").and_then(Value::as_str) == Some(id))
        .filter(|skill| !skill.get("id").and_then(Value::as_str).is_some_and(|id| id.starts_with("mcp:")))
    {
        let skill_id = skill.get("id").and_then(Value::as_str).unwrap_or(id).to_string();
        return Ok(Some(ResolvedSkill {
            id: skill_id,
            name: skill.get("name").and_then(Value::as_str).unwrap_or(id).to_string(),
            text: skill.get("content").and_then(Value::as_str).unwrap_or("").to_string(),
            path: skill.get("path").and_then(Value::as_str).unwrap_or("").to_string(),
            server: None,
            prompt: None,
        }));
    }
    let (server, prompt) = match id.strip_prefix("mcp:").and_then(|rest| rest.split_once(':')) {
        Some((server, prompt)) => (server.to_string(), prompt.to_string()),
        None => return Ok(None),
    };
    ensure_mcp_for_location(directory);
    await_local_mcp_startup(directory, DEFAULT_STARTUP_GRACE);
    let skill_entry = local_mcp_skills(directory)
        .into_iter()
        .find(|skill| skill.get("id").and_then(Value::as_str) == Some(id));
    let display_name = skill_entry
        .as_ref()
        .and_then(|skill| skill.get("name").and_then(Value::as_str))
        .unwrap_or(&prompt)
        .to_string();
    let args = arguments.cloned().unwrap_or_else(|| json!({}));
    let result = get_prompt_blocking(directory, &server, &prompt, &args)?;
    let text = prompt_result_text(&result);
    Ok(Some(ResolvedSkill {
        id: format!("mcp:{server}:{prompt}"),
        name: display_name,
        text,
        path: format!("mcp://{server}/prompts/{prompt}"),
        server: Some(server),
        prompt: Some(prompt),
    }))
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

fn wait_handle_ready_for_call(handle: &Arc<ServerHandle>) -> Result<(), String> {
    let deadline = Instant::now() + handle.timeouts().startup + handle.timeouts().catalog + Duration::from_millis(100);
    handle.wait_until_ready(deadline)
}

/// List every valid event type advertised by a connected MCP server
/// (`events/list`, all delivery modes).
pub fn list_mcp_events_blocking(directory: &str, server: &str) -> Result<Vec<Value>, String> {
    if directory.is_empty() || server.is_empty() {
        return Err("MCP event list requires a directory and server".to_string());
    }
    let handle = handle_for_call(directory, server)?;
    wait_handle_ready_for_call(&handle)?;
    if !handle.has_events() {
        return Err(format!("MCP server {server} is not connected or offers no events"));
    }
    handle.list_all_event_types()
}

/// Validate an MCP event type offers push delivery and that the arguments
/// match its input schema (`AutomationEvent.check`).
pub fn check_mcp_event_blocking(directory: &str, server: &str, event_name: &str, arguments: &Value) -> Result<Value, String> {
    if directory.is_empty() || server.is_empty() {
        return Err("MCP event check requires a directory and server".to_string());
    }
    if event_name.is_empty() {
        return Err(format!("No push event type {event_name} on MCP server {server}"));
    }
    let normalized = if arguments.is_null() {
        json!({})
    } else if arguments.is_object() {
        arguments.clone()
    } else {
        return Err(format!("Arguments for {event_name} do not match its inputSchema"));
    };
    let handle = handle_for_call(directory, server)?;
    wait_handle_ready_for_call(&handle)?;
    handle.resolve_push_event(server, event_name, &normalized)
}

/// Open a live `events/stream` subscription for one push event type.
/// Arguments are optional in the stream params; validation treats absent
/// arguments as `{}`. The stream starts from `cursor` when present (with
/// the default one-hour replay window) or from now otherwise.
pub async fn open_mcp_event_stream(
    directory: &str,
    server: &str,
    event_name: &str,
    arguments: Option<Value>,
    cursor: Option<String>,
) -> Result<McpEventStream, String> {
    let directory = directory.to_string();
    let server = server.to_string();
    let event_name = event_name.to_string();
    tokio::task::spawn_blocking(move || -> Result<McpEventStream, String> {
        if directory.is_empty() || server.is_empty() || event_name.is_empty() {
            return Err("MCP event stream requires a directory, server, and event name".to_string());
        }
        let handle = handle_for_call(&directory, &server)?;
        wait_handle_ready_for_call(&handle)?;
        handle.start_event_stream(&server, &event_name, arguments, cursor)
    })
    .await
    .map_err(|error| format!("MCP event stream task failed: {error}"))?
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
    let base_timeouts = base_timeouts_for_dir(dir);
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
            match parse_server_entry(name, &enabled, &base_timeouts, true).map(|server| server.kind) {
                Some(ParsedServerKind::Local(local)) => (ServerConfig::Local(local), true),
                Some(ParsedServerKind::Remote(remote)) => (ServerConfig::Remote(remote), true),
                Some(ParsedServerKind::Invalid(error)) => return Err(error),
                _ => return Err(format!("MCP server '{name}' is disabled")),
            }
        }
        // A known server whose config is invalid already reports `failed` in
        // server_statuses; connecting it is a no-op ACK rather than a 400.
        ParsedServerKind::Invalid(_) => {
            if let Some(old) = lock(&*REGISTRY).remove(&key) {
                stop_handle(old);
            }
            return Ok(());
        }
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
        return Err(error);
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
fn validate_add_server_shape(config: &Value) -> Result<(), String> {
    let Some(object) = config.as_object() else {
        return Err("MCP server config must be an object".to_string());
    };
    match object.get("type").and_then(Value::as_str) {
        Some("local") => parse_local_config(config, &McpTimeouts::default()).map(|_| ()),
        Some("remote") => {
            if object.get("url").and_then(Value::as_str).is_none() {
                return Err("MCP remote server config is missing a url string".to_string());
            }
            Ok(())
        }
        Some(other) => Err(format!("unsupported MCP server type: {other}")),
        None => Err("MCP server config is missing a type".to_string()),
    }
}

pub fn add_server(dir: &str, name: &str, config: &Value) -> Result<(), String> {
    // Structural validation precedes every mutation of overrides/tombstones/
    // force-connect/registry state. Remote URL/header semantic errors are
    // still stored and surfaced as a `failed` status row, matching connect.
    validate_add_server_shape(config)?;
    let parsed = configured_entries_with_status(name, config).ok_or_else(|| "invalid MCP server config".to_string())?;
    // Validate the underlying shape too when disabled so malformed configs
    // are rejected before mutating overrides/tombstones/handles.
    if matches!(&parsed.kind, ParsedServerKind::Disabled) {
        let mut enabled = config.clone();
        if let Some(obj) = enabled.as_object_mut() {
            obj.remove("disabled");
            obj.remove("enabled");
        }
        if let Some(inner) = parse_server_entry(name, &enabled, &base_timeouts_for_dir(dir), true)
            && let ParsedServerKind::Invalid(error) = inner.kind
        {
            return Err(error);
        }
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
    fn mcp_skill_versions_and_permission_approval_resource_save() {
        let prompt = json!({"name": "greet", "description": "Greeting", "arguments": [{"name": "who"}]});
        let path = "mcp://devserver/prompts/greet";
        let version = prompt_skill_version("devserver", path, &prompt);
        assert_eq!(version.len(), "sha256:".len() + 64);
        assert!(version.starts_with("sha256:"));
        assert!(
            version["sha256:".len()..]
                .chars()
                .all(|c| c.is_ascii_hexdigit() && !c.is_ascii_uppercase())
        );
        assert_eq!(version, prompt_skill_version("devserver", path, &prompt));
        assert_ne!(
            version,
            prompt_skill_version("devserver", path, &json!({"name": "greet", "description": "Changed"}))
        );
        assert_ne!(version, prompt_skill_version("other", path, &prompt));

        assert_eq!(
            skill_permission_approval_with_version("mcp:devserver:greet", Some("sha256:abc")),
            (
                vec!["mcp:devserver:greet".to_string(), "mcp:devserver:greet@sha256:abc".to_string()],
                vec!["mcp:devserver:greet@sha256:abc".to_string()]
            )
        );
        assert_eq!(
            skill_permission_approval_with_version("local-skill", None),
            (vec!["local-skill".to_string()], vec!["local-skill".to_string()])
        );
    }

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
    /// `FAKE_MCP_INIT_SLEEP_MS`, `FAKE_MCP_MODERN`. Logs initialize/call events
    /// as JSON lines.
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
modern = os.environ.get("FAKE_MCP_MODERN") == "1"
if modern:
    tools.append({"name": "trigger_listen_change", "description": "Adds a listen tool", "inputSchema": {"type": "object"}})
    tools.append({"name": "close_listen", "description": "Closes the listen stream", "inputSchema": {"type": "object"}})
listen_id = None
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
        elif modern:
            send({"jsonrpc": "2.0", "id": mid, "result": {"protocolVersion": "2026-07-28", "capabilities": {"tools": {"listChanged": True}, "resources": {"listChanged": True}, "prompts": {"listChanged": True}}, "serverInfo": {"name": "fake", "version": "1"}}})
        else:
            send({"jsonrpc": "2.0", "id": mid, "result": {"protocolVersion": "2025-11-25", "capabilities": {"tools": {"listChanged": True}}, "serverInfo": {"name": "fake", "version": "1"}}})
    elif method == "notifications/initialized":
        pass
    elif method == "notifications/cancelled":
        if modern:
            # Exercise disconnect while the child is still handling the notification.
            time.sleep(0.025)
        log({"event": "cancelled", "params": msg.get("params") or {}})
    elif method == "subscriptions/listen":
        listen_id = mid
        params = msg.get("params") or {}
        log({"event": "listen", "id": mid, "params": params})
        notifications = {"toolsListChanged": True, "resourcesListChanged": True, "promptsListChanged": True}
        send({"jsonrpc": "2.0", "method": "notifications/subscriptions/acknowledged", "params": {"notifications": notifications, "_meta": {"io.modelcontextprotocol/subscriptionId": mid}}})
    elif method == "resources/list":
        send({"jsonrpc": "2.0", "id": mid, "result": {"resources": []}})
    elif method == "resources/templates/list":
        send({"jsonrpc": "2.0", "id": mid, "result": {"resourceTemplates": []}})
    elif method == "prompts/list":
        send({"jsonrpc": "2.0", "id": mid, "result": {"prompts": []}})
    elif method == "tools/list":
        log({"event": "tools/list", "count": len(tools)})
        if modern and listen_id is not None:
            # Keep a catalog refresh pending when the test disconnects.
            time.sleep(0.025)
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
        elif name == "trigger_listen_change":
            if not any(t.get("name") == "listen_fresh_tool" for t in tools):
                tools.append({"name": "listen_fresh_tool", "description": "Fresh listen", "inputSchema": {"type": "object"}})
            log({"event": "trigger_listen_change", "listen_id": listen_id})
            send({"jsonrpc": "2.0", "id": mid, "result": {"content": [{"type": "text", "text": "listen_changed"}]}})
            if listen_id is not None:
                send({"jsonrpc": "2.0", "method": "notifications/tools/list_changed", "params": {"_meta": {"io.modelcontextprotocol/subscriptionId": listen_id}}})
        elif name == "close_listen":
            send({"jsonrpc": "2.0", "id": mid, "result": {"content": [{"type": "text", "text": "closed"}]}})
            if listen_id is not None:
                closing = listen_id
                listen_id = None
                log({"event": "close_listen", "id": closing})
                send({"jsonrpc": "2.0", "id": closing, "result": {"resultType": "complete", "_meta": {"io.modelcontextprotocol/subscriptionId": closing}}})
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

    #[test]
    fn add_server_validates_shape_before_mutating_and_surfaces_semantic_failures() {
        let root = unique_temp_dir("add-validation");
        let dir_str = root.display().to_string();
        write_config(&root, &json!({}));

        // Structural invalids are rejected without leaving an override/row.
        for (name, cfg) in [
            ("missing_type", json!({"command": ["/bin/echo"]})),
            ("bad_type", json!({"type": "http", "url": "https://example.invalid"})),
            ("local_no_command", json!({"type": "local"})),
            ("local_empty_command", json!({"type": "local", "command": []})),
            ("local_bad_command", json!({"type": "local", "command": ["/bin/echo", 7]})),
            ("remote_no_url", json!({"type": "remote"})),
            (
                "disabled_bad_remote",
                json!({"type": "remote", "url": "ftp://example.invalid", "disabled": true}),
            ),
        ] {
            assert!(add_server(&dir_str, name, &cfg).is_err(), "{name} should be rejected");
            assert!(!server_configured(&dir_str, name), "{name} must not be configured");
            assert!(
                server_statuses(&dir_str).iter().all(|row| row["name"] != name),
                "{name} must not appear in statuses"
            );
            let key = (dir_str.clone(), name.to_string());
            assert!(!lock(&*OVERRIDES).contains_key(&key), "{name} mutated overrides");
            assert!(!lock(&*TOMBSTONES).contains(&key), "{name} mutated tombstones");
        }

        // Schema-valid remote configs with semantic URL/header errors are
        // accepted and reported as failed status rows (never a panic/400).
        add_server(&dir_str, "bad_url", &json!({"type": "remote", "url": "ftp://example.invalid/mcp"})).unwrap();
        add_server(
            &dir_str,
            "bad_headers",
            &json!({"type": "remote", "url": "http://127.0.0.1:9/mcp", "headers": {"X-Bad": 7}}),
        )
        .unwrap();
        let statuses = server_statuses(&dir_str);
        let by_name = |name: &str| statuses.iter().find(|row| row["name"] == name).cloned().unwrap_or(Value::Null);
        assert_eq!(by_name("bad_url")["status"]["status"], "failed");
        assert!(
            by_name("bad_url")["status"]["error"]
                .as_str()
                .unwrap_or("")
                .contains("Invalid MCP server URL")
        );
        assert_eq!(by_name("bad_headers")["status"]["status"], "failed");
        assert!(by_name("bad_headers")["status"]["error"].as_str().unwrap_or("").contains("header"));
        assert!(server_configured(&dir_str, "bad_url"));
        // Connecting a configured failure ACKs (status already failed).
        connect_server(&dir_str, "bad_url").unwrap();
        assert_eq!(
            server_statuses(&dir_str).into_iter().find(|row| row["name"] == "bad_url").unwrap()["status"]["status"],
            "failed"
        );
        shutdown_for_directory(&dir_str);
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn remove_tombstone_hides_configured_and_add_clears_it() {
        let root = unique_temp_dir("tombstone");
        let dir_str = root.display().to_string();
        write_config(
            &root,
            &json!({"mcp": {"servers": {
                "gone": {"type": "local", "command": ["/bin/echo"], "disabled": true}
            }}}),
        );
        assert!(server_configured(&dir_str, "gone"));
        assert_eq!(server_statuses(&dir_str).len(), 1);
        remove_server(&dir_str, "gone").unwrap();
        assert!(!server_configured(&dir_str, "gone"), "tombstone hides configured status");
        assert!(server_statuses(&dir_str).is_empty(), "tombstone hides status row");
        assert!(connect_server(&dir_str, "gone").is_err());
        assert!(disconnect_server(&dir_str, "gone").is_err());
        assert!(remove_server(&dir_str, "gone").is_err());

        add_server(
            &dir_str,
            "gone",
            &json!({"type": "local", "command": ["/bin/echo"], "disabled": true}),
        )
        .unwrap();
        assert!(server_configured(&dir_str, "gone"), "add clears tombstone");
        assert_eq!(server_statuses(&dir_str).len(), 1);
        // remove existing override also tombstones and clears runtime state.
        remove_server(&dir_str, "gone").unwrap();
        assert!(!server_configured(&dir_str, "gone"));
        assert_eq!(server_statuses(&dir_str).len(), 0);
        shutdown_for_directory(&dir_str);
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn force_connect_overrides_disabled_until_disconnect() {
        let root = unique_temp_dir("force-connect");
        let dir_str = root.display().to_string();
        let server = setup_fake(&root, "off", json!({}));
        let mut disabled = server.clone();
        disabled["disabled"] = json!(true);
        write_config(&root, &json!({"mcp": {"servers": {"off": disabled}}}));

        ensure_mcp_for_location(&dir_str);
        std::thread::sleep(Duration::from_millis(60));
        assert_eq!(
            server_statuses(&dir_str)[0]["status"]["status"],
            "disabled",
            "disabled server must not start on ensure"
        );
        assert!(live_pid(&dir_str, "off").is_none());

        connect_server(&dir_str, "off").unwrap();
        wait_connected(&dir_str, "off");
        assert_eq!(
            server_statuses(&dir_str)[0]["status"]["status"],
            "connected",
            "forced connect overrides disabled config"
        );
        assert!(lock(&*FORCE_CONNECT).contains(&(dir_str.clone(), "off".to_string())));
        ensure_mcp_for_location(&dir_str);
        assert_eq!(server_statuses(&dir_str)[0]["status"]["status"], "connected");

        disconnect_server(&dir_str, "off").unwrap();
        assert_eq!(server_statuses(&dir_str)[0]["status"]["status"], "disabled");
        assert!(!lock(&*FORCE_CONNECT).contains(&(dir_str.clone(), "off".to_string())));
        ensure_mcp_for_location(&dir_str);
        std::thread::sleep(Duration::from_millis(60));
        assert_eq!(
            server_statuses(&dir_str)[0]["status"]["status"],
            "disabled",
            "disconnect clears forced override"
        );
        assert!(live_pid(&dir_str, "off").is_none());
        cleanup(&dir_str, "off", &root);
    }

    #[test]
    fn writer_queue_is_bounded_and_full_queue_fails_server() {
        let root = unique_temp_dir("writer-queue");
        let dir_str = root.display().to_string();
        let config = LocalServerConfig {
            command: vec!["/bin/cat".to_string()],
            cwd: None,
            environment: HashMap::new(),
            timeouts: McpTimeouts::default(),
        };
        let handle = ServerHandle::new(&dir_str, "queue", ServerConfig::Local(config));
        let (tx, rx) = mpsc::sync_channel::<String>(1);
        assert_eq!(WRITER_QUEUE_CAPACITY, 64);
        *lock(&handle.writer_tx) = Some(tx);
        assert!(handle.send_frame(&json!({"n": 1})).is_ok());
        let error = handle.send_frame(&json!({"n": 2})).expect_err("second frame fills bounded queue");
        assert!(error.contains("write queue full"), "error={error}");
        assert!(matches!(handle.phase(), Phase::Dead(_)), "full queue marks server dead");
        assert_eq!(rx.try_recv().unwrap(), "{\"n\":1}\n");
        drop(rx);
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn shutdown_for_directory_reaps_children_and_clears_forced_state() {
        let root = unique_temp_dir("shutdown-dir");
        let dir_str = root.display().to_string();
        let server = setup_fake(&root, "shut", json!({}));
        write_config(
            &root,
            &json!({"mcp": {"servers": {
                "shut": server,
                "off": {"type": "local", "command": ["/bin/echo"], "disabled": true}
            }}}),
        );
        ensure_mcp_for_location(&dir_str);
        await_local_mcp_startup(&dir_str, DEFAULT_STARTUP_GRACE);
        wait_connected(&dir_str, "shut");
        let pid = live_pid(&dir_str, "shut").expect("child pid");
        connect_server(&dir_str, "off").unwrap();
        assert!(lock(&*FORCE_CONNECT).contains(&(dir_str.clone(), "off".to_string())));

        shutdown_for_directory(&dir_str);
        assert!(live_pid(&dir_str, "shut").is_none(), "child reaped");
        assert!(!lock(&*FORCE_CONNECT).contains(&(dir_str.clone(), "off".to_string())));
        let statuses = server_statuses(&dir_str);
        let by_name = |name: &str| statuses.iter().find(|row| row["name"] == name).cloned().unwrap_or(Value::Null);
        assert_eq!(by_name("shut")["status"]["status"], "pending");
        assert_eq!(by_name("off")["status"]["status"], "disabled");
        // Process no longer alive after shutdown (kill(pid, 0) fails).
        #[cfg(unix)]
        {
            let alive = Command::new("kill")
                .args(["-0", &pid.to_string()])
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .status()
                .is_ok_and(|status| status.success());
            assert!(!alive, "killed MCP child {pid} should be gone");
        }
        cleanup(&dir_str, "shut", &root);
    }

    #[test]
    fn list_kinds_from_capabilities_and_filter_parsing() {
        let caps = ServerCapabilities {
            tools: true,
            tools_list_changed: true,
            resources: true,
            resources_subscribe: false,
            resources_list_changed: true,
            prompts: true,
            prompts_list_changed: true,
            ..ServerCapabilities::default()
        };
        let kinds = ListKinds::from_capabilities(&caps);
        assert_eq!(
            kinds,
            ListKinds {
                tools: true,
                resources: true,
                prompts: true
            }
        );
        assert_eq!(
            kinds.filter_json(),
            json!({
                "toolsListChanged": true,
                "resourcesListChanged": true,
                "promptsListChanged": true
            })
        );
        assert_eq!(parse_list_filter(&kinds.filter_json()), Some(kinds));
        assert_eq!(
            parse_list_filter(&json!({"promptsListChanged": true, "extension": {"x": 1}})),
            Some(ListKinds {
                tools: false,
                resources: false,
                prompts: true
            })
        );
        assert_eq!(parse_list_filter(&json!({"toolsListChanged": "yes"})), None);
        assert_eq!(parse_list_filter(&json!([])), None);

        // listChanged only counts when the group capability itself is present.
        let tools_without_changed = ServerCapabilities {
            tools: true,
            ..ServerCapabilities::default()
        };
        assert!(ListKinds::from_capabilities(&tools_without_changed).is_empty());
        let changed_without_group = ServerCapabilities {
            tools_list_changed: true,
            resources_list_changed: true,
            prompts_list_changed: true,
            ..ServerCapabilities::default()
        };
        assert!(ListKinds::from_capabilities(&changed_without_group).is_empty());

        let params = with_modern_listen_meta(kinds);
        assert_eq!(
            params["notifications"],
            json!({
                "toolsListChanged": true,
                "resourcesListChanged": true,
                "promptsListChanged": true
            })
        );
        assert_eq!(params["_meta"]["io.modelcontextprotocol/protocolVersion"], MODERN_PROTOCOL_VERSION);
    }

    #[test]
    fn list_listen_process_json_routes_ack_changes_terminal_and_mismatches() {
        fn process(value: &Value, id: u64) -> (bool, Vec<ListListenEvent>) {
            let mut events = Vec::new();
            let consumed = list_listen_process_json(value, id, &mut |event| events.push(event));
            (consumed, events)
        }

        let ack = json!({
            "jsonrpc": "2.0",
            "method": "notifications/subscriptions/acknowledged",
            "params": {
                "notifications": {"toolsListChanged": true},
                "_meta": {"io.modelcontextprotocol/subscriptionId": 9}
            }
        });
        assert_eq!(process(&ack, 9), (true, vec![ListListenEvent::Ack]));
        assert_eq!(process(&ack, 10), (false, Vec::new()));

        let changed = json!({
            "jsonrpc": "2.0",
            "method": "notifications/resources/list_changed",
            "params": {"_meta": {"io.modelcontextprotocol/subscriptionId": "9"}}
        });
        assert_eq!(process(&changed, 9), (true, vec![ListListenEvent::Changed(ListKind::Resources)]));
        let legacy_changed = json!({"jsonrpc": "2.0", "method": "notifications/tools/list_changed"});
        assert_eq!(process(&legacy_changed, 9), (false, Vec::new()));
        let other_subscription = json!({
            "jsonrpc": "2.0",
            "method": "notifications/tools/list_changed",
            "params": {"_meta": {"io.modelcontextprotocol/subscriptionId": 7}}
        });
        assert_eq!(process(&other_subscription, 9), (false, Vec::new()));

        let cancelled = json!({
            "jsonrpc": "2.0",
            "method": "notifications/cancelled",
            "params": {"requestId": 9}
        });
        assert_eq!(process(&cancelled, 9), (true, vec![ListListenEvent::Cancelled]));
        let cancelled_string = json!({
            "jsonrpc": "2.0",
            "method": "notifications/cancelled",
            "params": {"requestId": "9"}
        });
        assert_eq!(process(&cancelled_string, 9), (true, vec![ListListenEvent::Cancelled]));
        assert_eq!(process(&cancelled, 10), (false, Vec::new()));

        let result = json!({
            "jsonrpc": "2.0",
            "id": 9,
            "result": {"resultType": "complete", "_meta": {"io.modelcontextprotocol/subscriptionId": 9}}
        });
        assert_eq!(process(&result, 9), (true, vec![ListListenEvent::Closed]));
        assert_eq!(process(&result, 10), (false, Vec::new()));

        let error = json!({"jsonrpc": "2.0", "id": 9, "error": {"code": -32601, "message": "Method not found"}});
        let (consumed, events) = process(&error, 9);
        assert!(consumed);
        assert!(matches!(
            events.as_slice(),
            [ListListenEvent::Refused(message)] if message.contains("Method not found")
        ));
        let unrelated_response = json!({"jsonrpc": "2.0", "id": 4, "result": {}});
        assert_eq!(process(&unrelated_response, 9), (false, Vec::new()));
    }

    #[test]
    fn listen_backoff_is_bounded_and_jittered() {
        assert_eq!(LISTEN_BACKOFF_INITIAL_MS, 1_000);
        assert_eq!(LISTEN_BACKOFF_MAX_MS, 30_000);
        assert_eq!(LISTEN_POLL, Duration::from_millis(50));
        for attempt in [0u32, 1, 2, 3, 5, 10, 100] {
            let base_ms = LISTEN_BACKOFF_INITIAL_MS
                .saturating_mul(1u64 << attempt.min(20))
                .min(LISTEN_BACKOFF_MAX_MS);
            let mut saw_different = false;
            let first = listen_backoff_delay(attempt, listen_jitter_seed("srv", 1));
            for seed in 0..32u64 {
                let delay = listen_backoff_delay(attempt, listen_jitter_seed("srv", seed));
                assert!(delay <= Duration::from_millis(LISTEN_BACKOFF_MAX_MS));
                assert!(delay >= Duration::from_millis(base_ms / 2));
                assert!(delay <= Duration::from_millis(base_ms));
                saw_different |= delay != first;
            }
            assert!(saw_different, "jitter should vary for attempt {attempt}");
        }
        assert_eq!(listen_backoff_delay(3, 42), listen_backoff_delay(3, 42));
    }

    #[test]
    fn modern_stdio_listen_auto_relists_reconnects_and_cancels() {
        let root = unique_temp_dir("listen-stdio");
        let dir_str = root.display().to_string();
        let log = root.join("events.jsonl");
        let mut server = setup_fake(&root, "listen", json!({"FAKE_MCP_MODERN": "1"}));
        server["timeout"] = json!({"startup": 3000, "catalog": 3000, "execution": 3000});
        write_config(&root, &json!({"mcp": {"servers": {"listen": server}}}));
        ensure_mcp_for_location(&dir_str);
        await_local_mcp_startup(&dir_str, DEFAULT_STARTUP_GRACE);
        wait_connected(&dir_str, "listen");

        fn wait_log_events(log: &Path, predicate: impl Fn(&Value) -> bool, expected: usize) -> Vec<Value> {
            for _ in 0..600 {
                let events = read_events(log);
                if events.iter().filter(|event| predicate(*event)).count() >= expected {
                    return events;
                }
                std::thread::sleep(Duration::from_millis(10));
            }
            read_events(log)
        }
        let listen_events_after =
            |events: &[Value]| -> Vec<Value> { events.iter().filter(|event| event["event"] == "listen").cloned().collect() };

        let events = wait_log_events(&log, |event| event["event"] == "listen", 1);
        let listens = listen_events_after(&events);
        assert_eq!(listens.len(), 1, "listen should open after modern handshake");
        let params = &listens[0]["params"];
        assert_eq!(params["notifications"]["toolsListChanged"], true, "params={params}");
        assert_eq!(params["notifications"]["resourcesListChanged"], true, "params={params}");
        assert_eq!(params["notifications"]["promptsListChanged"], true, "params={params}");
        assert_eq!(
            params["_meta"]["io.modelcontextprotocol/protocolVersion"], MODERN_PROTOCOL_VERSION,
            "params={params}"
        );
        let listen_id = listens[0]["id"].as_u64().expect("listen id");

        // Ack triggers a relist of all subscribed catalogs.
        let events = wait_log_events(&log, |event| event["event"] == "tools/list", 2);
        let _ = listen_events_after(&events);
        assert!(
            !local_mcp_tools(&dir_str)[0]
                .1
                .iter()
                .any(|tool| tool["name"] == "listen_fresh_tool")
        );

        // list_changed on the listen stream auto-relists without a lazy lookup.
        call_tool_blocking(&dir_str, "listen", "trigger_listen_change", &json!({}), None).unwrap();
        let events = wait_log_events(&log, |event| event["event"] == "tools/list", 3);
        assert!(
            events.iter().filter(|event| event["event"] == "tools/list").count() >= 3,
            "listen change should automatically relist tools"
        );
        let mut fresh_cached = false;
        for _ in 0..300 {
            if local_mcp_tools(&dir_str)
                .first()
                .is_some_and(|(_, tools)| tools.iter().any(|tool| tool["name"] == "listen_fresh_tool"))
            {
                fresh_cached = true;
                break;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        assert!(fresh_cached, "listen change should update cached tools");

        // Graceful server close reconnects and relists on the new ack.
        call_tool_blocking(&dir_str, "listen", "close_listen", &json!({}), None).unwrap();
        let events = wait_log_events(&log, |event| event["event"] == "listen", 2);
        let listens = listen_events_after(&events);
        assert_eq!(listens.len(), 2, "closed listen stream should reopen");
        let latest_listen_id = listens[1]["id"].as_u64().expect("reopened listen id");
        assert_ne!(latest_listen_id, listen_id);
        let events = wait_log_events(&log, |event| event["event"] == "tools/list", 4);
        assert!(events.iter().filter(|event| event["event"] == "tools/list").count() >= 4);

        // Disconnect cancels the local listen request and stops reconnecting.
        disconnect_server(&dir_str, "listen").unwrap();
        let events = wait_log_events(
            &log,
            |event| event["event"] == "cancelled" && event["params"]["requestId"].as_u64() == Some(latest_listen_id),
            1,
        );
        let cancelled = events
            .iter()
            .any(|event| event["event"] == "cancelled" && event["params"]["requestId"].as_u64() == Some(latest_listen_id));
        assert!(
            cancelled,
            "disconnect should send notifications/cancelled for listen {latest_listen_id}: {events:?}"
        );
        std::thread::sleep(Duration::from_millis(1400));
        let listens_after = read_events(&log).iter().filter(|event| event["event"] == "listen").count();
        assert_eq!(listens_after, 2, "stopped listener must not reconnect");
        cleanup(&dir_str, "listen", &root);
    }

    #[derive(Default)]
    struct MockListenState {
        requests: Vec<Value>,
        headers: Vec<BTreeMap<String, String>>,
        listen_ids: Vec<u64>,
        tools_list_count: usize,
        fresh_tools: bool,
        streams: HashMap<u64, std::net::TcpStream>,
    }

    fn read_mock_request(stream: &mut std::net::TcpStream) -> Option<(BTreeMap<String, String>, Vec<u8>)> {
        let mut raw = Vec::new();
        let mut buf = [0u8; 4096];
        let header_end = loop {
            if let Some(position) = raw.windows(4).position(|window| window == b"\r\n\r\n") {
                break position + 4;
            }
            match stream.read(&mut buf) {
                Ok(0) | Err(_) => return None,
                Ok(n) => raw.extend_from_slice(&buf[..n]),
            }
        };
        let head = String::from_utf8_lossy(&raw[..header_end]).into_owned();
        let mut lines = head.split("\r\n");
        let _request_line = lines.next()?;
        let mut headers = BTreeMap::new();
        for line in lines {
            if let Some((name, value)) = line.split_once(':') {
                headers.insert(name.trim().to_ascii_lowercase(), value.trim().to_string());
            }
        }
        let length: usize = headers.get("content-length").and_then(|value| value.parse().ok()).unwrap_or(0);
        let mut body = raw[header_end..].to_vec();
        while body.len() < length {
            match stream.read(&mut buf) {
                Ok(0) | Err(_) => break,
                Ok(n) => body.extend_from_slice(&buf[..n]),
            }
        }
        body.truncate(length);
        Some((headers, body))
    }

    fn write_mock_json(stream: &mut std::net::TcpStream, value: &Value, extra_header: Option<(&str, &str)>) {
        let body = value.to_string();
        let extra = extra_header.map_or_else(String::new, |(name, value)| format!("{name}: {value}\r\n"));
        let response = format!(
            "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\n{extra}Content-Length: {}\r\nConnection: close\r\n\r\n{body}",
            body.len()
        );
        let _ = stream.write_all(response.as_bytes());
        let _ = stream.flush();
    }

    fn start_mock_listen_server() -> (String, Arc<Mutex<MockListenState>>, Arc<AtomicBool>, thread::JoinHandle<()>) {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("bind mock listen server");
        listener.set_nonblocking(true).expect("nonblocking listener");
        let addr = listener.local_addr().expect("mock addr");
        let state = Arc::new(Mutex::new(MockListenState::default()));
        let stop = Arc::new(AtomicBool::new(false));
        let state_for_thread = Arc::clone(&state);
        let stop_for_thread = Arc::clone(&stop);
        let handle = thread::spawn(move || {
            while !stop_for_thread.load(Ordering::SeqCst) {
                match listener.accept() {
                    Ok((mut stream, _)) => {
                        let _ = stream.set_read_timeout(Some(Duration::from_secs(3)));
                        let _ = stream.set_write_timeout(Some(Duration::from_secs(3)));
                        let Some((headers, body_bytes)) = read_mock_request(&mut stream) else {
                            continue;
                        };
                        let body: Value = serde_json::from_slice(&body_bytes).unwrap_or(Value::Null);
                        let method = body.get("method").and_then(Value::as_str).unwrap_or("").to_string();
                        let id = body.get("id").cloned().unwrap_or(Value::Null);
                        {
                            let mut guard = lock(&state_for_thread);
                            guard.requests.push(body.clone());
                            guard.headers.push(headers);
                        }
                        if method == "initialize" {
                            write_mock_json(
                                &mut stream,
                                &json!({"jsonrpc": "2.0", "id": id, "error": {"code": -32601, "message": "Method not found: initialize"}}),
                                None,
                            );
                        } else if method == "server/discover" {
                            write_mock_json(
                                &mut stream,
                                &json!({
                                    "jsonrpc": "2.0",
                                    "id": id,
                                    "result": {
                                        "supportedVersions": [MODERN_PROTOCOL_VERSION],
                                        "capabilities": {"tools": {"listChanged": true}}
                                    }
                                }),
                                Some(("mcp-session-id", "sess-listen")),
                            );
                        } else if method == "tools/list" {
                            let fresh = {
                                let mut guard = lock(&state_for_thread);
                                guard.tools_list_count += 1;
                                guard.fresh_tools
                            };
                            let mut tools = vec![json!({
                                "name": "echo", "description": "Echo", "inputSchema": {"type": "object"}
                            })];
                            if fresh {
                                tools.push(json!({
                                    "name": "http_fresh_tool", "description": "Fresh", "inputSchema": {"type": "object"}
                                }));
                            }
                            write_mock_json(&mut stream, &json!({"jsonrpc": "2.0", "id": id, "result": {"tools": tools}}), None);
                        } else if method == "subscriptions/listen" {
                            let Some(listen_id) = id.as_u64() else {
                                continue;
                            };
                            let head = "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nCache-Control: no-cache\r\nConnection: keep-alive\r\n\r\n";
                            if stream.write_all(head.as_bytes()).is_err() {
                                continue;
                            }
                            let ack = json!({
                                "jsonrpc": "2.0",
                                "method": "notifications/subscriptions/acknowledged",
                                "params": {
                                    "notifications": {"toolsListChanged": true},
                                    "_meta": {"io.modelcontextprotocol/subscriptionId": listen_id}
                                }
                            });
                            let frame = format!("data: {ack}\n\n");
                            if stream.write_all(frame.as_bytes()).is_err() {
                                continue;
                            }
                            let _ = stream.flush();
                            let mut guard = lock(&state_for_thread);
                            guard.listen_ids.push(listen_id);
                            guard.streams.insert(listen_id, stream);
                        } else if id.is_null() {
                            let _ = stream.write_all(b"HTTP/1.1 202 Accepted\r\nContent-Length: 0\r\nConnection: close\r\n\r\n");
                            let _ = stream.flush();
                        } else {
                            write_mock_json(
                                &mut stream,
                                &json!({"jsonrpc": "2.0", "id": id, "error": {"code": -32601, "message": format!("Method not found: {method}")}}),
                                None,
                            );
                        }
                    }
                    Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                        thread::sleep(Duration::from_millis(5));
                    }
                    Err(_) => break,
                }
            }
        });
        (format!("http://{addr}/mcp"), state, stop, handle)
    }

    fn wait_mock_until<T>(mut check: impl FnMut() -> Option<T>) -> T {
        for _ in 0..800 {
            if let Some(value) = check() {
                return value;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        panic!("timed out waiting for mock MCP listen state");
    }

    #[test]
    fn remote_modern_listen_sse_ack_change_reopen_and_cancel() {
        let root = unique_temp_dir("listen-http");
        let dir_str = root.display().to_string();
        let (url, state, stop, thread) = start_mock_listen_server();
        write_config(
            &root,
            &json!({"mcp": {"servers": {"remote": {
                "type": "remote",
                "url": url,
                "headers": {"X-Test": "listen-header"},
                "timeout": {"startup": 3000, "catalog": 3000, "execution": 3000}
            }}}}),
        );
        ensure_mcp_for_location(&dir_str);
        await_local_mcp_startup(&dir_str, DEFAULT_STARTUP_GRACE);
        wait_connected(&dir_str, "remote");

        let listen_id = wait_mock_until(|| {
            let guard = lock(&state);
            guard.listen_ids.first().copied()
        });
        let (listen_params, listen_headers) = {
            let guard = lock(&state);
            let index = guard
                .requests
                .iter()
                .position(|request| request["method"] == "subscriptions/listen")
                .expect("listen request recorded");
            (guard.requests[index]["params"].clone(), guard.headers[index].clone())
        };
        assert_eq!(listen_params["notifications"]["toolsListChanged"], true, "params={listen_params}");
        assert_eq!(
            listen_params["_meta"]["io.modelcontextprotocol/protocolVersion"],
            MODERN_PROTOCOL_VERSION
        );
        assert_eq!(listen_headers.get("mcp-session-id").map(String::as_str), Some("sess-listen"));
        assert_eq!(
            listen_headers.get("mcp-protocol-version").map(String::as_str),
            Some(MODERN_PROTOCOL_VERSION)
        );
        assert_eq!(listen_headers.get("x-test").map(String::as_str), Some("listen-header"));

        // Ack relists tools (initial handshake list + ack relist).
        wait_mock_until(|| {
            let guard = lock(&state);
            (guard.tools_list_count >= 2).then_some(())
        });
        assert!(!local_mcp_tools(&dir_str)[0].1.iter().any(|tool| tool["name"] == "http_fresh_tool"));

        {
            let mut guard = lock(&state);
            guard.fresh_tools = true;
            let stream = guard.streams.get_mut(&listen_id).expect("listen stream");
            let frame = json!({
                "jsonrpc": "2.0",
                "method": "notifications/tools/list_changed",
                "params": {"_meta": {"io.modelcontextprotocol/subscriptionId": listen_id}}
            });
            let data = format!("data: {frame}\n\n");
            stream.write_all(data.as_bytes()).expect("write changed frame");
            stream.flush().expect("flush changed frame");
        }
        wait_mock_until(|| {
            let guard = lock(&state);
            (guard.tools_list_count >= 3).then_some(())
        });
        wait_mock_until(|| {
            local_mcp_tools(&dir_str)
                .first()
                .and_then(|(_, tools)| tools.iter().any(|tool| tool["name"] == "http_fresh_tool").then_some(()))
        });
        let lists_before_close = lock(&state).tools_list_count;

        {
            let mut guard = lock(&state);
            let mut stream = guard.streams.remove(&listen_id).expect("listen stream");
            let frame = json!({
                "jsonrpc": "2.0",
                "id": listen_id,
                "result": {"resultType": "complete", "_meta": {"io.modelcontextprotocol/subscriptionId": listen_id}}
            });
            let data = format!("data: {frame}\n\n");
            stream.write_all(data.as_bytes()).expect("write close frame");
            stream.flush().expect("flush close frame");
        }
        let reopened_id = wait_mock_until(|| {
            let guard = lock(&state);
            (guard.listen_ids.len() >= 2).then(|| guard.listen_ids[1])
        });
        assert_ne!(reopened_id, listen_id);
        wait_mock_until(|| {
            let guard = lock(&state);
            (guard.tools_list_count > lists_before_close).then_some(())
        });

        let listens_before_disconnect = lock(&state).listen_ids.len();
        disconnect_server(&dir_str, "remote").unwrap();
        std::thread::sleep(Duration::from_millis(1400));
        assert_eq!(
            lock(&state).listen_ids.len(),
            listens_before_disconnect,
            "cancelled remote listener must not reopen"
        );
        stop.store(true, Ordering::SeqCst);
        let _ = thread.join();
        cleanup(&dir_str, "remote", &root);
    }
}

#[cfg(test)]
mod event_tests {
    use super::*;

    #[test]
    fn schema_matches_required_types_and_additional_properties() {
        let schema = json!({
            "type": "object",
            "properties": {"build": {"type": "integer"}, "status": {"enum": ["ok", "fail"]}},
            "required": ["build"],
            "additionalProperties": false
        });
        assert!(schema_matches(&schema, &json!({"build": 7})));
        assert!(schema_matches(&schema, &json!({"build": 7, "status": "ok"})));
        assert!(!schema_matches(&schema, &json!({"build": "wrong"})));
        assert!(!schema_matches(&schema, &json!({"build": 7, "unexpected": true})));
        assert!(!schema_matches(&schema, &json!({})));
        assert!(!schema_matches(&schema, &json!({"build": 7, "status": "other"})));
        assert!(!schema_matches(&schema, &json!([])));
        let any = json!({"anyOf": [{"type": "string"}, {"type": "null"}]});
        assert!(schema_matches(&any, &json!("x")));
        assert!(schema_matches(&any, &Value::Null));
        assert!(!schema_matches(&any, &json!(1)));
        let array = json!({"type": "array", "items": {"type": "integer"}});
        assert!(schema_matches(&array, &json!([1, 2, 3])));
        assert!(!schema_matches(&array, &json!([1, "two"])));
    }

    #[test]
    fn parse_event_updates_enforces_subscription_schema_and_names() {
        let meta = json!({"_meta": {"io.modelcontextprotocol/subscriptionId": 7}});
        let mut active_params = json!({"cursor": "c0", "truncated": true, "heartbeatMs": 30_000});
        active_params["_meta"] = meta["_meta"].clone();
        let (active, terminal) =
            parse_event_update("notifications/events/active", &active_params, "job.finished", &json!({})).expect("active update");
        assert!(!terminal);
        assert_eq!(
            active,
            McpEventStreamUpdate::Active {
                cursor: Some("c0".to_string()),
                truncated: true
            }
        );

        let payload_schema = json!({
            "type": "object",
            "properties": {"status": {"type": "string"}},
            "required": ["status"]
        });
        let mut event_params = json!({
            "eventId": "e1",
            "name": "job.finished",
            "timestamp": "2026-11-10T00:00:00Z",
            "data": {"status": "ok"},
            "cursor": "c1"
        });
        event_params["_meta"] = meta["_meta"].clone();
        let (update, terminal) =
            parse_event_update("notifications/events/event", &event_params, "job.finished", &payload_schema).expect("event update");
        assert!(!terminal);
        assert_eq!(
            update,
            McpEventStreamUpdate::Event {
                id: "e1".to_string(),
                name: "job.finished".to_string(),
                timestamp: "2026-11-10T00:00:00Z".to_string(),
                data: json!({"status": "ok"}),
                cursor: Some("c1".to_string()),
            }
        );
        // Wrong event name/data schema are dropped.
        let wrong_name = parse_event_update("notifications/events/event", &event_params, "other", &payload_schema);
        assert!(wrong_name.is_none());
        let mut wrong_data = event_params.clone();
        wrong_data["data"] = json!({"status": 1});
        assert!(parse_event_update("notifications/events/event", &wrong_data, "job.finished", &payload_schema).is_none());
        let mut invalid_name = event_params.clone();
        invalid_name["name"] = json!("");
        // Name must equal expected_name, so unknown/malformed names already drop.
        assert!(parse_event_update("notifications/events/event", &invalid_name, "job.finished", &payload_schema).is_none());

        // Active grants require a positive heartbeatMs; event timestamps must be ISO-8601.
        assert!(parse_event_update("notifications/events/active", &json!({"cursor": "c0"}), "job.finished", &json!({})).is_none());
        let mut bad_timestamp = event_params.clone();
        bad_timestamp["timestamp"] = json!("not-a-time");
        assert!(parse_event_update("notifications/events/event", &bad_timestamp, "job.finished", &payload_schema).is_none());

        let heartbeat = parse_event_update(
            "notifications/events/heartbeat",
            &json!({"cursor": null, "_meta": {"io.modelcontextprotocol/subscriptionId": 7}}),
            "job.finished",
            &payload_schema,
        );
        assert_eq!(heartbeat, Some((McpEventStreamUpdate::Heartbeat { cursor: None }, false)));
        let terminated = parse_event_update(
            "notifications/events/terminated",
            &json!({"error": {"code": -32024, "message": "revoked", "data": {"why": "policy"}}}),
            "job.finished",
            &payload_schema,
        );
        assert_eq!(
            terminated,
            Some((
                McpEventStreamUpdate::Terminated {
                    code: Some(-32024),
                    message: "revoked".to_string(),
                    data: Some(json!({"why": "policy"})),
                },
                true
            ))
        );
    }

    #[test]
    fn live_sse_parser_handles_chunk_boundaries_crlf_and_multiline_data() {
        let mut parser = LiveSseParser::new();
        let mut out = Vec::new();
        parser.feed(b": keepalive\r\ndata: {\"a\":\r\n", &mut out).expect("feed partial");
        assert!(out.is_empty());
        parser.feed(b"data: 1}\r\n\r\ndata: second\n\n", &mut out).expect("feed complete");
        assert_eq!(out, vec!["{\"a\":\n1}".to_string(), "second".to_string()]);
        out.clear();
        parser.feed(b"data: tail", &mut out).expect("feed tail");
        parser.finish(&mut out).expect("finish");
        assert_eq!(out, vec!["tail".to_string()]);
        let mut oversized = LiveSseParser::new();
        let big = format!("data: {}\n", "x".repeat(MAX_FRAME_BYTES + 1));
        assert!(oversized.feed(big.as_bytes(), &mut out).is_err());
    }

    #[test]
    fn event_stream_process_json_routes_updates_and_terminals() {
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        let schema = json!({"type": "object"});
        let event = json!({
            "jsonrpc": "2.0",
            "method": "notifications/events/event",
            "params": {
                "eventId": "e1",
                "name": "job.finished",
                "timestamp": "2026-11-10T00:00:00Z",
                "data": {},
                "cursor": "c1",
                "_meta": {"io.modelcontextprotocol/subscriptionId": 3}
            }
        });
        assert!(!event_stream_process_json(&event, 3, "job.finished", &schema, &tx));
        assert!(matches!(rx.try_recv(), Ok(McpEventStreamUpdate::Event { id, .. }) if id == "e1"));
        // Another stream id is ignored.
        assert!(!event_stream_process_json(&event, 4, "job.finished", &schema, &tx));
        assert!(rx.try_recv().is_err());
        // Close response ends the stream.
        let close = json!({"jsonrpc": "2.0", "id": 3, "result": {"resultType": "complete"}});
        assert!(event_stream_process_json(&close, 3, "job.finished", &schema, &tx));
        assert!(matches!(rx.try_recv(), Ok(McpEventStreamUpdate::End)));
        // Error response rejects it.
        let error = json!({"jsonrpc": "2.0", "id": 5, "error": {"code": -32024, "message": "Forbidden"}});
        assert!(event_stream_process_json(&error, 5, "job.finished", &schema, &tx));
        assert!(matches!(
            rx.try_recv(),
            Ok(McpEventStreamUpdate::Rejected { code: Some(-32024), message }) if message == "Forbidden"
        ));
        // Termination notification is terminal.
        let term = json!({
            "jsonrpc": "2.0",
            "method": "notifications/events/terminated",
            "params": {
                "error": {"code": -32024, "message": "gone"},
                "_meta": {"io.modelcontextprotocol/subscriptionId": 9}
            }
        });
        assert!(event_stream_process_json(&term, 9, "job.finished", &schema, &tx));
        assert!(matches!(rx.try_recv(), Ok(McpEventStreamUpdate::Terminated { .. })));
    }
}
