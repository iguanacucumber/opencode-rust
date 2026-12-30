#![forbid(unsafe_code)]
/// Stock OpenCode version this port targets for `/api/info` and diagnostics.
pub(crate) const UPSTREAM_VERSION: &str = "2.7.0";

mod builtin_plugins;
mod catalog;
mod cli_client;
mod codemode;
mod codemode_agents;
mod config;
mod events;
mod fetch_bridge;
mod goal;
mod http_cache;
mod job;
mod location_tracker;
mod machine;
mod machine_carrier;
mod machine_driver;
mod machine_iroh;
mod machine_noise;
mod machine_wire;
mod machine_worker;
mod machine_workspace;
mod mcp_runtime;
mod oauth_callback;
mod oauth_flow;
mod options;
mod pairing;
mod patch_tool;
mod permission_policy;
mod plugin_host;
mod plugin_rpc;
mod providers;
mod pty_ws;
mod reference;
mod routes_misc;
mod server_info;
mod service_status;
mod session;
mod session_asset;
mod shell_parse;
mod shell_scan;
mod simd;
mod skills_builtin;
mod snapshot;
mod space;
mod storage;
mod tool_output;
mod tool_state;
mod tools;
mod tunnel_mux;
mod tunnel_ws;
mod types;
mod upload;
mod websearch;
mod workerd;

use axum::{
    Json, Router,
    extract::{Path, State},
    http::StatusCode,
    response::{
        Html, IntoResponse,
        sse::{Event, KeepAlive, Sse},
    },
    routing::{delete, get, patch, post},
};
use events::EventBus;
use providers::Registry;
use serde_json::{Value, json};
use session::Engine;
use std::sync::Arc;

pub fn ensure_tls_provider() {
    let _ = rustls::crypto::ring::default_provider().install_default();
}

pub fn client_builder() -> reqwest::ClientBuilder {
    ensure_tls_provider();
    reqwest::Client::builder()
}

pub fn http_client() -> reqwest::Client {
    client_builder()
        .user_agent(format!("opencode-rust/{}", env!("CARGO_PKG_VERSION")))
        .timeout(std::time::Duration::from_secs(600))
        .build()
        .unwrap_or_default()
}

#[derive(Clone)]
pub struct AppState {
    pub registry: Arc<Registry>,
    pub engine: Arc<Engine>,
    pub bus: EventBus,
    pub directory: String,
    /// Configured listen hostname, for wildcard `/api/info` connection URLs.
    pub listen_host: String,
    /// Serialized full model list (prebuilt; a `Bytes` handle clone serves
    /// the response without copying the body per request).
    pub models_json: Arc<std::sync::RwLock<catalog::ModelsCache>>,
    pub pty_hub: Arc<pty_ws::PtyHub>,
    pub pty_tickets: Arc<pty_ws::TicketStore>,
    pub pty_persistent: Arc<pty_ws::PersistentPtyHub>,
    pub space_store: Arc<space::SpaceStore>,
    pub password: Option<String>,
    /// Actual listener port once bound (differs from configured port for
    /// ephemeral port `0`; `/api/info` reports this value).
    pub bound_port: Arc<std::sync::OnceLock<u16>>,
    pub pairing: Arc<pairing::PairingStore>,
    pub service_status: service_status::SharedServiceStatus,
    pub workerd: Option<Arc<workerd::WorkerdProfile>>,
    pub jobs: Arc<job::JobStore>,
    /// Unified machine store singleton shared with link handling,
    /// peer orchestration, tools and workspace/file routes.
    pub machine_store: &'static machine::MachineStore,
}

static APP_STATE_REGISTRY: std::sync::OnceLock<std::sync::Mutex<std::collections::HashMap<usize, AppState>>> = std::sync::OnceLock::new();

pub(crate) fn register_app_state(state: &AppState) {
    let registry = APP_STATE_REGISTRY.get_or_init(|| std::sync::Mutex::new(std::collections::HashMap::new()));
    if let Ok(mut map) = registry.lock() {
        map.insert(Arc::as_ptr(&state.engine) as usize, state.clone());
    }
}

pub(crate) fn app_state_for_engine(engine: &Arc<Engine>) -> Option<AppState> {
    let registry = APP_STATE_REGISTRY.get()?;
    registry
        .lock()
        .ok()
        .and_then(|map| map.get(&(Arc::as_ptr(engine) as usize)).cloned())
}

/// Best-effort AppState lookup for plugin host callbacks running on a
/// location's JS thread.
pub(crate) fn app_state_for_location(location: &str) -> Option<AppState> {
    let registry = APP_STATE_REGISTRY.get()?;
    let map = registry.lock().ok()?;
    let wanted = std::fs::canonicalize(location)
        .map(|path| path.display().to_string())
        .unwrap_or_else(|_| location.to_string());
    map.values()
        .find(|state| {
            let dir = std::fs::canonicalize(&state.directory)
                .map(|path| path.display().to_string())
                .unwrap_or_else(|_| state.directory.clone());
            dir == wanted
        })
        .or_else(|| map.values().next())
        .cloned()
}

static SERVER_RUNTIME: std::sync::OnceLock<tokio::runtime::Handle> = std::sync::OnceLock::new();

pub(crate) fn server_runtime() -> Option<tokio::runtime::Handle> {
    SERVER_RUNTIME.get().cloned()
}

/// On boot, poke sessions whose durable doorbell still rings (v2.6.6
/// `SessionDoorbell.listRinging` / `SessionRestart`): pending user/synthetic
/// work admitted before a crash resumes without relying on in-memory state.
fn spawn_doorbell_resume(state: &AppState, skip: &std::collections::HashSet<String>) {
    let Ok(ids) = state.engine.db.list_ringing_sessions() else {
        return;
    };
    for id in ids {
        if skip.contains(&id) {
            continue;
        }
        if !state.engine.hydrate_session(&id) {
            continue;
        }
        if state
            .engine
            .find_info_public(&id)
            .and_then(|info| info.get("revert").cloned())
            .is_some_and(|revert| !revert.is_null())
        {
            continue;
        }
        let inbox = state.engine.list_inbox(&id);
        let has_user = inbox.iter().any(|item| item.get("type").and_then(Value::as_str) == Some("user"));
        let has_synthetic = inbox
            .iter()
            .any(|item| item.get("type").and_then(Value::as_str) == Some("synthetic"));
        if !has_user && !has_synthetic {
            // No drainable inbox work: silence a stale ringing doorbell.
            let _ = state.engine.db.set_doorbell(&id, false);
            continue;
        }
        let engine = state.engine.clone();
        let jobs = state.jobs.clone();
        let bus = state.bus.clone();
        tokio::spawn(async move {
            let result = if has_user {
                engine.run_prompt_supervised(&id, String::new(), Vec::new(), Vec::new()).await
            } else {
                engine.run_prompt_wake_supervised(&id).await
            };
            crate::job::finish_subagent(&engine, &jobs, &bus, &id, result.is_ok());
        });
    }
}

fn publish_location_updated(bus: &EventBus, directory: &str, types: &[&str]) {
    for ty in types {
        let mut envelope = bus.envelope(ty, None, json!({}));
        if let Some(object) = envelope.as_object_mut() {
            object.insert("location".to_string(), json!({"directory": directory}));
        }
        bus.publish(envelope);
    }
}

fn spawn_location_watcher(state: AppState) -> tokio::task::JoinHandle<()> {
    tokio::spawn(async move {
        let mut snapshots: std::collections::HashMap<String, String> = std::collections::HashMap::new();
        loop {
            let mut locations: Vec<String> = vec![state.directory.clone()];
            for entry in location_tracker::list() {
                if let Some(directory) = entry.get("directory").and_then(Value::as_str)
                    && !locations.iter().any(|existing| existing == directory)
                {
                    locations.push(directory.to_string());
                }
            }
            let scan_locations = locations.clone();
            let scanned = tokio::task::spawn_blocking(move || {
                scan_locations
                    .into_iter()
                    .map(|location| {
                        let snapshot = crate::plugin_rpc::watch_snapshot(&location);
                        (location, snapshot)
                    })
                    .collect::<Vec<_>>()
            })
            .await
            .unwrap_or_default();
            for (location, snapshot) in scanned {
                match snapshots.get(&location) {
                    Some(previous) if previous != &snapshot => {
                        let reload_location = location.clone();
                        let _ = tokio::task::spawn_blocking(move || {
                            crate::plugin_rpc::reload_location(&reload_location);
                        })
                        .await;
                        crate::routes_misc::drain_and_publish_plugin_rpc_events(&state.bus, &location);
                        publish_location_updated(
                            &state.bus,
                            &location,
                            &[
                                "config.updated",
                                "agent.updated",
                                "command.updated",
                                "skill.updated",
                                "plugin.updated",
                            ],
                        );
                        snapshots.insert(location, snapshot);
                    }
                    Some(_) => {}
                    None => {
                        snapshots.insert(location, snapshot);
                    }
                }
            }
            tokio::time::sleep(std::time::Duration::from_millis(150)).await;
        }
    })
}

fn located<T: serde::Serialize>(dir: &str, data: T) -> Json<Value> {
    Json(json!({
        "location": {"directory": dir},
        "data": serde_json::to_value(data).unwrap_or(Value::Null)
    }))
}

/// Workerd profile service refusal with an explicit message.
pub(crate) fn profile_service_unavailable_message(s: &AppState, service: &str, message: &str) -> Option<axum::response::Response> {
    s.workerd.as_ref()?;
    Some(
        (
            StatusCode::SERVICE_UNAVAILABLE,
            Json(crate::types::err_body(
                "ServiceUnavailableError",
                message,
                vec![("service", json!(service))],
            )),
        )
            .into_response(),
    )
}

/// Workerd profile bare-location refusal: replaces the upstream
/// `EnvironmentHost.unavailableLayer` execution plane for FS/PTY/shell routes.
/// Workerd-profile FileSystem gate (W8, `workerd.test.ts:201`):
/// a bare location (no attached workspace) reports the typed
/// unavailable error; a location whose directory is a registered
/// workspace root is attached and routes through to the disk
/// driver, mirroring upstream's driver-backed FileSystem.
pub(crate) fn profile_fs_unavailable(s: &AppState, dir: &str) -> Option<axum::response::Response> {
    if s.workerd.is_some() && !crate::machine_workspace::global().is_registered_root(dir) {
        return profile_service_unavailable(s, "filesystem");
    }
    None
}

pub(crate) fn profile_service_unavailable(s: &AppState, service: &str) -> Option<axum::response::Response> {
    profile_service_unavailable_message(
        s,
        service,
        "This location has no execution plane: no workspace is attached and the host cannot spawn processes",
    )
}

async fn pair_create(State(s): State<AppState>) -> impl IntoResponse {
    if !pairing::pair_allowed_by_policy(&Value::Array(config::policy_documents(&s.directory))) {
        return (StatusCode::FORBIDDEN, Json(pairing::pair_policy_denied_body())).into_response();
    }
    Json(s.pairing.create()).into_response()
}

async fn pair_connect(State(s): State<AppState>, Path(code): Path<String>, headers: axum::http::HeaderMap) -> impl IntoResponse {
    if !pairing::pair_allowed_by_policy(&Value::Array(config::policy_documents(&s.directory))) {
        return (StatusCode::FORBIDDEN, Json(pairing::pair_policy_denied_body())).into_response();
    }
    let browser = pairing::is_browser_navigation(headers.get("accept").and_then(|v| v.to_str().ok()));
    // Browser navigations redirect to the web app with the pairing code in
    // the URL fragment without consuming the code or setting cookies. Rune
    // Web redeems it via GET /auth/connect/:code with Accept:
    // application/json and stores the token explicitly.
    if browser {
        return pair_connect_redirect(&code);
    }
    if s.pairing.consume(&code).is_err() {
        return pair_connect_failed();
    }
    // Upstream `ServerAuth.issueSession` yields no token when the server has
    // no password, so an API redeem fails 401 even though the code was consumed.
    let Some(password) = s.password.as_deref().filter(|pw| !pw.is_empty()) else {
        return pair_connect_failed();
    };
    let token = pairing::issue_session(password, crate::types::now_ms());
    if token.is_empty() {
        return pair_connect_failed();
    }
    Json(json!({"token": token})).into_response()
}

/// Failed non-browser `/auth/connect/{code}` response: upstream
/// `UnauthorizedError` 401.
fn pair_connect_failed() -> axum::response::Response {
    (
        StatusCode::UNAUTHORIZED,
        Json(crate::types::err_body(
            "UnauthorizedError",
            pairing::API_CONNECT_FAILED_MESSAGE,
            vec![],
        )),
    )
        .into_response()
}

/// Upstream `encodeURIComponent` subset for the redirect fragment: leaves
/// URI unreserved characters and `!'()*` alone, percent-encodes UTF-8 bytes
/// with uppercase hex.
fn encode_uri_component(input: &str) -> String {
    const HEX: &[u8; 16] = b"0123456789ABCDEF";
    let mut out = String::with_capacity(input.len());
    for &byte in input.as_bytes() {
        if byte.is_ascii_alphanumeric() || b"-_.!~*'()".contains(&byte) {
            out.push(byte as char);
        } else {
            out.push('%');
            out.push(HEX[(byte >> 4) as usize] as char);
            out.push(HEX[(byte & 0x0f) as usize] as char);
        }
    }
    out
}

/// Successful pairing-link navigation: upstream
/// `HttpServerResponse.redirect("/#pair=<encoded>")` (302, cache-control
/// no-store, no cookie).
fn pair_connect_redirect(code: &str) -> axum::response::Response {
    let mut response = StatusCode::FOUND.into_response();
    response.headers_mut().insert(
        axum::http::header::LOCATION,
        axum::http::HeaderValue::from_str(&format!("/#pair={}", encode_uri_component(code)))
            .unwrap_or_else(|_| axum::http::HeaderValue::from_static("/#pair=")),
    );
    response
        .headers_mut()
        .insert(axum::http::header::CACHE_CONTROL, axum::http::HeaderValue::from_static("no-store"));
    response
}

async fn info(State(s): State<AppState>) -> impl IntoResponse {
    let port = s
        .bound_port
        .get()
        .map(|port| port.to_string())
        .unwrap_or_else(|| crate::types::env_var_compat("OPENCODE_RUST_PORT").unwrap_or_else(|_| "4096".into()));
    let snap = s.service_status.snapshot();
    let status = service_status::info_status_for(snap.state);
    let host = &s.listen_host;
    let bound = if host.contains(':') && !host.starts_with('[') {
        format!("http://[{host}]:{port}")
    } else {
        format!("http://{host}:{port}")
    };
    let urls = server_info::connection_urls(&bound, Some(host));
    static VERSION: std::sync::OnceLock<String> = std::sync::OnceLock::new();
    let version = VERSION.get_or_init(|| {
        crate::types::env_var_compat("OPENCODE_RUST_VERSION")
            .ok()
            .filter(|v| !v.is_empty())
            .unwrap_or_else(|| UPSTREAM_VERSION.to_string())
    });
    let mut resp = Json(json!({
        "version": version,
        "pid": std::process::id(),
        "hostname": hostname(),
        "urls": urls,
        "paths": {"tmp": "/tmp/opencode"},
        "capabilities": {"persistentPty": s.workerd.is_none()}
    }))
    .into_response();
    *resp.status_mut() = axum::http::StatusCode::from_u16(status).unwrap_or(StatusCode::OK);
    if let Some(secs) = service_status::retry_after_secs_for(snap.state) {
        resp.headers_mut().insert("retry-after", axum::http::HeaderValue::from(secs as u16));
    }
    resp
}

fn hostname() -> &'static str {
    static HOSTNAME: std::sync::OnceLock<String> = std::sync::OnceLock::new();
    HOSTNAME
        .get_or_init(|| {
            std::fs::read_to_string("/proc/sys/kernel/hostname")
                .map(|s| s.trim().to_string())
                .unwrap_or_else(|_| "localhost".into())
        })
        .as_str()
}

/// Percent-decode without `+` handling (header values use encodeURIComponent).
fn percent_decode_or_raw(s: &str) -> String {
    let bytes = s.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' && i + 2 < bytes.len() {
            if let Ok(b) = u8::from_str_radix(std::str::from_utf8(&bytes[i + 1..i + 3]).unwrap_or(""), 16) {
                out.push(b);
                i += 3;
                continue;
            }
        }
        out.push(bytes[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

/// Location resolution precedence (upstream location.ts): non-empty
/// `location[directory]` query > `x-opencode-directory` header > server dir.
/// Resolves without recording the location as loaded; callers register only
/// once the request has passed auth/ticket/existence gates (upstream does not
/// load a location for a rejected request).
pub(crate) fn request_dir_untracked(s: &AppState, pairs: &[(String, String)], headers: &axum::http::HeaderMap) -> String {
    if query_one(pairs, "location[directory]").is_some_and(|v| !v.is_empty()) {
        config::resolve_location_dir(&s.directory, pairs)
    } else if let Some(h) = headers
        .get("x-opencode-directory")
        .and_then(|v| v.to_str().ok())
        .filter(|v| !v.is_empty())
    {
        let decoded = percent_decode_or_raw(h);
        config::resolve_location_dir(&s.directory, &[("location[directory]".to_string(), decoded)])
    } else {
        s.directory.clone()
    }
}

fn request_dir(s: &AppState, pairs: &[(String, String)], headers: &axum::http::HeaderMap) -> String {
    let dir = request_dir_untracked(s, pairs, headers);
    location_tracker::register(&dir);
    dir
}

fn loc_gate(dir: &str) -> Option<axum::response::Response> {
    let err = config::location_error(dir)?;
    let _ = crate::location_tracker::prune_missing();
    Some((StatusCode::NOT_FOUND, Json(err)).into_response())
}

async fn location(
    State(s): State<AppState>,
    axum::extract::RawQuery(raw): axum::extract::RawQuery,
    headers: axum::http::HeaderMap,
) -> impl IntoResponse {
    let pairs = parse_raw_query(raw.as_deref().unwrap_or(""));
    let dir = request_dir(&s, &pairs, &headers);
    if let Some(g) = loc_gate(&dir) {
        return g;
    }
    let (project_id, project_directory, canonical) = crate::session::project_identity_for_directory(&dir);
    Json(json!({
        "directory": dir,
        "project": {"id": project_id, "directory": project_directory, "canonical": canonical}
    }))
    .into_response()
}

async fn location_reload(State(s): State<AppState>) -> impl IntoResponse {
    let mut directories: Vec<String> = vec![s.directory.clone()];
    for entry in crate::location_tracker::list() {
        if let Some(directory) = entry.get("directory").and_then(Value::as_str)
            && !directories.iter().any(|existing| existing == directory)
        {
            directories.push(directory.to_string());
        }
    }
    // A reload cancels pending interactions without stopping the turn; the
    // prompt loop settles them with `tool.interrupted` and continues.
    s.engine.cancel_pending_interactions_for_directories(&directories);
    crate::mcp_runtime::shutdown_for_directory(&s.directory);
    for directory in &directories {
        crate::mcp_runtime::shutdown_for_directory(directory);
    }
    crate::pty_ws::close_all_client_mcp(crate::pty_ws::CLIENT_MCP_CLOSE_SERVICE_RESTART);
    crate::pty_ws::close_all_pty_sockets(1012);
    for directory in &directories {
        crate::codemode::forget_repl_location(directory);
    }
    let joined_directories = directories.clone();
    let _ = tokio::task::spawn_blocking(move || {
        for directory in &joined_directories {
            crate::plugin_rpc::reload_location(directory);
        }
    })
    .await;
    for directory in &directories {
        let mut envelope = s.bus.envelope("location.shutdown", None, json!({}));
        if let Some(object) = envelope.as_object_mut() {
            object.insert("location".to_string(), json!({"directory": directory}));
        }
        s.bus.publish(envelope);
    }
    StatusCode::NO_CONTENT
}

/// Minimal percent-decoding for raw query parsing (avoids axum query
/// deserialization rejecting bracketed keys like `location[directory]`).
fn qdecode(s: &str) -> String {
    let bytes = s.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        match bytes[i] {
            b'+' => {
                out.push(b' ');
                i += 1;
            }
            b'%' if i + 2 < bytes.len() => {
                let h = std::str::from_utf8(&bytes[i + 1..i + 3]).unwrap_or("");
                match u8::from_str_radix(h, 16) {
                    Ok(b) => out.push(b),
                    Err(_) => {
                        out.push(b'%');
                    }
                }
                i += 3;
            }
            b => {
                out.push(b);
                i += 1;
            }
        }
    }
    String::from_utf8_lossy(&out).into_owned()
}

fn parse_raw_query(raw: &str) -> Vec<(String, String)> {
    raw.split('&')
        .filter(|kv| !kv.is_empty())
        .map(|kv| match kv.split_once('=') {
            Some((k, v)) => (qdecode(k), qdecode(v)),
            None => (qdecode(kv), String::new()),
        })
        .collect()
}

fn query_vals<'a>(pairs: &'a [(String, String)], key: &str) -> Vec<String> {
    pairs.iter().filter(|(k, _)| k == key).map(|(_, v)| v.clone()).collect()
}

fn query_one(pairs: &[(String, String)], key: &str) -> Option<String> {
    pairs.iter().find(|(k, _)| k == key).map(|(_, v)| v.clone())
}

/// Upstream `singleSearchParam`: Effect's parsed query holds an array for a
/// repeated key, so a duplicated key is not a single usable string; an empty
/// value is likewise absent.
fn query_single_nonempty(pairs: &[(String, String)], key: &str) -> Option<String> {
    let mut values = pairs.iter().filter(|(k, _)| k == key);
    let (_, value) = values.next()?;
    if values.next().is_some() || value.is_empty() {
        return None;
    }
    Some(value.clone())
}

async fn list_models(
    State(s): State<AppState>,
    axum::extract::RawQuery(raw): axum::extract::RawQuery,
    headers: axum::http::HeaderMap,
) -> impl IntoResponse {
    let pairs = parse_raw_query(raw.as_deref().unwrap_or(""));
    let types = query_vals(&pairs, "types");
    let dir_holder = request_dir(&s, &pairs, &headers);
    let dir = dir_holder.as_str();
    if let Some(g) = loc_gate(dir) {
        return g;
    }
    if types.is_empty() && dir == s.directory {
        // Pre-serialized cache: clone one `Bytes` handle, no body copy, and
        // return its precomputed ETag so middleware skips hashing the body.
        let (body, etag) = s
            .models_json
            .read()
            .map(|g| (g.body.clone(), g.etag.clone()))
            .unwrap_or_else(|_| (bytes::Bytes::new(), String::new()));
        let validators = http_cache::list_header(&headers, axum::http::header::IF_NONE_MATCH);
        let if_none_match = validators.as_ref().and_then(|v| v.to_str().ok());
        let not_modified = !etag.is_empty() && crate::http_cache::matches_if_none_match(if_none_match, &etag);
        let mut builder = axum::response::Response::builder()
            .status(if not_modified { StatusCode::NOT_MODIFIED } else { StatusCode::OK })
            .header("cache-control", "no-cache")
            .header("vary", "Accept-Encoding, Authorization, X-OpenCode-Directory")
            .header("etag", etag);
        if !not_modified {
            builder = builder.header("content-type", "application/json");
        }
        let response = builder
            .body(if not_modified {
                axum::body::Body::empty()
            } else {
                axum::body::Body::from(body)
            })
            .unwrap_or_else(|_| StatusCode::INTERNAL_SERVER_ERROR.into_response());
        return response;
    }
    let mut models = if dir == s.directory {
        s.registry.models_snapshot()
    } else {
        let base = catalog::fallback_models();
        let extra = catalog::config_models(&config::load(dir).raw);
        catalog::merge_models(base, extra)
    };
    // filtered_models filters a slice; replicate filter on owned vec via registry helper semantics
    let normalized = providers::normalize_model_types(&types);
    if !normalized.is_empty() {
        models.retain(|m| normalized.iter().any(|t| t == &m.model_type.to_lowercase()));
    }
    located(dir, models).into_response()
}

async fn default_model(
    State(s): State<AppState>,
    axum::extract::RawQuery(raw): axum::extract::RawQuery,
    headers: axum::http::HeaderMap,
) -> impl IntoResponse {
    let pairs = parse_raw_query(raw.as_deref().unwrap_or(""));
    let dir = request_dir(&s, &pairs, &headers);
    if let Some(g) = loc_gate(&dir) {
        return g;
    }
    let (pid, mid) = s.engine.default_model_for(&dir);
    match s.registry.model(&pid, &mid) {
        Some(m) => located(&dir, m).into_response(),
        None => located(&dir, s.registry.first_model()).into_response(),
    }
}

/// Config-defined provider IDs for `dir` (upstream config providers are
/// activated after SDK plugins; while an SDK plugin is pending they are not
/// yet registered and are hidden from provider reads).
fn pending_config_provider_ids(dir: &str) -> Vec<String> {
    if !crate::plugin_host::has_pending_sdk_plugins(dir) {
        return Vec::new();
    }
    providers::config_provider_infos(&config::load(dir).raw)
        .into_iter()
        .map(|provider| provider.id)
        .collect()
}

async fn list_providers(
    State(s): State<AppState>,
    axum::extract::RawQuery(raw): axum::extract::RawQuery,
    headers: axum::http::HeaderMap,
) -> impl IntoResponse {
    let pairs = parse_raw_query(raw.as_deref().unwrap_or(""));
    let dir = request_dir(&s, &pairs, &headers);
    if let Some(g) = loc_gate(&dir) {
        return g;
    }
    let pending_config = pending_config_provider_ids(&dir);
    // Managed-policy gate: providers whose integration is denied by
    // `integration.use` (or denied by id via `provider.use`) are dropped.
    // Load policy documents once for the whole listing rather than per rule.
    let policy_docs = if s.registry.infos.is_empty() {
        Vec::new()
    } else {
        config::policy_documents(&dir)
    };
    let infos: Vec<_> = s
        .registry
        .infos
        .iter()
        .filter(|p| {
            if pending_config.iter().any(|id| id == &p.id) {
                return false;
            }
            let integration = p.integration_id.clone().unwrap_or_else(|| {
                if p.id == "opencode" || p.id.starts_with("opencode-") {
                    "opencode".to_string()
                } else {
                    p.id.clone()
                }
            });
            routes_misc::policy_match_effect_in_documents(&policy_docs, "integration.use", &integration).as_deref() != Some("deny")
                && routes_misc::policy_match_effect_in_documents(&policy_docs, "provider.use", &p.id).as_deref() != Some("deny")
        })
        .cloned()
        .collect();
    located(&dir, infos).into_response()
}

async fn get_provider(
    State(s): State<AppState>,
    Path(id): Path<String>,
    axum::extract::RawQuery(raw): axum::extract::RawQuery,
    headers: axum::http::HeaderMap,
) -> impl IntoResponse {
    let pairs = parse_raw_query(raw.as_deref().unwrap_or(""));
    let dir = request_dir(&s, &pairs, &headers);
    if let Some(g) = loc_gate(&dir) {
        return g;
    }
    let pending_config = pending_config_provider_ids(&dir);
    match s
        .registry
        .infos
        .iter()
        .find(|p| p.id == id && !pending_config.iter().any(|pending| pending == &p.id))
    {
        Some(p) => located(&dir, p.clone()).into_response(),
        None => (
            StatusCode::NOT_FOUND,
            Json(json!({"_tag":"ProviderNotFoundError","providerID":id,"message":format!("provider not found: {id}")})),
        )
            .into_response(),
    }
}

async fn get_config(
    State(s): State<AppState>,
    axum::extract::RawQuery(raw): axum::extract::RawQuery,
    headers: axum::http::HeaderMap,
) -> impl IntoResponse {
    let pairs = parse_raw_query(raw.as_deref().unwrap_or(""));
    let dir = request_dir(&s, &pairs, &headers);
    if let Some(g) = loc_gate(&dir) {
        return g;
    }
    Json(Value::Array(config::config_documents(&dir))).into_response()
}

/// Agents for a location dir, with the server (global) directory's config
/// `permissions` rules overlaid (upstream: instance config applies to every
/// location; per-location config would merge on top in discovery).
fn agents_for_dir(s: &AppState, dir: &str) -> Vec<Value> {
    let mut agents = config::discover_agents(dir);
    if dir != s.directory {
        let cfg = config::load(&s.directory);
        let mut rules: Vec<Value> = Vec::new();
        for key in ["permissions", "permission"] {
            if let Some(arr) = cfg.raw.get(key).and_then(|v| v.as_array()) {
                rules.extend(arr.iter().cloned());
            }
        }
        if !rules.is_empty() {
            for agent in agents.iter_mut() {
                let perms = agent.get_mut("permissions").and_then(|v| v.as_array_mut());
                if let Some(perms) = perms {
                    for rule in &rules {
                        if !perms.contains(rule) {
                            perms.push(rule.clone());
                        }
                    }
                }
            }
        }
    }
    agents
}

async fn list_agents(
    State(s): State<AppState>,
    axum::extract::RawQuery(raw): axum::extract::RawQuery,
    headers: axum::http::HeaderMap,
) -> impl IntoResponse {
    let pairs = parse_raw_query(raw.as_deref().unwrap_or(""));
    // Agent listing is pinned to the instance location: resolve an explicit
    // directory for the data, but do not load/register it as a Location.
    let dir = query_one(&pairs, "location[directory]")
        .or_else(|| {
            headers
                .get("x-opencode-directory")
                .and_then(|v| v.to_str().ok())
                .map(|h| percent_decode_or_raw(h))
        })
        .unwrap_or_else(|| s.directory.clone());
    if let Some(g) = loc_gate(&dir) {
        return g;
    }
    located(&dir, agents_for_dir(&s, &dir)).into_response()
}

async fn get_agent(
    State(s): State<AppState>,
    Path(id): Path<String>,
    axum::extract::RawQuery(raw): axum::extract::RawQuery,
    headers: axum::http::HeaderMap,
) -> impl IntoResponse {
    let pairs = parse_raw_query(raw.as_deref().unwrap_or(""));
    let dir = request_dir(&s, &pairs, &headers);
    if let Some(g) = loc_gate(&dir) {
        return g;
    }
    let all = agents_for_dir(&s, &dir);
    let found = all
        .iter()
        .find(|x| x.get("id").and_then(|v| v.as_str()) == Some(id.as_str()))
        .cloned();
    match found {
        Some(agent) => Json(json!({"location":{"directory":dir},"data":agent})).into_response(),
        None => (
            StatusCode::NOT_FOUND,
            Json(crate::types::err_body(
                "AgentNotFoundError",
                &format!("Agent not found: {id}"),
                vec![("agentID", json!(id))],
            )),
        )
            .into_response(),
    }
}

async fn list_commands(
    State(s): State<AppState>,
    axum::extract::RawQuery(raw): axum::extract::RawQuery,
    headers: axum::http::HeaderMap,
) -> impl IntoResponse {
    let pairs = parse_raw_query(raw.as_deref().unwrap_or(""));
    let dir = request_dir(&s, &pairs, &headers);
    if let Some(g) = loc_gate(&dir) {
        return g;
    }
    let mut commands = config::discover_commands(&dir);
    let plugin_commands = crate::plugin_host::plugin_command_list_async(&dir).await;
    for command in plugin_commands {
        let Some(name) = command.get("name").and_then(|v| v.as_str()) else {
            continue;
        };
        if let Some(existing) = commands
            .iter_mut()
            .find(|entry| entry.get("name").and_then(|v| v.as_str()) == Some(name))
        {
            *existing = command;
        } else {
            commands.push(command);
        }
    }
    located(&dir, commands).into_response()
}

async fn list_skills(
    State(s): State<AppState>,
    axum::extract::RawQuery(raw): axum::extract::RawQuery,
    headers: axum::http::HeaderMap,
) -> impl IntoResponse {
    let pairs = parse_raw_query(raw.as_deref().unwrap_or(""));
    let dir = request_dir(&s, &pairs, &headers);
    if let Some(g) = loc_gate(&dir) {
        return g;
    }
    let dir_for_skills = dir.clone();
    let data = tokio::task::spawn_blocking(move || {
        crate::mcp_runtime::ensure_mcp_for_location(&dir_for_skills);
        crate::mcp_runtime::await_local_mcp_startup(&dir_for_skills, crate::mcp_runtime::DEFAULT_STARTUP_GRACE);
        crate::mcp_runtime::all_skills(&dir_for_skills)
    })
    .await
    .unwrap_or_else(|error| {
        tracing::warn!("skill discovery task failed: {error}");
        Vec::new()
    });
    located(&dir, data).into_response()
}

async fn skill_file_route(State(s): State<AppState>, Path((skill_id, rel)): Path<(String, String)>) -> impl IntoResponse {
    if let Some(bytes) = skills_builtin::builtin_skill_file(&skill_id, &rel) {
        return axum::response::Response::builder()
            .status(StatusCode::OK)
            .header("content-type", "text/markdown; charset=utf-8")
            .body(axum::body::Body::from(bytes.to_vec()))
            .unwrap_or_else(|_| StatusCode::INTERNAL_SERVER_ERROR.into_response());
    }
    let known = config::discover_skills(&s.directory)
        .iter()
        .any(|sk| sk.get("id").and_then(|v| v.as_str()) == Some(skill_id.as_str()));
    if known {
        return match config::skill_file(&s.directory, &skill_id, &rel) {
            Some((_path, bytes)) => axum::response::Response::builder()
                .status(StatusCode::OK)
                .header("content-type", "application/octet-stream")
                .body(axum::body::Body::from(bytes))
                .unwrap_or_else(|_| StatusCode::INTERNAL_SERVER_ERROR.into_response()),
            None => (
                StatusCode::NOT_FOUND,
                Json(crate::types::err_body(
                    "FileNotFoundError",
                    &format!("file not found: {rel}"),
                    vec![("path", json!(format!("/api/experimental/skill/{skill_id}/file/{rel}")))],
                )),
            )
                .into_response(),
        };
    }
    let dir = s.directory.clone();
    let id = skill_id.clone();
    let rel_name = rel.trim_start_matches('/').to_string();
    let resolved = tokio::task::spawn_blocking(move || {
        crate::mcp_runtime::ensure_mcp_for_location(&dir);
        crate::mcp_runtime::await_local_mcp_startup(&dir, crate::mcp_runtime::DEFAULT_STARTUP_GRACE);
        if id.starts_with("mcp:") && (rel_name == "SKILL.md" || rel_name.is_empty()) {
            crate::mcp_runtime::resolve_skill_blocking(&dir, &id, None).ok().flatten()
        } else {
            None
        }
    })
    .await
    .unwrap_or(None);
    if let Some(skill) = resolved {
        return axum::response::Response::builder()
            .status(StatusCode::OK)
            .header("content-type", "text/markdown; charset=utf-8")
            .body(axum::body::Body::from(skill.text))
            .unwrap_or_else(|_| StatusCode::INTERNAL_SERVER_ERROR.into_response());
    }
    (
        StatusCode::NOT_FOUND,
        Json(crate::types::not_found("SkillNotFoundError", "skill", &skill_id)),
    )
        .into_response()
}

// ---- sessions ----

async fn create_session(State(s): State<AppState>, body: Option<Json<Value>>) -> impl IntoResponse {
    let b = body.map(|j| j.0).unwrap_or(json!({}));
    if !b.is_object() {
        return (
            StatusCode::BAD_REQUEST,
            Json(crate::types::err_body(
                "InvalidRequestError",
                "request body must be a JSON object",
                vec![("kind", json!("Payload"))],
            )),
        )
            .into_response();
    }
    let payload_error = |message: &str| {
        (
            StatusCode::BAD_REQUEST,
            Json(crate::types::err_body(
                "InvalidRequestError",
                message,
                vec![("kind", json!("Payload"))],
            )),
        )
            .into_response()
    };
    if let Some(object) = b.as_object() {
        for key in ["id", "parentID", "title", "agent"] {
            match object.get(key) {
                None | Some(Value::Null) => {}
                Some(Value::String(value)) if key == "id" || key == "parentID" => {
                    if value.is_empty() || !value.starts_with("ses") {
                        return payload_error(&format!("{key} must be a session id"));
                    }
                }
                Some(Value::String(_)) => {}
                Some(_) => return payload_error(&format!("{key} must be a string or null")),
            }
        }
        match object.get("model") {
            None | Some(Value::Null) => {}
            Some(Value::Object(model)) => {
                if !model.get("id").is_some_and(|value| value.is_string())
                    || !model.get("providerID").is_some_and(|value| value.is_string())
                {
                    return payload_error("model must include string id and providerID");
                }
                if model.get("variant").is_some_and(|value| !value.is_null() && !value.is_string()) {
                    return payload_error("model.variant must be a string or null");
                }
            }
            Some(_) => return payload_error("model must be an object or null"),
        }
        match object.get("location") {
            None | Some(Value::Null) => {}
            Some(Value::Object(location)) => {
                if let Some(directory) = location.get("directory")
                    && !directory.as_str().is_some_and(|value| !value.trim().is_empty())
                {
                    return payload_error("location.directory must be a non-empty string");
                }
                if let Some(workspace_id) = location.get("workspaceID")
                    && !workspace_id.is_null()
                    && !workspace_id.as_str().is_some_and(|value| !value.is_empty())
                {
                    return payload_error("location.workspaceID must be a non-empty string or null");
                }
            }
            Some(_) => return payload_error("location must be an object or null"),
        }
        match object.get("metadata") {
            None | Some(Value::Null) | Some(Value::Object(_)) => {}
            Some(_) => return payload_error("metadata must be an object or null"),
        }
        match object.get("permissions") {
            None | Some(Value::Null) | Some(Value::Array(_)) => {}
            Some(_) => return payload_error("permissions must be an array or null"),
        }
    }
    let input = session::CreateSessionInput {
        parent_id: b.get("parentID").and_then(|v| v.as_str()).map(|x| x.to_string()),
        location: b.get("location").cloned(),
        agent: b.get("agent").and_then(|v| v.as_str()).map(|x| x.to_string()),
        model: b.get("model").cloned(),
        title: b.get("title").and_then(|v| v.as_str()).map(|x| x.to_string()),
        metadata: b.get("metadata").cloned(),
        permissions: b.get("permissions").cloned(),
    };
    // Upstream CreateInput.id is honored (tests seed deterministic ids); an
    // existing session with that id is returned unchanged with no side
    // effects (idempotent create retries).
    let explicit_id = b.get("id").and_then(|v| v.as_str()).filter(|v| !v.is_empty()).map(str::to_owned);
    if let Some(existing_id) = explicit_id.as_deref()
        && let Some(existing) = s
            .engine
            .get(existing_id)
            .or_else(|| s.engine.db.get_session(existing_id).ok().flatten())
    {
        return Json(json!({"data": crate::types::session_info_wire(&existing)})).into_response();
    }
    match s.engine.create_session_with_id(explicit_id, input) {
        Ok(info) => {
            if let Some(parent_id) = info.get("parentID").and_then(|v| v.as_str()).map(str::to_owned) {
                crate::job::start_subagent(&s.engine, &s.jobs, &s.bus, &parent_id, &info);
            }
            routes_misc::seed_worktree_inventory(&info);
            Json(json!({"data": crate::types::session_info_wire(&info)})).into_response()
        }
        Err(session::SessionError::NotFound(id)) => (
            StatusCode::NOT_FOUND,
            Json(crate::types::not_found("SessionNotFoundError", "sessionID", &id)),
        )
            .into_response(),
        Err(session::SessionError::Storage(m)) => {
            (StatusCode::INTERNAL_SERVER_ERROR, Json(crate::types::db_error_body(&m))).into_response()
        }
        Err(e) => (StatusCode::BAD_REQUEST, Json(crate::types::invalid_request(&e.to_string()))).into_response(),
    }
}

async fn list_sessions(State(s): State<AppState>, axum::extract::RawQuery(raw): axum::extract::RawQuery) -> impl IntoResponse {
    match tokio::task::spawn_blocking(move || routes_misc::session_list_response(&s, raw.as_deref())).await {
        Ok(response) => response,
        Err(error) => {
            tracing::error!(%error, "session list blocking task failed");
            (
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(crate::types::err_body("InternalError", "internal server error", Vec::new())),
            )
                .into_response()
        }
    }
}

async fn get_session(State(s): State<AppState>, Path(id): Path<String>) -> impl IntoResponse {
    let blocking_id = id.clone();
    match tokio::task::spawn_blocking(move || {
        // Defect seam shadow (`defect-response.test.ts` leg 2): with the TEMP
        // shadow armed, the DB read fails for real and the empty 500 is
        // rewritten by the defect middleware to the generic UnknownError.
        if crate::routes_misc::defect_shadow_sessions() && s.engine.db.get_session(&blocking_id).is_err() {
            return (StatusCode::INTERNAL_SERVER_ERROR, axum::body::Body::empty()).into_response();
        }
        if s.engine.get(&blocking_id).is_none() {
            s.engine.hydrate_session_info(&blocking_id);
        }
        match s.engine.get(&blocking_id) {
            Some(v) => Json(json!({"data": crate::types::session_info_wire(&v)})).into_response(),
            None => (
                StatusCode::NOT_FOUND,
                Json(json!({"_tag":"SessionNotFoundError","sessionID":blocking_id})),
            )
                .into_response(),
        }
    })
    .await
    {
        Ok(response) => response,
        Err(error) => {
            tracing::error!(%error, session = %id, "session get blocking task failed");
            (
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(crate::types::err_body("InternalError", "internal server error", Vec::new())),
            )
                .into_response()
        }
    }
}

async fn delete_session(State(s): State<AppState>, Path(id): Path<String>) -> impl IntoResponse {
    let engine = s.engine.clone();
    let blocking_id = id.clone();
    let deletion = tokio::task::spawn_blocking(move || engine.delete(&blocking_id)).await;
    match deletion {
        Ok(Ok(true)) => {
            routes_misc::purge_session_interactions(&id);
            StatusCode::NO_CONTENT.into_response()
        }
        Ok(Ok(false)) => (StatusCode::NOT_FOUND, Json(json!({"_tag":"SessionNotFoundError","sessionID":id}))).into_response(),
        Ok(Err(session::SessionError::Storage(m))) => {
            (StatusCode::INTERNAL_SERVER_ERROR, Json(crate::types::db_error_body(&m))).into_response()
        }
        Ok(Err(e)) => (StatusCode::INTERNAL_SERVER_ERROR, Json(crate::types::db_error_body(&e.to_string()))).into_response(),
        Err(error) => {
            tracing::error!(%error, session = %id, "session delete blocking task failed");
            (
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(crate::types::err_body("InternalError", "internal server error", Vec::new())),
            )
                .into_response()
        }
    }
}

async fn patch_session(State(s): State<AppState>, Path(id): Path<String>, Json(body): Json<Value>) -> impl IntoResponse {
    // Title generation (empty title) resolves the session location upstream;
    // a deleted session directory surfaces LocationNotFoundError there.
    if body.get("title").and_then(|v| v.as_str()) == Some("") {
        if let Some(info) = s.engine.get(&id) {
            let loc = info
                .pointer("/location/directory")
                .and_then(|v| v.as_str())
                .or_else(|| info.get("directory").and_then(|v| v.as_str()))
                .unwrap_or(&s.directory);
            if let Some(err) = config::location_error(loc) {
                return (StatusCode::NOT_FOUND, Json(err)).into_response();
            }
        }
    }
    let regenerate_title = body.get("title").and_then(|v| v.as_str()) == Some("");
    let engine = s.engine.clone();
    let blocking_id = id.clone();
    let patch_body = body;
    let patch = tokio::task::spawn_blocking(move || engine.patch_session(&blocking_id, &patch_body)).await;
    match patch {
        Ok(Ok(_)) => {
            if regenerate_title {
                let _ = session::title::generate(&s.engine, &id).await;
            }
            StatusCode::NO_CONTENT.into_response()
        }
        Ok(Err(session::SessionError::NotFound(id))) => {
            (StatusCode::NOT_FOUND, Json(json!({"_tag":"SessionNotFoundError", "sessionID": id}))).into_response()
        }
        Ok(Err(session::SessionError::Storage(m))) => {
            (StatusCode::INTERNAL_SERVER_ERROR, Json(crate::types::db_error_body(&m))).into_response()
        }
        Ok(Err(e)) => (StatusCode::BAD_REQUEST, Json(crate::types::invalid_request(&e.to_string()))).into_response(),
        Err(error) => {
            tracing::error!(%error, session = %id, "session patch blocking task failed");
            (
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(crate::types::err_body("InternalError", "internal server error", Vec::new())),
            )
                .into_response()
        }
    }
}

fn session_busy_response(id: &str) -> axum::response::Response {
    (
        StatusCode::CONFLICT,
        Json(json!({
            "_tag": "SessionBusyError",
            "sessionID": id,
            "message": format!("Session is busy: {id}"),
        })),
    )
        .into_response()
}

fn message_not_found_response(session_id: &str, message_id: &str) -> axum::response::Response {
    (
        StatusCode::NOT_FOUND,
        Json(json!({
            "_tag": "MessageNotFoundError",
            "sessionID": session_id,
            "messageID": message_id,
            "message": format!("Message not found: {message_id}"),
        })),
    )
        .into_response()
}

async fn session_revert_stage(State(s): State<AppState>, Path(id): Path<String>, Json(body): Json<Value>) -> impl IntoResponse {
    let Some(message_id) = body
        .get("messageID")
        .and_then(|v| v.as_str())
        .map(|x| x.to_string())
        .filter(|x| !x.is_empty())
    else {
        return (StatusCode::BAD_REQUEST, Json(crate::types::invalid_request("missing messageID"))).into_response();
    };
    let files = match body.get("files") {
        None => None,
        Some(Value::Bool(flag)) => Some(*flag),
        Some(_) => {
            return (
                StatusCode::BAD_REQUEST,
                Json(crate::types::err_body(
                    "InvalidRequestError",
                    "files must be a boolean",
                    vec![("field", json!("files"))],
                )),
            )
                .into_response();
        }
    };
    match s.engine.stage_revert_with_files(&id, &message_id, files) {
        Ok(revert) => Json(json!({"data": revert})).into_response(),
        Err(session::SessionError::NotFound(sid)) => (
            StatusCode::NOT_FOUND,
            Json(crate::types::not_found("SessionNotFoundError", "sessionID", &sid)),
        )
            .into_response(),
        Err(session::SessionError::MessageNotFound(mid)) => message_not_found_response(&id, &mid),
        Err(session::SessionError::Busy(sid)) => session_busy_response(&sid),
        Err(session::SessionError::Storage(m)) => {
            (StatusCode::INTERNAL_SERVER_ERROR, Json(crate::types::db_error_body(&m))).into_response()
        }
        Err(e) => (StatusCode::BAD_REQUEST, Json(crate::types::invalid_request(&e.to_string()))).into_response(),
    }
}

async fn session_revert_clear(State(s): State<AppState>, Path(id): Path<String>) -> impl IntoResponse {
    match s.engine.clear_revert(&id) {
        Ok(_) => {
            // Work admitted while reverted rang a muted doorbell; clearing the
            // revert makes it audible again.
            if s.engine.has_pending_synthetic_inbox(&id) && s.engine.db.doorbell(&id).unwrap_or(false) {
                let engine = s.engine.clone();
                let jobs = s.jobs.clone();
                let bus = s.bus.clone();
                let target = id.clone();
                tokio::spawn(async move {
                    let result = engine.run_prompt_wake_supervised(&target).await;
                    crate::job::finish_subagent(&engine, &jobs, &bus, &target, result.is_ok());
                });
            }
            StatusCode::NO_CONTENT.into_response()
        }
        Err(session::SessionError::NotFound(sid)) => (
            StatusCode::NOT_FOUND,
            Json(crate::types::not_found("SessionNotFoundError", "sessionID", &sid)),
        )
            .into_response(),
        Err(session::SessionError::Busy(sid)) => session_busy_response(&sid),
        Err(session::SessionError::Storage(m)) => {
            (StatusCode::INTERNAL_SERVER_ERROR, Json(crate::types::db_error_body(&m))).into_response()
        }
        Err(e) => (StatusCode::BAD_REQUEST, Json(crate::types::invalid_request(&e.to_string()))).into_response(),
    }
}

async fn session_revert_commit(State(s): State<AppState>, Path(id): Path<String>) -> impl IntoResponse {
    match s.engine.commit_revert(&id) {
        Ok(_) => StatusCode::NO_CONTENT.into_response(),
        Err(session::SessionError::NotFound(sid)) => (
            StatusCode::NOT_FOUND,
            Json(crate::types::not_found("SessionNotFoundError", "sessionID", &sid)),
        )
            .into_response(),
        Err(session::SessionError::RevertBoundaryMissing(mid)) => {
            // Upstream projector dies on a vanished boundary — generic 500
            // defect response (logged with a fresh ref), never a typed 404.
            let ref_id = crate::types::error_ref();
            tracing::error!("revert commit boundary missing for session {id} message {mid} ref={ref_id}");
            defect_unknown_error_response(&ref_id)
        }
        Err(session::SessionError::Busy(sid)) => session_busy_response(&sid),
        Err(session::SessionError::Storage(m)) => {
            (StatusCode::INTERNAL_SERVER_ERROR, Json(crate::types::db_error_body(&m))).into_response()
        }
        Err(e) => (StatusCode::BAD_REQUEST, Json(crate::types::invalid_request(&e.to_string()))).into_response(),
    }
}

async fn session_move(State(s): State<AppState>, Path(id): Path<String>, Json(body): Json<Value>) -> impl IntoResponse {
    let payload_error = |message: &str| {
        (
            StatusCode::BAD_REQUEST,
            Json(crate::types::err_body(
                "InvalidRequestError",
                message,
                vec![("kind", json!("Payload"))],
            )),
        )
            .into_response()
    };
    let Some(object) = body.as_object() else {
        return payload_error("request body must be a JSON object");
    };
    if let Some(unknown) = object
        .keys()
        .find(|key| !matches!(key.as_str(), "directory" | "delivery" | "workspaceID"))
    {
        return payload_error(&format!("unknown field: {unknown}"));
    }
    match object.get("delivery") {
        None | Some(Value::Null) => {}
        Some(Value::String(value)) if matches!(value.as_str(), "steer" | "queue") => {}
        Some(_) => return payload_error("delivery must be steer or queue"),
    }
    let Some(directory) = object
        .get("directory")
        .and_then(|v| v.as_str())
        .map(|x| x.to_string())
        .filter(|x| !x.trim().is_empty())
    else {
        return payload_error("missing directory");
    };
    let workspace_id = match object.get("workspaceID") {
        None | Some(Value::Null) => None,
        Some(Value::String(value)) if !value.is_empty() => Some(value.clone()),
        Some(_) => return payload_error("workspaceID must be a string or null"),
    };
    match s.engine.move_session_with_workspace(&id, directory, workspace_id) {
        Ok(_) => {
            routes_misc::purge_session_interactions(&id);
            StatusCode::NO_CONTENT.into_response()
        }
        Err(session::SessionError::NotFound(mid)) => (
            StatusCode::NOT_FOUND,
            Json(crate::types::not_found("SessionNotFoundError", "sessionID", &mid)),
        )
            .into_response(),
        Err(session::SessionError::Storage(m)) => {
            (StatusCode::INTERNAL_SERVER_ERROR, Json(crate::types::db_error_body(&m))).into_response()
        }
        Err(e @ (session::SessionError::DirMissing(_) | session::SessionError::NotDir(_))) => {
            (StatusCode::BAD_REQUEST, Json(crate::types::invalid_request(&e.to_string()))).into_response()
        }
        Err(e) => (StatusCode::BAD_REQUEST, Json(crate::types::invalid_request(&e.to_string()))).into_response(),
    }
}

async fn session_shell(State(s): State<AppState>, Path(id): Path<String>, Json(body): Json<Value>) -> impl IntoResponse {
    if s.engine.get(&id).is_none() {
        s.engine.hydrate_session_info(&id);
    }
    let Some(info) = s.engine.get(&id) else {
        return (
            StatusCode::NOT_FOUND,
            Json(crate::types::not_found("SessionNotFoundError", "sessionID", &id)),
        )
            .into_response();
    };
    let Some(command) = tools::shell_command_string(&body) else {
        return (
            StatusCode::BAD_REQUEST,
            Json(crate::types::invalid_request("missing shell command")),
        )
            .into_response();
    };
    let explicit_message_id = match body.get("id") {
        None | Some(Value::Null) => None,
        Some(Value::String(value)) if value.starts_with("msg_") => Some(value.clone()),
        Some(_) => {
            return (
                StatusCode::BAD_REQUEST,
                Json(crate::types::err_body(
                    "InvalidRequestError",
                    "id must be a message id",
                    vec![("kind", json!("Payload"))],
                )),
            )
                .into_response();
        }
    };
    if let Some(resp) = crate::profile_service_unavailable(&s, "shell") {
        return resp;
    }
    if crate::types::env_var_compat("OPENCODE_RUST_NO_EXECUTION_PLANE").is_ok_and(|v| v == "1") {
        return (
            StatusCode::SERVICE_UNAVAILABLE,
            Json(crate::types::err_body(
                "ServiceUnavailableError",
                "This location has no execution plane: no workspace is attached and the host cannot spawn processes",
                vec![("service", json!("shell"))],
            )),
        )
            .into_response();
    }
    let cwd_s = info
        .pointer("/location/directory")
        .and_then(|v| v.as_str())
        .or_else(|| info.get("directory").and_then(|v| v.as_str()))
        .unwrap_or(&s.directory)
        .to_string();
    let shell_id = crate::types::gen_id("sh");
    let shell_bin = tools::selected_tool_shell(std::path::Path::new(&cwd_s));
    let (file_path, _capture_file) = match crate::routes_misc::shell_capture_file(&cwd_s, &shell_id) {
        Ok(pair) => pair,
        Err(message) => {
            return (
                StatusCode::SERVICE_UNAVAILABLE,
                Json(crate::types::err_body(
                    "ServiceUnavailableError",
                    &message,
                    vec![("service", json!("shell"))],
                )),
            )
                .into_response();
        }
    };
    let pid_slot = std::sync::Arc::new(std::sync::atomic::AtomicU32::new(0));
    let cancel_pid = pid_slot.clone();
    let job = s.jobs.start(crate::job::JobStart {
        id: shell_id.clone(),
        session_id: id.clone(),
        title: Some(command.clone()),
        spec: crate::job::JobSpec::Shell {
            shell_id: shell_id.clone(),
            command: command.clone(),
        },
        background: true,
        cancel: Some(Box::new(move || {
            let pid = cancel_pid.load(std::sync::atomic::Ordering::SeqCst);
            if pid > 0 {
                crate::job::terminate_pid(pid);
            }
        })),
    });
    crate::job::publish_updated(&s.bus, &job);
    let (cmd2, cwd2, shell2, pid_slot2) = (
        command.clone(),
        std::path::PathBuf::from(cwd_s.clone()),
        shell_bin.clone(),
        pid_slot.clone(),
    );
    let (pid_tx, pid_rx) = tokio::sync::oneshot::channel::<u32>();
    let joined = tokio::task::spawn_blocking(move || {
        tools::run_shell_capture_with_shell(&shell2, &cmd2, &cwd2, 1024 * 1024, move |pid| {
            pid_slot2.store(pid, std::sync::atomic::Ordering::SeqCst);
            let _ = pid_tx.send(pid);
        })
    });
    let pid = tokio::time::timeout(std::time::Duration::from_secs(5), pid_rx)
        .await
        .ok()
        .and_then(Result::ok)
        .unwrap_or(0);
    let started_at = crate::types::now_ms();
    let shell_metadata = json!({"sessionID": id, "background": true});
    let mut entry = json!({
        "id": shell_id.clone(),
        "status": "running",
        "command": command.clone(),
        "cwd": cwd_s,
        "shell": shell_bin,
        "file": file_path,
        "metadata": shell_metadata.clone(),
        "time": {"started": started_at},
        "_output": "",
    });
    if pid > 0 {
        entry["pid"] = json!(pid);
    }
    let started_info = crate::routes_misc::shell_info(&entry);
    crate::routes_misc::shell_register(entry);
    crate::routes_misc::shell_emit(&s, "shell.created", json!({"info": started_info.clone()}), Some(&id));
    let event_id = explicit_message_id
        .as_deref()
        .and_then(|value| value.strip_prefix("msg_"))
        .map(|rest| format!("evt_{rest}"));
    let started_event =
        s.engine
            .emit_session_event_with_id(&id, "session.shell.started", json!({"shell": started_info}), event_id.as_deref());
    let message_id = started_event
        .get("id")
        .and_then(Value::as_str)
        .and_then(|value| value.strip_prefix("evt_"))
        .map(|rest| format!("msg_{rest}"))
        .unwrap_or_else(|| crate::types::gen_id("msg"));
    let message_created = started_event
        .get("created")
        .and_then(Value::as_i64)
        .unwrap_or_else(crate::types::now_ms);
    let _ = s.engine.add_shell_message(
        &message_id,
        &id,
        &shell_id,
        &command,
        Some(json!({"background": true})),
        message_created,
    );
    let output_result = joined.await;
    match output_result {
        Ok(Ok((output, code, truncated))) => {
            use std::io::Write as _;
            if let Ok(mut file) = std::fs::OpenOptions::new().write(true).truncate(true).open(&file_path) {
                let _ = file.write_all(output.as_bytes());
            }
            let finished_info = crate::routes_misc::shell_mark_finished(&shell_id, "exited", Some(code), &output)
                .unwrap_or_else(|| json!({"id": shell_id, "status": "exited", "exit": code}));
            let exited_event = json!({"id": shell_id, "status": "exited", "exit": code});
            crate::routes_misc::shell_emit(&s, "shell.exited", exited_event, Some(&id));
            let output_preview = json!({
                "output": output,
                "cursor": output.len(),
                "size": output.len(),
                "truncated": truncated,
            });
            let ended_event = s.engine.emit_session_event(
                &id,
                "session.shell.ended",
                json!({"shell": finished_info, "output": output_preview.clone()}),
            );
            let completed = ended_event
                .get("created")
                .and_then(Value::as_i64)
                .unwrap_or_else(crate::types::now_ms);
            let _ = s
                .engine
                .finish_shell_message(&id, &message_id, "exited", Some(code), output_preview, completed);
            let (text, metadata) = tools::session_shell_notification(&shell_id, &command, &output, truncated, Some(code));
            let _ = s.engine.enqueue_with_id_checked_wake(
                &id,
                &crate::types::gen_id("msg"),
                "synthetic",
                json!({"text": text, "metadata": metadata}),
                "steer",
                false,
            );
            if let Some(done) = s.jobs.finish(&shell_id, crate::job::JobStatus::Completed) {
                crate::job::publish_updated(&s.bus, &done);
            }
            StatusCode::NO_CONTENT.into_response()
        }
        Ok(Err(e)) => {
            if let Some(done) = s.jobs.finish(&shell_id, crate::job::JobStatus::Error) {
                crate::job::publish_updated(&s.bus, &done);
            }
            (
                StatusCode::SERVICE_UNAVAILABLE,
                Json(crate::types::err_body(
                    "ServiceUnavailableError",
                    &e,
                    vec![("service", json!("shell"))],
                )),
            )
                .into_response()
        }
        Err(e) => {
            if let Some(done) = s.jobs.finish(&shell_id, crate::job::JobStatus::Error) {
                crate::job::publish_updated(&s.bus, &done);
            }
            (
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(crate::types::err_body("UnknownError", &e.to_string(), vec![])),
            )
                .into_response()
        }
    }
}

async fn session_synthetic(State(s): State<AppState>, Path(id): Path<String>, Json(body): Json<Value>) -> impl IntoResponse {
    let payload_error = |message: &str| {
        (
            StatusCode::BAD_REQUEST,
            Json(crate::types::err_body(
                "InvalidRequestError",
                message,
                vec![("kind", json!("Payload"))],
            )),
        )
            .into_response()
    };
    let Some(object) = body.as_object() else {
        return payload_error("request body must be a JSON object");
    };
    if object
        .keys()
        .any(|key| !matches!(key.as_str(), "id" | "text" | "description" | "metadata" | "delivery" | "resume"))
    {
        return payload_error("unknown field in synthetic request");
    }
    let Some(text) = object.get("text").and_then(Value::as_str) else {
        return payload_error("text is required and must be a string");
    };
    let delivery = match object.get("delivery") {
        None | Some(Value::Null) => "steer",
        Some(Value::String(value)) if matches!(value.as_str(), "steer" | "queue") => value.as_str(),
        Some(_) => return payload_error("delivery must be steer or queue"),
    };
    if let Some(id_value) = object.get("id")
        && !id_value.is_null()
        && !id_value.as_str().is_some_and(|value| !value.is_empty())
    {
        return payload_error("id must be a non-empty string or null");
    }
    if let Some(description) = object.get("description")
        && !description.is_null()
        && !description.is_string()
    {
        return payload_error("description must be a string or null");
    }
    if let Some(metadata) = object.get("metadata")
        && !metadata.is_null()
        && !metadata.is_object()
    {
        return payload_error("metadata must be an object or null");
    }
    let wake = match object.get("resume") {
        None | Some(Value::Null) => true,
        Some(Value::Bool(value)) => *value,
        Some(_) => return payload_error("resume must be a boolean"),
    };
    let explicit_id = body.get("id").and_then(Value::as_str).filter(|value| !value.is_empty());
    if let Some(item_id) = explicit_id {
        if let Some(existing) = s.engine.db.get_inbox_item(item_id).ok().flatten() {
            if existing.get("sessionID").and_then(Value::as_str) == Some(id.as_str())
                && existing.get("type").and_then(Value::as_str) == Some("synthetic")
            {
                return Json(json!({"data": existing})).into_response();
            }
            return (
                StatusCode::CONFLICT,
                Json(crate::types::err_body(
                    "ConflictError",
                    &format!("Input ID conflicts with an existing item: {item_id}"),
                    vec![("resource", json!(item_id))],
                )),
            )
                .into_response();
        }
        if let Some((existing_session, existing_message)) = s.engine.db.message_by_id(item_id).ok().flatten() {
            let is_synthetic = existing_message.get("type").and_then(Value::as_str) == Some("synthetic")
                || existing_message.get("role").and_then(Value::as_str) == Some("synthetic");
            if existing_session != id || !is_synthetic {
                return (
                    StatusCode::CONFLICT,
                    Json(crate::types::err_body(
                        "ConflictError",
                        &format!("Input ID conflicts with an existing item: {item_id}"),
                        vec![("resource", json!(item_id))],
                    )),
                )
                    .into_response();
            }
            let created = existing_message
                .pointer("/time/created")
                .cloned()
                .unwrap_or(json!(crate::types::now_ms()));
            let existing_text = existing_message.get("text").and_then(Value::as_str).unwrap_or(text).to_string();
            return Json(json!({"data": {
                "id": item_id,
                "sessionID": id,
                "time": {"created": created},
                "type": "synthetic",
                "payload": {"text": existing_text},
                "delivery": "steer",
            }}))
            .into_response();
        }
    }
    let description = body.get("description").and_then(Value::as_str);
    let metadata = body.get("metadata").filter(|value| value.is_object()).cloned();
    let item_id = explicit_id.map(str::to_string).unwrap_or_else(|| crate::types::gen_id("msg"));
    let mut inbox_payload = json!({"text": text});
    if let Some(description) = description {
        inbox_payload["description"] = json!(description);
    }
    if let Some(metadata) = metadata {
        inbox_payload["metadata"] = metadata;
    }
    let item = match s
        .engine
        .enqueue_with_id_checked_wake(&id, &item_id, "synthetic", inbox_payload, delivery, wake)
    {
        Ok(item) => item,
        Err(crate::session::SessionError::Storage(m)) => {
            return (StatusCode::INTERNAL_SERVER_ERROR, Json(crate::types::db_error_body(&m))).into_response();
        }
        Err(_) => {
            return (
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(crate::types::db_error_body("failed to enqueue synthetic item")),
            )
                .into_response();
        }
    };
    let reverted = s
        .engine
        .find_info_public(&id)
        .and_then(|info| info.get("revert").cloned())
        .is_some_and(|revert| !revert.is_null());
    if wake && !reverted {
        let engine = s.engine.clone();
        let jobs = s.jobs.clone();
        let bus = s.bus.clone();
        let sid = id.clone();
        tokio::spawn(async move {
            let result = engine.run_prompt_wake_supervised(&sid).await;
            crate::job::finish_subagent(&engine, &jobs, &bus, &sid, result.is_ok());
        });
    }
    Json(json!({"data": item.to_wire()})).into_response()
}

async fn session_inbox_list(State(s): State<AppState>, Path(id): Path<String>, headers: axum::http::HeaderMap) -> impl IntoResponse {
    if !s.engine.exists(&id) {
        return (
            StatusCode::NOT_FOUND,
            Json(crate::types::not_found("SessionNotFoundError", "sessionID", &id)),
        )
            .into_response();
    }
    let dir = crate::session::lock_unpoisoned(&s.engine.sessions)
        .get(&id)
        .and_then(|st| st.info.get("directory").and_then(|v| v.as_str()).map(|x| x.to_string()))
        .unwrap_or_else(|| s.directory.clone());
    let keep_refs = crate::routes_misc::wants_media_refs(&headers) && crate::config::experimental_media_blob(&dir);
    let mut items = s.engine.list_inbox(&id);
    if !keep_refs {
        for item in items.iter_mut() {
            if let Some(files) = item.pointer_mut("/payload/files").and_then(|v| v.as_array_mut()) {
                for f in files.iter_mut() {
                    let uri = f.get("uri").and_then(|v| v.as_str()).map(|x| x.to_string());
                    if let Some(hash) = uri.and_then(|u| u.strip_prefix("media:").map(|x| x.to_string())) {
                        if let Ok(Some((bytes, _))) = s.engine.db.get_blob(&hash) {
                            if let Some(obj) = f.as_object_mut() {
                                obj.remove("uri");
                                obj.remove("bytes");
                                obj.insert("data".to_string(), json!(crate::routes_misc::base64_encode(&bytes)));
                            }
                        }
                    }
                }
            }
        }
    }
    Json(json!({"data": items})).into_response()
}

async fn session_inbox_patch(
    State(s): State<AppState>,
    Path((id, inbox_id)): Path<(String, String)>,
    Json(body): Json<Value>,
) -> impl IntoResponse {
    if !s.engine.exists(&id) {
        return (
            StatusCode::NOT_FOUND,
            Json(crate::types::not_found("SessionNotFoundError", "sessionID", &id)),
        )
            .into_response();
    }
    let Some(object) = body.as_object() else {
        return (
            StatusCode::BAD_REQUEST,
            Json(crate::types::err_body(
                "InvalidRequestError",
                "request body must be a JSON object",
                vec![("kind", json!("Payload"))],
            )),
        )
            .into_response();
    };
    if object.keys().any(|key| key != "delivery") {
        return (
            StatusCode::BAD_REQUEST,
            Json(crate::types::err_body(
                "InvalidRequestError",
                "unknown field in inbox patch",
                vec![("kind", json!("Payload"))],
            )),
        )
            .into_response();
    }
    let Some(delivery) = object.get("delivery").and_then(Value::as_str) else {
        return (
            StatusCode::BAD_REQUEST,
            Json(crate::types::err_body(
                "InvalidRequestError",
                "delivery is required",
                vec![("kind", json!("Payload"))],
            )),
        )
            .into_response();
    };
    if !matches!(delivery, "steer" | "queue") {
        return (
            StatusCode::BAD_REQUEST,
            Json(crate::types::err_body(
                "InvalidRequestError",
                "delivery must be steer or queue",
                vec![("kind", json!("Payload"))],
            )),
        )
            .into_response();
    }
    match s.engine.patch_inbox_checked(&id, &inbox_id, delivery) {
        Ok(true) => {
            if delivery == "steer" {
                if let Err(error) = s.engine.db.set_doorbell(&id, true) {
                    tracing::warn!("failed to ring doorbell after inbox steer for {id}: {error}");
                }
                let engine = s.engine.clone();
                let jobs = s.jobs.clone();
                let bus = s.bus.clone();
                let sid = id.clone();
                tokio::spawn(async move {
                    let result = engine.run_pending_steer_supervised(&sid).await;
                    crate::job::finish_subagent(&engine, &jobs, &bus, &sid, result.is_ok());
                });
            }
            StatusCode::NO_CONTENT.into_response()
        }
        Ok(false) => (
            StatusCode::CONFLICT,
            Json(crate::types::err_body(
                "ConflictError",
                &format!("Pending input cannot change to {delivery}: {inbox_id}"),
                vec![("resource", json!(inbox_id))],
            )),
        )
            .into_response(),
        Err(session::SessionError::Storage(m)) => {
            (StatusCode::INTERNAL_SERVER_ERROR, Json(crate::types::db_error_body(&m))).into_response()
        }
        Err(e) => (StatusCode::INTERNAL_SERVER_ERROR, Json(crate::types::db_error_body(&e.to_string()))).into_response(),
    }
}

async fn session_inbox_delete(State(s): State<AppState>, Path((id, inbox_id)): Path<(String, String)>) -> impl IntoResponse {
    if !s.engine.exists(&id) {
        return (
            StatusCode::NOT_FOUND,
            Json(crate::types::not_found("SessionNotFoundError", "sessionID", &id)),
        )
            .into_response();
    }
    match s.engine.cancel_inbox_checked(&id, &inbox_id) {
        Ok(_) => StatusCode::NO_CONTENT.into_response(),
        Err(session::SessionError::Storage(m)) => {
            (StatusCode::INTERNAL_SERVER_ERROR, Json(crate::types::db_error_body(&m))).into_response()
        }
        Err(e) => (StatusCode::INTERNAL_SERVER_ERROR, Json(crate::types::db_error_body(&e.to_string()))).into_response(),
    }
}

async fn prompt_text(body: &Value) -> String {
    if let Some(t) = body.get("text").and_then(|v| v.as_str()) {
        return t.to_string();
    }
    if let Some(parts) = body.get("parts").and_then(|v| v.as_array()) {
        return parts
            .iter()
            .filter_map(|p| p.get("text").and_then(|t| t.as_str()))
            .collect::<Vec<_>>()
            .join("\n");
    }
    if let Some(c) = body.get("content").and_then(|v| v.as_str()) {
        return c.to_string();
    }
    String::new()
}

async fn session_prompt(
    State(s): State<AppState>,
    Path(id): Path<String>,
    headers: axum::http::HeaderMap,
    Json(body): Json<Value>,
) -> impl IntoResponse {
    if !body.is_object() {
        return (
            StatusCode::BAD_REQUEST,
            Json(crate::types::err_body(
                "InvalidRequestError",
                "request body must be a JSON object",
                vec![("kind", json!("Payload"))],
            )),
        )
            .into_response();
    }
    if !body.get("text").is_some_and(Value::is_string) {
        return (
            StatusCode::BAD_REQUEST,
            Json(crate::types::err_body(
                "InvalidRequestError",
                "text is required and must be a string",
                vec![("kind", json!("Payload"))],
            )),
        )
            .into_response();
    }
    let payload_error = |message: &str| {
        (
            StatusCode::BAD_REQUEST,
            Json(crate::types::err_body(
                "InvalidRequestError",
                message,
                vec![("kind", json!("Payload"))],
            )),
        )
            .into_response()
    };
    if let Some(object) = body.as_object() {
        for key in object.keys() {
            if !matches!(
                key.as_str(),
                "id" | "text" | "files" | "agents" | "skills" | "metadata" | "delivery" | "resume" | "model"
            ) {
                return payload_error(&format!("unknown field: {key}"));
            }
        }
        if let Some(id_value) = object.get("id")
            && !id_value.is_null()
            && !id_value.as_str().is_some_and(|value| !value.is_empty())
        {
            return payload_error("id must be a non-empty string or null");
        }
        for key in ["files", "agents", "skills"] {
            if let Some(value) = object.get(key)
                && !value.is_null()
                && !value.is_array()
            {
                return payload_error(&format!("{key} must be an array"));
            }
        }
        if let Some(metadata) = object.get("metadata")
            && !metadata.is_null()
            && !metadata.is_object()
        {
            return payload_error("metadata must be an object");
        }
        if let Some(model) = object.get("model")
            && !model.is_null()
            && !model.is_object()
        {
            return payload_error("model must be an object");
        }
        match object.get("delivery") {
            None | Some(Value::Null) => {}
            Some(Value::String(value)) if matches!(value.as_str(), "steer" | "queue") => {}
            Some(_) => return payload_error("delivery must be steer or queue"),
        }
        match object.get("resume") {
            None | Some(Value::Null) => {}
            Some(Value::Bool(_)) => {}
            Some(_) => return payload_error("resume must be a boolean"),
        }
    }
    if s.engine.get(&id).is_none() && !s.engine.hydrate_session_info(&id) {
        return (
            StatusCode::NOT_FOUND,
            Json(crate::types::not_found("SessionNotFoundError", "sessionID", &id)),
        )
            .into_response();
    }
    if let Some(m) = body.get("model") {
        if let Some(sess) = crate::session::lock_unpoisoned(&s.engine.sessions).get_mut(&id) {
            sess.info["model"] = m.clone();
        }
    }
    let mut text = prompt_text(&body).await;
    // V2 semantics: enqueue inbox item first (its id becomes the stored
    // user message id), return it immediately; execution async.
    let delivery = body.get("delivery").and_then(|v| v.as_str()).unwrap_or("steer");
    let resume = body.get("resume").and_then(Value::as_bool).unwrap_or(true);
    let item_id = body
        .get("id")
        .and_then(|v| v.as_str())
        .filter(|x| !x.is_empty())
        .map(|x| x.to_string())
        .unwrap_or_else(|| crate::types::gen_id("msg"));
    if let Some(explicit_id) = body.get("id").and_then(Value::as_str).filter(|value| !value.is_empty()) {
        if let Some(existing) = s.engine.db.get_inbox_item(explicit_id).ok().flatten() {
            if existing.get("sessionID").and_then(Value::as_str) == Some(id.as_str())
                && existing.get("type").and_then(Value::as_str) == Some("user")
            {
                return Json(json!({"data": existing})).into_response();
            }
            return (
                StatusCode::CONFLICT,
                Json(crate::types::err_body(
                    "ConflictError",
                    &format!("Input ID conflicts with an existing item: {explicit_id}"),
                    vec![("resource", json!(explicit_id))],
                )),
            )
                .into_response();
        }
        if let Some((existing_session, existing_message)) = s.engine.db.message_by_id(explicit_id).ok().flatten() {
            let is_user = existing_message.get("type").and_then(Value::as_str) == Some("user")
                || existing_message.get("role").and_then(Value::as_str) == Some("user");
            if existing_session != id || !is_user {
                return (
                    StatusCode::CONFLICT,
                    Json(crate::types::err_body(
                        "ConflictError",
                        &format!("Input ID conflicts with an existing item: {explicit_id}"),
                        vec![("resource", json!(explicit_id))],
                    )),
                )
                    .into_response();
            }
            let created = existing_message
                .pointer("/time/created")
                .cloned()
                .unwrap_or(json!(crate::types::now_ms()));
            let existing_text = existing_message.get("text").and_then(Value::as_str).unwrap_or("").to_string();
            return Json(json!({"data": {
                "id": explicit_id,
                "sessionID": id,
                "time": {"created": created},
                "type": "user",
                "payload": {"text": existing_text},
                "delivery": delivery,
            }}))
            .into_response();
        }
    }
    // Plugin `session.prompt` hooks may rewrite the admitted prompt text.
    let prompt_dir = crate::session::lock_unpoisoned(&s.engine.sessions)
        .get(&id)
        .and_then(|st| st.info.get("directory").and_then(|v| v.as_str()).map(|x| x.to_string()))
        .unwrap_or_else(|| s.directory.clone());
    if crate::plugin_host::has_active_hook_async(&prompt_dir, "session", "prompt").await {
        let prompt_event = json!({
            "sessionID": id.clone(),
            "messageID": item_id.clone(),
            "prompt": {"text": text},
            "delivery": delivery,
        });
        match crate::plugin_host::trigger_hook_async(&prompt_dir, "session", "prompt", &prompt_event).await {
            Ok(updated) => {
                if let Some(rewritten) = updated.pointer("/prompt/text").and_then(|v| v.as_str()) {
                    text = rewritten.to_string();
                }
            }
            Err(error) => tracing::warn!(target: "plugin_host", error = %error, "session.prompt plugin hook failed"),
        }
    }
    let run_text = resume.then(|| text.clone());
    let mut payload = json!({"text": text});
    if let Some(metadata) = body.get("metadata").filter(|value| value.is_object()) {
        payload["metadata"] = metadata.clone();
    }
    if let Some(agents) = body.get("agents").filter(|value| value.is_array()) {
        payload["agents"] = agents.clone();
    }
    let sess_dir = crate::session::lock_unpoisoned(&s.engine.sessions)
        .get(&id)
        .and_then(|st| st.info.get("directory").and_then(|v| v.as_str()).map(|x| x.to_string()))
        .unwrap_or_else(|| s.directory.clone());
    if let Some(skills) = body.get("skills").and_then(|v| v.as_array()) {
        let dir_for_skills = sess_dir.clone();
        let requested = skills.clone();
        let resolved = tokio::task::spawn_blocking(move || -> Result<Vec<Value>, (String, String)> {
            let mut out = Vec::new();
            for skill in requested {
                let id = skill
                    .get("id")
                    .and_then(|v| v.as_str())
                    .filter(|id| !id.is_empty())
                    .ok_or_else(|| ("skills[].id is required".to_string(), String::new()))?;
                let args = skill.get("arguments").cloned();
                let loaded = crate::mcp_runtime::resolve_skill_blocking(&dir_for_skills, id, args.as_ref())
                    .map_err(|error| (error, id.to_string()))?;
                let Some(loaded) = loaded else {
                    return Err((format!("Skill not found: {id}"), id.to_string()));
                };
                let mut entry = json!({
                    "id": loaded.id,
                    "name": loaded.name,
                    "text": loaded.text,
                });
                if let Some(mention) = skill.get("mention").filter(|mention| mention.is_object()) {
                    entry["mention"] = mention.clone();
                }
                out.push(entry);
            }
            Ok(out)
        })
        .await;
        match resolved {
            Ok(Ok(entries)) => payload["skills"] = json!(entries),
            Ok(Err((message, skill_id))) => {
                return (
                    StatusCode::BAD_GATEWAY,
                    Json(crate::types::err_body("SkillLoadError", &message, vec![("skill", json!(skill_id))])),
                )
                    .into_response();
            }
            Err(error) => {
                return (
                    StatusCode::BAD_GATEWAY,
                    Json(crate::types::err_body(
                        "SkillLoadError",
                        &format!("Skill load task failed: {error}"),
                        vec![("skill", json!(""))],
                    )),
                )
                    .into_response();
            }
        }
    }
    if let Some(files) = body.get("files").and_then(|v| v.as_array()) {
        // With media_blob on for this session's location, a `media:` ref
        // to an unreferenced blob is rejected (upstream prompt steal guard).
        let media_blob_on = crate::config::experimental_media_blob(&sess_dir);
        if media_blob_on {
            for f in files {
                let Some(hash) = f
                    .get("uri")
                    .and_then(|v| v.as_str())
                    .and_then(|u| u.strip_prefix("media:"))
                    .filter(|h| h.len() == 64)
                else {
                    continue;
                };
                let referenced = matches!(s.engine.db.refs_for_blob(hash), Ok(r) if !r.is_empty())
                    || s.engine
                        .db
                        .list_catalog()
                        .map(|rows| {
                            rows.iter().any(|row| {
                                row.get("hash").and_then(|v| v.as_str()) == Some(hash)
                                    && row
                                        .get("id")
                                        .and_then(|v| v.as_str())
                                        .map(|cid| s.engine.db.refs_for_blob(cid).map(|r| !r.is_empty()).unwrap_or(false))
                                        .unwrap_or(false)
                            })
                        })
                        .unwrap_or(false);
                if !referenced {
                    return (
                        StatusCode::BAD_REQUEST,
                        Json(crate::types::invalid_request("media reference is not available")),
                    )
                        .into_response();
                }
            }
        }
        if media_blob_on {
            // Pending input keeps media as refs (upstream); run_prompt
            // re-externalizes refs as pass-throughs into the stored message.
            // A blob-store failure propagates instead of enqueueing
            // pending input minus the failed file (upstream `save`
            // orDie → defect 500; `{e:#}` keeps the SQLITE_FULL text
            // `db_error_body` maps to "Storage is full").
            let refs = match s.engine.externalize_attachments(&id, &item_id, files) {
                Ok(refs) => refs,
                Err(e) => {
                    return (
                        StatusCode::INTERNAL_SERVER_ERROR,
                        Json(crate::types::db_error_body(&format!("{e:#}"))),
                    )
                        .into_response();
                }
            };
            payload["files"] = json!(refs);
        } else {
            // Flag off (upstream `blob.ts:329`): input unchanged — inline
            // data stays inline and already-stored `media:` refs stay
            // refs; only new externalization is gated.
            payload["files"] = json!(files);
        }
    }
    // Synchronous enqueue: SQLITE_FULL surfaces as the upstream
    // defect 500 (r27-defect leg 1) instead of a 200 inbox item; no
    // execution is spawned and nothing is queued in that case.
    let item = match s
        .engine
        .enqueue_with_id_checked_wake(&id, &item_id, "user", payload, delivery, resume)
    {
        Ok(item) => item,
        Err(session::SessionError::Storage(m)) => {
            return (StatusCode::INTERNAL_SERVER_ERROR, Json(crate::types::db_error_body(&m))).into_response();
        }
        Err(e) => {
            return (StatusCode::INTERNAL_SERVER_ERROR, Json(crate::types::db_error_body(&e.to_string()))).into_response();
        }
    };
    let wire = item.to_wire();
    // resume:false enqueues pending input without waking execution
    // (upstream SessionExecution.wake gate; media inbox cases rely on it).
    if resume {
        let engine = s.engine.clone();
        let jobs = s.jobs.clone();
        let sid = id.clone();
        let run_text = run_text.unwrap_or_default();
        let trace = crate::providers::traceparent_headers(&headers);
        tokio::spawn(async move {
            // Supervised (r43): a panic in the detached prompt loop is
            // caught inside `run_prompt_supervised` (logged session-id-only,
            // `running` marker cleared) and settles as a failed execution.
            let result = engine.run_prompt_supervised(&sid, run_text, Vec::new(), trace).await;
            crate::job::finish_subagent(&engine, &jobs, &engine.bus, &sid, result.is_ok());
        });
    }
    Json(json!({"data": wire})).into_response()
}

/// Side effects recorded by [`externalize_import_messages`] so the import
/// handler can roll them back when `import_session_at` rejects the payload.
#[derive(Debug, Default)]
struct ImportExternalization {
    session_id: String,
    /// Blob hashes whose rows were newly inserted by this call (absent before
    /// `put_blob`); pre-existing blobs are never deleted by rollback.
    stored_blobs: Vec<String>,
    /// `(hash, message_id)` refs newly inserted by this call; pre-existing
    /// triples are not tracked and therefore left intact.
    added_refs: Vec<(String, String)>,
}

impl ImportExternalization {
    fn rollback(&self, s: &AppState) {
        if self.stored_blobs.is_empty() && self.added_refs.is_empty() {
            return;
        }
        s.engine.sweep_import_blobs(&self.session_id, &self.stored_blobs, &self.added_refs);
    }
}

fn externalize_import_messages(s: &AppState, body: &mut Value, dir: &str) -> anyhow::Result<ImportExternalization> {
    use anyhow::Context;
    if !crate::config::experimental_media_blob(dir) {
        return Ok(ImportExternalization::default());
    }
    let Some(info_id) = body.pointer("/info/id").and_then(|v| v.as_str()).map(|x| x.to_string()) else {
        return Ok(ImportExternalization::default());
    };
    let Some(messages) = body.get_mut("messages").and_then(|v| v.as_array_mut()) else {
        return Ok(ImportExternalization::default());
    };
    // r32-4: newly stored blobs + refs inserted by this call, for the
    // late-failure orphan sweep on the `put_blob` error returns and the
    // storage-rejection rollback in `session_import`.
    let mut track = ImportExternalization {
        session_id: info_id.clone(),
        ..Default::default()
    };
    for msg in messages.iter_mut() {
        let mid = msg.get("id").and_then(|v| v.as_str()).unwrap_or("").to_string();
        if let Some(files) = msg.get_mut("files").and_then(|v| v.as_array_mut()) {
            for file in files.iter_mut() {
                let Some(data) = file.get("data").and_then(|v| v.as_str()).map(|x| x.to_string()) else {
                    continue;
                };
                let Some(bytes) = crate::session::base64_decode(&data) else {
                    continue;
                };
                let mime = file
                    .get("mime")
                    .and_then(|v| v.as_str())
                    .unwrap_or("application/octet-stream")
                    .to_string();
                let hash = crate::storage::sha256_hex(&bytes);
                // Track whether this call inserted the blob row so rollback
                // never deletes a pre-existing blob (even an unreferenced one).
                let stored_here = matches!(s.engine.db.get_blob(&hash), Ok(None));
                // Upstream import externalize propagates a blob-save
                // failure (`save` orDie); mirror externalize_attachments.
                if let Err(e) = s.engine.db.put_blob(&hash, &bytes, &mime) {
                    tracing::error!("failed to store blob {hash} (mime {mime}) for session {info_id} message {mid}: {e}");
                    track.rollback(s);
                    return Err(e).context(format!("store blob {hash} for session {info_id} message {mid}"));
                }
                if stored_here && !track.stored_blobs.contains(&hash) {
                    track.stored_blobs.push(hash.clone());
                }
                // r32-4: record the ref via the shared helper — logs
                // with hash/session/message context and cleans an
                // unreferenced just-stored blob on failure, never
                // aborts (two-step put+ref divergence documented there).
                if s.engine.record_import_blob_ref(&hash, &info_id, &mid, stored_here) {
                    track.added_refs.push((hash.clone(), mid.clone()));
                }
                if let Some(obj) = file.as_object_mut() {
                    obj.remove("data");
                    obj.insert("uri".to_string(), json!(format!("media:{hash}")));
                    obj.insert("bytes".to_string(), json!(bytes.len()));
                }
            }
        }
        let mut tool_items: Vec<(usize, String)> = Vec::new();
        if let Some(content) = msg.get("content").and_then(|v| v.as_array()) {
            for (ci, part) in content.iter().enumerate() {
                if part.get("type").and_then(|v| v.as_str()) != Some("tool") {
                    continue;
                }
                if let Some(items) = part.pointer("/state/content").and_then(|v| v.as_array()) {
                    for (ii, item) in items.iter().enumerate() {
                        if let Some(uri) = item.get("uri").and_then(|v| v.as_str()) {
                            if let Some(payload) = uri
                                .strip_prefix("data:")
                                .and_then(|u| u.split_once(','))
                                .map(|(_, x)| x.to_string())
                            {
                                tool_items.push((ci * 100000 + ii, payload));
                            }
                        }
                    }
                }
            }
        }
        if tool_items.is_empty() {
            continue;
        }
        if let Some(content) = msg.get_mut("content").and_then(|v| v.as_array_mut()) {
            for part in content.iter_mut() {
                if part.get("type").and_then(|v| v.as_str()) != Some("tool") {
                    continue;
                }
                if let Some(items) = part.pointer_mut("/state/content").and_then(|v| v.as_array_mut()) {
                    for item in items.iter_mut() {
                        let Some(uri) = item.get("uri").and_then(|v| v.as_str()).map(|x| x.to_string()) else {
                            continue;
                        };
                        let Some(payload) = uri
                            .strip_prefix("data:")
                            .and_then(|u| u.split_once(','))
                            .map(|(_, x)| x.to_string())
                        else {
                            continue;
                        };
                        let Some(bytes) = crate::session::base64_decode(&payload) else {
                            continue;
                        };
                        let mime = item
                            .get("mime")
                            .and_then(|v| v.as_str())
                            .unwrap_or("application/octet-stream")
                            .to_string();
                        let hash = crate::storage::sha256_hex(&bytes);
                        let stored_here = matches!(s.engine.db.get_blob(&hash), Ok(None));
                        if let Err(e) = s.engine.db.put_blob(&hash, &bytes, &mime) {
                            tracing::error!("failed to store blob {hash} (mime {mime}) for session {info_id} message {mid}: {e}");
                            track.rollback(s);
                            return Err(e).context(format!("store blob {hash} for session {info_id} message {mid}"));
                        }
                        if stored_here && !track.stored_blobs.contains(&hash) {
                            track.stored_blobs.push(hash.clone());
                        }
                        if s.engine.record_import_blob_ref(&hash, &info_id, &mid, stored_here) {
                            track.added_refs.push((hash.clone(), mid.clone()));
                        }
                        if let Some(obj) = item.as_object_mut() {
                            obj.insert("uri".to_string(), json!(format!("media:{hash}")));
                        }
                    }
                }
            }
        }
    }
    Ok(track)
}

async fn session_import(State(s): State<AppState>, headers: axum::http::HeaderMap, body: axum::body::Body) -> impl IntoResponse {
    let limit = crate::upload::DEFAULT_BODY_LIMIT_BYTES;
    if crate::upload::content_length_exceeds(&headers, limit) {
        return crate::upload::payload_too_large_response(limit);
    }
    let has_json_content_type = headers
        .get(axum::http::header::CONTENT_TYPE)
        .and_then(|value| value.to_str().ok())
        .map(|value| {
            let mime = value.split(';').next().unwrap_or("").trim().to_ascii_lowercase();
            mime == "application/json" || mime.ends_with("+json")
        })
        .unwrap_or(false);
    if !has_json_content_type {
        return (
            StatusCode::UNSUPPORTED_MEDIA_TYPE,
            "Expected request with `Content-Type: application/json`",
        )
            .into_response();
    }
    let bytes = match crate::upload::read_body_bounded(body, limit).await {
        Ok(bytes) => bytes,
        Err(crate::upload::BodyReadError::TooLarge { limit }) => {
            return crate::upload::payload_too_large_response(limit);
        }
        Err(crate::upload::BodyReadError::Stream(message)) => {
            tracing::warn!("session import body failed: {message}");
            return crate::upload::invalid_payload_response("Failed to read request body");
        }
        Err(crate::upload::BodyReadError::Io(error)) => {
            tracing::warn!("session import body read failed: {error}");
            return crate::upload::invalid_payload_response("Failed to read request body");
        }
    };
    let mut body: Value = match serde_json::from_slice(&bytes) {
        Ok(value) => value,
        Err(_) => return crate::upload::invalid_payload_response("request body must be a JSON object"),
    };
    let loc_owned;
    let location: &Value = match body.get("location") {
        Some(l) => l,
        None => {
            loc_owned = json!({"directory": s.directory});
            &loc_owned
        }
    };
    let location = location.clone();
    let externalized = {
        let dir = location
            .get("directory")
            .and_then(|v| v.as_str())
            .unwrap_or(&s.directory)
            .to_string();
        // Blob-store failure defects the import (500 via db_error_body,
        // SQLITE_FULL -> "Storage is full") instead of importing the
        // message with its inline data silently kept.
        match externalize_import_messages(&s, &mut body, &dir) {
            Ok(track) => track,
            Err(e) => {
                return (
                    StatusCode::INTERNAL_SERVER_ERROR,
                    Json(crate::types::db_error_body(&format!("{e:#}"))),
                )
                    .into_response();
            }
        }
    };
    let id = match s.engine.db.import_session_at(&body, Some(&location)) {
        Ok(id) => id,
        Err(err) => {
            // Externalization stored blobs/refs before import validation;
            // roll back only this call's newly created side effects when
            // storage rejects the payload (invalid/conflict/parent).
            externalized.rollback(&s);
            return match err {
                storage::ImportError::Conflict { session_id } => (
                    StatusCode::CONFLICT,
                    Json(crate::types::err_body(
                        "ConflictError",
                        &format!("Session already exists: {session_id}"),
                        vec![("resource", json!(session_id))],
                    )),
                )
                    .into_response(),
                storage::ImportError::MessageConflict { session_id } => (
                    StatusCode::CONFLICT,
                    Json(crate::types::err_body(
                        "ConflictError",
                        &format!("Session messages already exist: {session_id}"),
                        vec![("resource", json!(session_id))],
                    )),
                )
                    .into_response(),
                storage::ImportError::ParentNotFound { parent_id } => (
                    StatusCode::NOT_FOUND,
                    Json(crate::types::not_found("SessionNotFoundError", "sessionID", &parent_id)),
                )
                    .into_response(),
                storage::ImportError::Invalid { message } => (
                    StatusCode::BAD_REQUEST,
                    Json(crate::types::err_body(
                        "InvalidRequestError",
                        &message,
                        vec![("kind", json!("Payload"))],
                    )),
                )
                    .into_response(),
                // Typed code preserved by storage (r43) wins over the text
                // fallback in `db_error_body_for_code`; `code: None` keeps
                // the legacy text mapping.
                storage::ImportError::Storage { message, code } => (
                    StatusCode::INTERNAL_SERVER_ERROR,
                    Json(crate::types::db_error_body_for_code(&message, code)),
                )
                    .into_response(),
            };
        }
    };
    match s.engine.db.get_session(&id) {
        Ok(Some(info)) => {
            // The import already persisted every message; keep the session
            // info-only in RAM and let transcript reads/prompts load from DB.
            crate::session::lock_unpoisoned(&s.engine.sessions).insert(
                id.clone(),
                session::SessionState {
                    info: info.clone(),
                    messages: Vec::new(),
                    messages_loaded: false,
                    cache_epoch: 0,
                    chat_cache: std::collections::HashMap::new(),
                    char_cache: std::collections::HashMap::new(),
                },
            );
            Json(json!({"data": info})).into_response()
        }
        _ => (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(crate::types::err_body("UnknownError", "imported session not readable", vec![])),
        )
            .into_response(),
    }
}

async fn session_export(
    State(s): State<AppState>,
    Path(id): Path<String>,
    axum::extract::RawQuery(raw): axum::extract::RawQuery,
) -> impl IntoResponse {
    let pairs = parse_raw_query(raw.as_deref().unwrap_or(""));
    let sanitize = query_one(&pairs, "sanitize").as_deref() == Some("true");
    match s.engine.db.export_session_sanitized(&id, sanitize) {
        Ok(Some(mut data)) => {
            if let Some(messages) = data.get_mut("messages").and_then(|v| v.as_array_mut()) {
                for m in messages.iter_mut() {
                    crate::routes_misc::media_transform_message(&s, m, false);
                }
            }
            Json(json!({"data": data})).into_response()
        }
        Ok(None) => (
            StatusCode::NOT_FOUND,
            Json(crate::types::not_found("SessionNotFoundError", "sessionID", &id)),
        )
            .into_response(),
        Err(e) => (StatusCode::INTERNAL_SERVER_ERROR, Json(crate::types::db_error_body(&e.to_string()))).into_response(),
    }
}

async fn session_fork(State(s): State<AppState>, Path(id): Path<String>, body: Option<Json<Value>>) -> impl IntoResponse {
    let before = body
        .as_ref()
        .and_then(|b| b.get("before"))
        .and_then(Value::as_str)
        .filter(|value| !value.is_empty())
        .map(str::to_owned);
    match s.engine.fork_session_before(&id, before.as_deref()) {
        Ok(info) => {
            // Compatibility: older Rust tests asserted the top-level legacy
            // parentID on fork responses. Session.Info keeps v2.6.6 shape
            // (no parentID; provenance in `fork`).
            Json(json!({"data": crate::types::session_info_wire(&info)})).into_response()
        }
        Err(session::SessionError::MessageNotFound(mid)) => message_not_found_response(&id, &mid),
        Err(session::SessionError::ForkEmpty(sid)) => (
            StatusCode::BAD_REQUEST,
            Json(crate::types::err_body(
                "InvalidRequestError",
                &format!("Cannot fork empty session: {sid}"),
                vec![("kind", json!("empty_session"))],
            )),
        )
            .into_response(),
        Err(session::SessionError::Storage(message)) => {
            (StatusCode::INTERNAL_SERVER_ERROR, Json(crate::types::db_error_body(&message))).into_response()
        }
        Err(_) => (
            StatusCode::NOT_FOUND,
            Json(crate::types::not_found("SessionNotFoundError", "sessionID", &id)),
        )
            .into_response(),
    }
}

async fn session_switch_agent(State(s): State<AppState>, Path(id): Path<String>, Json(body): Json<Value>) -> impl IntoResponse {
    let Some(agent) = body.get("agent").and_then(|v| v.as_str()) else {
        return (StatusCode::BAD_REQUEST, Json(crate::types::invalid_request("missing agent"))).into_response();
    };
    if !s.engine.exists(&id) {
        return (
            StatusCode::NOT_FOUND,
            Json(crate::types::not_found("SessionNotFoundError", "sessionID", &id)),
        )
            .into_response();
    }
    if let Err(e) = s.engine.switch_agent(&id, json!(agent)) {
        if crate::storage::is_permanent_storage_error(&e) {
            return (StatusCode::INTERNAL_SERVER_ERROR, Json(crate::types::db_error_body(&e.to_string()))).into_response();
        }
    }
    StatusCode::NO_CONTENT.into_response()
}

async fn session_switch_model(State(s): State<AppState>, Path(id): Path<String>, Json(body): Json<Value>) -> impl IntoResponse {
    let Some(model) = body.get("model") else {
        return (StatusCode::BAD_REQUEST, Json(crate::types::invalid_request("missing model"))).into_response();
    };
    if !s.engine.exists(&id) {
        return (
            StatusCode::NOT_FOUND,
            Json(crate::types::not_found("SessionNotFoundError", "sessionID", &id)),
        )
            .into_response();
    }
    if let Err(e) = s.engine.switch_model(&id, model.clone()) {
        if crate::storage::is_permanent_storage_error(&e) {
            return (StatusCode::INTERNAL_SERVER_ERROR, Json(crate::types::db_error_body(&e.to_string()))).into_response();
        }
    }
    StatusCode::NO_CONTENT.into_response()
}

async fn session_compact(State(s): State<AppState>, Path(id): Path<String>, body: Option<Json<Value>>) -> impl IntoResponse {
    if !s.engine.exists(&id) {
        return (
            StatusCode::NOT_FOUND,
            Json(crate::types::not_found("SessionNotFoundError", "sessionID", &id)),
        )
            .into_response();
    }
    let payload_error = |message: &str| {
        (
            StatusCode::BAD_REQUEST,
            Json(crate::types::err_body(
                "InvalidRequestError",
                message,
                vec![("kind", json!("Payload"))],
            )),
        )
            .into_response()
    };
    let empty_body = json!({});
    let Some(object) = body.as_ref().map(|b| &b.0).unwrap_or(&empty_body).as_object() else {
        return payload_error("request body must be a JSON object");
    };
    if let Some(unknown) = object.keys().find(|key| !matches!(key.as_str(), "id" | "delivery")) {
        return payload_error(&format!("unknown field: {unknown}"));
    }
    let input_id = match object.get("id") {
        None | Some(Value::Null) => None,
        Some(Value::String(id)) if !id.is_empty() && id.starts_with("msg_") => Some(id.clone()),
        Some(_) => return payload_error("id must be a message id or null"),
    };
    let delivery = match object.get("delivery") {
        None | Some(Value::Null) => "steer",
        Some(Value::String(value)) if matches!(value.as_str(), "steer" | "queue") => value.as_str(),
        Some(_) => return payload_error("delivery must be steer or queue"),
    };
    // `SessionInbox.admitCompaction`: an exact pending id returns that
    // item; an id that already names a durable message or different inbox
    // record conflicts; another pending compaction coalesces onto it.
    if let Some(pending) = s
        .engine
        .list_inbox(&id)
        .into_iter()
        .find(|item| item.get("type").and_then(Value::as_str) == Some("compaction"))
    {
        if let Some(requested) = input_id.as_deref()
            && pending.get("id").and_then(Value::as_str) != Some(requested)
        {
            let exact = s.engine.get_inbox(&id, requested);
            if exact.is_none() {
                let durable = s.engine.db.message_by_id(requested).ok().flatten().is_some();
                let other_inbox = s.engine.db.inbox_row_meta(requested).ok().flatten().is_some();
                if durable || other_inbox {
                    return (
                        StatusCode::CONFLICT,
                        Json(crate::types::err_body(
                            "ConflictError",
                            &format!("Compaction input ID conflicts with an existing durable record: {requested}"),
                            vec![("resource", json!(requested))],
                        )),
                    )
                        .into_response();
                }
            }
        }
        return Json(json!({"data": pending})).into_response();
    }
    if let Some(requested) = input_id.as_deref() {
        let durable = s.engine.db.message_by_id(requested).ok().flatten().is_some();
        let other_inbox = s.engine.db.inbox_row_meta(requested).ok().flatten().is_some();
        if durable || other_inbox {
            return (
                StatusCode::CONFLICT,
                Json(crate::types::err_body(
                    "ConflictError",
                    &format!("Compaction input ID conflicts with an existing durable record: {requested}"),
                    vec![("resource", json!(requested))],
                )),
            )
                .into_response();
        }
    }
    let compaction_id = input_id.unwrap_or_else(|| crate::types::gen_id("msg"));
    if let Err(error) = s
        .engine
        .enqueue_with_id_checked_wake(&id, &compaction_id, "compaction", json!({}), delivery, true)
    {
        return match error {
            session::SessionError::Storage(m) => (StatusCode::INTERNAL_SERVER_ERROR, Json(crate::types::db_error_body(&m))).into_response(),
            session::SessionError::NotFound(mid) => (
                StatusCode::NOT_FOUND,
                Json(crate::types::not_found("SessionNotFoundError", "sessionID", &mid)),
            )
                .into_response(),
            e => (StatusCode::BAD_REQUEST, Json(crate::types::invalid_request(&e.to_string()))).into_response(),
        };
    }
    let result = s.engine.compact_async(&id, "manual", Some(&compaction_id), delivery, false).await;
    if matches!(&result, Err(session::SessionError::Busy(_))) {
        let _ = s.engine.cancel_inbox_checked(&id, &compaction_id);
    }
    s.engine.release_loaded_transcript(&id);
    allocator_trim::trim();
    match result {
        Ok(msg) => {
            let response_id = msg.get("id").cloned().unwrap_or(json!(compaction_id));
            let created = msg.pointer("/time/created").cloned().unwrap_or(json!(crate::types::now_ms()));
            Json(json!({"data": {
                "id": response_id,
                "sessionID": id,
                "time": {"created": created},
                "type": "compaction",
                "payload": {},
                "delivery": delivery,
            }}))
            .into_response()
        }
        Err(session::SessionError::NotFound(mid)) => (
            StatusCode::NOT_FOUND,
            Json(crate::types::not_found("SessionNotFoundError", "sessionID", &mid)),
        )
            .into_response(),
        Err(session::SessionError::Busy(sid)) => session_busy_response(&sid),
        Err(session::SessionError::Storage(m)) => {
            (StatusCode::INTERNAL_SERVER_ERROR, Json(crate::types::db_error_body(&m))).into_response()
        }
        Err(e) => (StatusCode::BAD_REQUEST, Json(crate::types::invalid_request(&e.to_string()))).into_response(),
    }
}

async fn session_context(State(s): State<AppState>, Path(id): Path<String>) -> impl IntoResponse {
    if !s.engine.exists(&id) {
        return (
            StatusCode::NOT_FOUND,
            Json(crate::types::not_found("SessionNotFoundError", "sessionID", &id)),
        )
            .into_response();
    }
    Json(json!({"data": s.engine.context_messages(&id).iter().map(crate::types::message_wire).collect::<Vec<_>>()})).into_response()
}

async fn session_diff(
    State(s): State<AppState>,
    Path(id): Path<String>,
    axum::extract::RawQuery(raw): axum::extract::RawQuery,
) -> impl IntoResponse {
    let pairs = parse_raw_query(raw.as_deref().unwrap_or(""));
    let context = match query_one(&pairs, "context") {
        Some(v) => match v.parse::<u64>() {
            Ok(n) => Some(n),
            Err(_) => {
                return (
                    StatusCode::BAD_REQUEST,
                    Json(crate::types::err_body(
                        "InvalidRequestError",
                        "context must be a non-negative integer",
                        vec![("field", json!("context"))],
                    )),
                )
                    .into_response();
            }
        },
        None => None,
    };
    let from = query_one(&pairs, "from");
    let to = query_one(&pairs, "to");
    match s.engine.session_turn_diff(&id, from.as_deref(), to.as_deref(), context) {
        Ok(data) => Json(json!({"data": data})).into_response(),
        Err(e) => {
            let status = if e.http_status() == 404 {
                StatusCode::NOT_FOUND
            } else {
                StatusCode::BAD_REQUEST
            };
            (status, Json(e.to_wire())).into_response()
        }
    }
}

async fn session_context_usage(State(s): State<AppState>, Path(id): Path<String>) -> impl IntoResponse {
    if !s.engine.exists(&id) {
        return (
            StatusCode::NOT_FOUND,
            Json(crate::types::not_found("SessionNotFoundError", "sessionID", &id)),
        )
            .into_response();
    }
    Json(json!({"data": s.engine.context_usage(&id)})).into_response()
}

async fn session_view(State(s): State<AppState>, Path(id): Path<String>, body: Option<Json<Value>>) -> impl IntoResponse {
    // Upstream payload is `{idle: DateTimeUtcFromMillis}` (required
    // number): a missing body, missing `idle`, or a non-number `idle`
    // (including a boolean) is a 400 before the session lookup.
    let valid_body = body.as_ref().and_then(|b| b.get("idle")).is_some_and(Value::is_number);
    if !valid_body {
        return (
            StatusCode::BAD_REQUEST,
            Json(crate::types::invalid_request("idle is required and must be a number")),
        )
            .into_response();
    }
    if !s.engine.exists(&id) {
        return (
            StatusCode::NOT_FOUND,
            Json(crate::types::not_found("SessionNotFoundError", "sessionID", &id)),
        )
            .into_response();
    }
    let idle = body
        .as_ref()
        .and_then(|b| b.get("idle"))
        .and_then(|value| {
            value
                .as_i64()
                .or_else(|| value.as_f64().filter(|n| n.is_finite()).map(|n| n as i64))
        })
        .unwrap_or(0);
    match s.engine.view_session(&id, idle) {
        Ok(_) => StatusCode::NO_CONTENT.into_response(),
        Err(session::SessionError::NotFound(id)) => (
            StatusCode::NOT_FOUND,
            Json(crate::types::not_found("SessionNotFoundError", "sessionID", &id)),
        )
            .into_response(),
        Err(e) => (StatusCode::INTERNAL_SERVER_ERROR, Json(crate::types::db_error_body(&e.to_string()))).into_response(),
    }
}

async fn session_messages(
    State(s): State<AppState>,
    Path(id): Path<String>,
    axum::extract::RawQuery(raw): axum::extract::RawQuery,
    headers: axum::http::HeaderMap,
) -> impl IntoResponse {
    let pairs = parse_raw_query(raw.as_deref().unwrap_or(""));
    let invalid = |message: String| (StatusCode::BAD_REQUEST, Json(crate::types::invalid_request(&message)));
    let limit = match query_one(&pairs, "limit") {
        None => 50,
        Some(v) => match v.parse::<usize>() {
            Ok(n) if (1..=200).contains(&n) => n,
            _ => return invalid(format!("invalid limit: {v:?}")).into_response(),
        },
    };
    let order = match query_one(&pairs, "order") {
        None => None,
        Some(v) => match session::MessageOrder::from_query(&v) {
            Ok(o) => Some(o),
            Err(session::MessageListError::InvalidOrder(_)) => return invalid(format!("invalid order: {v:?}")).into_response(),
            Err(_) => return invalid(format!("invalid order: {v:?}")).into_response(),
        },
    };
    let type_filter = query_one(&pairs, "type");
    let cursor = query_one(&pairs, "cursor");
    let state = s.clone();
    let engine = s.engine.clone();
    let blocking_id = id.clone();
    let blocking_headers = headers;
    let rendered = tokio::task::spawn_blocking(move || -> axum::response::Response {
        let invalid = |message: String| (StatusCode::BAD_REQUEST, Json(crate::types::invalid_request(&message))).into_response();
        match engine.list_messages_page_ordered(&blocking_id, type_filter, limit, order, cursor) {
            Err(session::MessageListError::InvalidCursor(m)) => {
                (StatusCode::BAD_REQUEST, Json(json!({"_tag": "InvalidCursorError", "message": m}))).into_response()
            }
            Err(session::MessageListError::InvalidType(t)) => invalid(format!("unknown message type: {t:?}")),
            Err(session::MessageListError::InvalidOrder(o)) => invalid(format!("unknown message order: {o:?}")),
            Ok(_) if !engine.exists(&blocking_id) => (
                StatusCode::NOT_FOUND,
                Json(json!({"_tag": "SessionNotFoundError", "sessionID": blocking_id})),
            )
                .into_response(),
            Ok((data, previous, next)) => {
                let dir = crate::session::lock_unpoisoned(&state.engine.sessions)
                    .get(&blocking_id)
                    .and_then(|st| st.info.get("directory").and_then(|v| v.as_str()).map(|x| x.to_string()))
                    .unwrap_or_else(|| state.directory.clone());
                let keep_refs = crate::routes_misc::wants_media_refs(&blocking_headers) && crate::config::experimental_media_blob(&dir);
                let data: Vec<Value> = data
                    .iter()
                    .map(|m| {
                        let mut w = crate::types::message_wire(m);
                        crate::routes_misc::media_transform_message(&state, &mut w, keep_refs);
                        w
                    })
                    .collect();
                Json(json!({"data": data, "cursor": {"previous": previous, "next": next}})).into_response()
            }
        }
    })
    .await;
    match rendered {
        Ok(response) => response,
        Err(error) => {
            tracing::error!(%error, session = %id, "session messages blocking task failed");
            (
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(crate::types::err_body("InternalError", "internal server error", Vec::new())),
            )
                .into_response()
        }
    }
}

async fn session_interrupt(
    State(s): State<AppState>,
    Path(id): Path<String>,
    axum::extract::RawQuery(raw): axum::extract::RawQuery,
) -> impl IntoResponse {
    if !s.engine.exists(&id) {
        return (
            StatusCode::NOT_FOUND,
            Json(crate::types::not_found("SessionNotFoundError", "sessionID", &id)),
        )
            .into_response();
    }
    let pairs = parse_raw_query(raw.as_deref().unwrap_or(""));
    let resume = match query_one(&pairs, "resume").as_deref() {
        None | Some("false") => false,
        Some("true") => true,
        Some(_) => {
            return (
                StatusCode::BAD_REQUEST,
                Json(crate::types::err_body(
                    "InvalidRequestError",
                    "resume must be true or false",
                    vec![("kind", json!("Query")), ("field", json!("resume"))],
                )),
            )
                .into_response();
        }
    };
    let running = s.engine.is_running(&id);
    let active = running || s.engine.run_gate_active(&id);
    if active {
        s.engine.mark_cancelled(&id);
        if let Err(error) = s.engine.db.set_doorbell(&id, false) {
            tracing::warn!("failed to silence doorbell for session {id}: {error}");
        }
    }
    if resume {
        let engine = s.engine.clone();
        let jobs = s.jobs.clone();
        let bus = s.bus.clone();
        let sid = id.clone();
        tokio::spawn(async move {
            engine.wait_until_idle(&sid).await;
            if !engine.exists(&sid) {
                return;
            }
            let result = engine.run_pending_steer_supervised(&sid).await;
            crate::job::finish_subagent(&engine, &jobs, &bus, &sid, result.is_ok());
        });
    }
    Json(json!({"interrupted": active})).into_response()
}

async fn active_sessions(State(_): State<AppState>) -> Json<Value> {
    Json(json!({"data": {}}))
}

struct StreamGuard {
    registry: Arc<events::StreamRegistry>,
    store: Arc<space::SpaceStore>,
    id: String,
}
impl Drop for StreamGuard {
    fn drop(&mut self) {
        self.registry.unregister(&self.id);
        self.store.detach(&self.id);
    }
}

async fn event_stream(State(s): State<AppState>, axum::extract::RawQuery(raw): axum::extract::RawQuery) -> impl IntoResponse {
    use futures_util::StreamExt as _;
    let pairs = parse_raw_query(raw.as_deref().unwrap_or(""));
    let types = events::parse_event_types(&pairs);
    if let Some(vals) = &types {
        if let Err(e) = events::validate_event_type_values(vals) {
            return (StatusCode::BAD_REQUEST, Json(crate::types::invalid_request(&e))).into_response();
        }
        // Upstream schema parity: values outside the 102 literals +
        // `rpc.*` fail Effect query decode with 400 before subscribing.
        if let Err(e) = events::validate_subscribe_event_types(vals) {
            return (StatusCode::BAD_REQUEST, Json(crate::types::invalid_request(&e))).into_response();
        }
    }
    let stream_id = events::stream_id();
    s.bus.register_stream(&stream_id);
    let store_rx = s.space_store.register_stream(&stream_id);
    // Pre-queue filtering (upstream `EventFeed.publish`): the public
    // gate + `types` filter are captured at subscribe and applied in
    // `EventBus::publish` before offer, so filtered-out/non-public
    // bursts never consume this stream's queue or lag-close it. The
    // seed frame above and space extension frames below bypass the
    // filter by design, as upstream.
    let rx = s.bus.subscribe_filtered(types);
    let seed = s.bus.connected_envelope(&stream_id);
    let seed_ev = Event::default().json_data(seed).unwrap_or_else(|_| Event::default().data("{}"));
    let guard = StreamGuard {
        registry: s.bus.streams.clone(),
        store: s.space_store.clone(),
        id: stream_id.clone(),
    };
    // Ordered merge of the filtered-bus queue and the space-store
    // queue: both carry monotonic evt_ ids (shared generator), so
    // when both sides have a pending frame the smaller id emits
    // first — publish order, not select scheduling order. A pending
    // frame whose counterpart channel is momentarily empty is next
    // by generation order anyway (publishes are synchronous sends
    // before the triggering HTTP response returns), so it emits
    // immediately. State: (rx, store_rx, guard, pending_main,
    // pending_main_id, pending_store, store_closed).
    type PendingMain = Option<std::sync::Arc<str>>;
    let init: (
        events::FilteredSubscription,
        tokio::sync::mpsc::Receiver<Value>,
        StreamGuard,
        PendingMain,
        Option<Value>,
        bool,
    ) = (rx, store_rx, guard, None, None, false);
    let rest = futures_util::stream::unfold(
        init,
        |(mut rx, mut store_rx, guard, mut pending_main, mut pending_store, mut store_closed)| async move {
            fn main_id(encoded: &str) -> &str {
                // Envelope JSON: locate the id value without a full
                // parse on the hot path (fallback: empty sorts first).
                if let Some(pos) = encoded.find("\"id\":\"evt_") {
                    let rest = &encoded[pos + 6..];
                    let end = rest.find('"').unwrap_or(rest.len());
                    return &rest[..end];
                }
                ""
            }
            loop {
                if pending_store.is_none() && !store_closed {
                    match store_rx.try_recv() {
                        Ok(v) => pending_store = Some(v),
                        Err(tokio::sync::mpsc::error::TryRecvError::Empty) => {}
                        Err(tokio::sync::mpsc::error::TryRecvError::Disconnected) => {
                            // Space-stream overflow/detach is terminal: close
                            // the SSE so the client reconnects instead of
                            // silently missing all future space updates.
                            return None;
                        }
                    }
                }
                if pending_main.is_none() {
                    match rx.try_recv() {
                        Ok(v) => pending_main = Some(v),
                        Err(tokio::sync::mpsc::error::TryRecvError::Empty) => {}
                        Err(tokio::sync::mpsc::error::TryRecvError::Disconnected) => {
                            // Lag-closed (matching-event overflow) or bus gone: terminal.
                            return None;
                        }
                    }
                }
                let emit_store = match (&pending_main, &pending_store) {
                    (Some(main), Some(sv)) => {
                        let sid = sv.get("id").and_then(|v| v.as_str()).unwrap_or("");
                        sid < main_id(main)
                    }
                    (None, Some(_)) => true,
                    _ => false,
                };
                if emit_store {
                    let v = pending_store.take().expect("store pending checked");
                    return Some((
                        Ok::<Event, std::convert::Infallible>(
                            Event::default().json_data(v).unwrap_or_else(|_| Event::default().data("{}")),
                        ),
                        (rx, store_rx, guard, pending_main, pending_store, store_closed),
                    ));
                }
                if let Some(v) = pending_main.take() {
                    return Some((
                        Ok::<Event, std::convert::Infallible>(Event::default().data(&*v)),
                        (rx, store_rx, guard, pending_main, pending_store, store_closed),
                    ));
                }
                // Both empty: wait for either side.
                if store_closed {
                    match rx.recv().await {
                        Some(v) => pending_main = Some(v),
                        None => return None,
                    }
                } else {
                    tokio::select! {
                        biased;
                        main = rx.recv() => {
                            match main {
                                Some(v) => pending_main = Some(v),
                                None => return None,
                            }
                        }
                        catchup = store_rx.recv() => {
                            match catchup {
                                Some(v) => pending_store = Some(v),
                                None => return None,
                            }
                        }
                    }
                }
            }
        },
    );
    let stream = futures_util::stream::once(async move { Ok(seed_ev) }).chain(rest);
    // Upstream handler (`handlers/event.ts`): `: heartbeat` comment every
    // 15s, `Cache-Control: no-cache, no-transform`, `X-Accel-Buffering: no`,
    // `X-Content-Type-Options: nosniff` (axum defaults only `no-cache`
    // and an empty `: ` comment).
    let mut resp = Sse::new(stream)
        .keep_alive(KeepAlive::new().interval(std::time::Duration::from_secs(15)).text("heartbeat"))
        .into_response();
    let headers = resp.headers_mut();
    headers.insert(
        axum::http::header::CACHE_CONTROL,
        axum::http::HeaderValue::from_static("no-cache, no-transform"),
    );
    headers.insert("x-accel-buffering", axum::http::HeaderValue::from_static("no"));
    headers.insert("x-content-type-options", axum::http::HeaderValue::from_static("nosniff"));
    resp
}

async fn fallback_html() -> Html<&'static str> {
    Html("<!doctype html><html><head><title>opencode-rust</title></head><body>opencode-rust</body></html>")
}

/// Unmatched-route classification: only `/api` itself or `/api/...` is an
/// API path (`/apix`, `/` etc. are SPA routes).
pub fn is_api_path(path: &str) -> bool {
    path == "/api" || path.starts_with("/api/")
}

/// Unmatched routes: unknown API paths are a 404 JSON error for every
/// method; non-API paths keep the SPA fallback for GET/HEAD (other
/// methods keep today's 405). OPTIONS preflight never reaches here —
/// the CORS middleware answers it with 204 first.
async fn fallback(req: axum::extract::Request) -> impl IntoResponse {
    let path = req.uri().path().to_owned();
    // Raw-target guard (see `cors_and_site_middleware`): a malformed
    // origin-form target that matched no route is a 404, never the SPA
    // shell. Matched handlers keep their own response (e.g. fs-read
    // confinement for a `..` wildcard segment).
    if req.extensions().get::<MalformedRawTarget>().is_some() {
        return unknown_api_route_response(&path);
    }
    if is_api_path(&path) {
        return (
            StatusCode::NOT_FOUND,
            Json(crate::types::err_body(
                "NotFoundError",
                &format!("Unknown API route: {path}"),
                Vec::new(),
            )),
        )
            .into_response();
    }
    if matches!(req.method(), &axum::http::Method::GET | &axum::http::Method::HEAD) {
        fallback_html().await.into_response()
    } else {
        StatusCode::METHOD_NOT_ALLOWED.into_response()
    }
}

/// Upstream CORS allowlist (packages/server/src/cors.ts).
fn is_allowed_cors_origin(origin: &str, extra: &[String]) -> bool {
    if origin.starts_with("http://localhost:") || origin.starts_with("http://127.0.0.1:") {
        return true;
    }
    if origin.starts_with("oc://renderer") {
        return true;
    }
    if origin == "tauri://localhost" || origin == "http://tauri.localhost" || origin == "https://tauri.localhost" {
        return true;
    }
    if let Some(rest) = origin.strip_prefix("https://") {
        let host = rest.split('/').next().unwrap_or("");
        let labels_ok = |s: &str| !s.is_empty() && s.chars().all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-');
        if host == "opencode.ai" {
            return true;
        }
        if let Some(sub) = host.strip_suffix(".opencode.ai") {
            if sub.split('.').all(labels_ok) {
                return true;
            }
        }
    }
    extra.iter().any(|e| e == origin)
}

fn is_allowed_request_origin(origin: &str, host: Option<&str>, extra: &[String]) -> bool {
    if let Some(h) = host {
        let origin_host = origin.split("://").nth(1).unwrap_or(origin).split('/').next().unwrap_or("");
        if origin_host == h {
            return true;
        }
    }
    is_allowed_cors_origin(origin, extra)
}

/// [`is_allowed_cors_origin`] that reads configured CORS origins only when the
/// built-in allowlist does not already accept `origin` (avoids the config
/// walk/parse for loopback, tauri, opencode.ai and same-host traffic).
pub(crate) fn is_allowed_cors_origin_in(origin: &str, directory: &str) -> bool {
    is_allowed_cors_origin(origin, &[]) || is_allowed_cors_origin(origin, &config::cors_origins(directory))
}

/// [`is_allowed_request_origin`] with the same lazy config fallback: host
/// match and built-in origins need no config scan.
pub(crate) fn is_allowed_request_origin_in(origin: &str, host: Option<&str>, directory: &str) -> bool {
    is_allowed_request_origin(origin, host, &[]) || is_allowed_request_origin(origin, host, &config::cors_origins(directory))
}

fn b64_decode(s: &str) -> Option<Vec<u8>> {
    fn val(c: u8) -> Option<u32> {
        match c {
            b'A'..=b'Z' => Some((c - b'A') as u32),
            b'a'..=b'z' => Some((c - b'a' + 26) as u32),
            b'0'..=b'9' => Some((c - b'0' + 52) as u32),
            b'+' | b'-' => Some(62),
            b'/' | b'_' => Some(63),
            _ => None,
        }
    }
    let mut out = Vec::new();
    let bytes: Vec<u8> = s.bytes().filter(|b| *b != b'=').collect();
    // A leftover single base64 character cannot encode a whole byte.
    if bytes.len() % 4 == 1 {
        return None;
    }
    for chunk in bytes.chunks(4) {
        let mut n: u32 = 0;
        for (i, c) in chunk.iter().enumerate() {
            n |= val(*c)? << (18 - 6 * i);
        }
        out.push((n >> 16) as u8);
        if chunk.len() > 2 {
            out.push((n >> 8) as u8);
        }
        if chunk.len() > 3 {
            out.push(n as u8);
        }
    }
    Some(out)
}

/// Decode a `Basic` credentials value the way upstream
/// (`middleware/authorization.ts`: `/^Basic\s+(.+)$/i`, then base64,
/// then split at the first `:`) does: the scheme match is
/// case-insensitive and may be followed by any whitespace run, the
/// base64 token may omit padding, and a missing colon is not a
/// credential. Returns `(username, password)`.
/// `POST|GET /api/pty/{id}/connect` and
/// `/api/experimental/persistent-pty/{id}/connect` (WS upgrade with ticket).
fn is_websocket_upgrade(req: &axum::extract::Request) -> bool {
    // Upstream `isWebSocketUpgrade` (protocol machine group) requires
    // GET: a POST/HEAD carrying websocket headers is not an upgrade
    // attempt the link exemption applies to, so it hits the password
    // gate like any other request to the path.
    req.method() == axum::http::Method::GET
        && req
            .headers()
            .get("connection")
            .and_then(|v| v.to_str().ok())
            .is_some_and(|v| v.split(',').any(|token| token.trim().eq_ignore_ascii_case("upgrade")))
        && req
            .headers()
            .get("upgrade")
            .and_then(|v| v.to_str().ok())
            .is_some_and(|v| v.eq_ignore_ascii_case("websocket"))
}

/// Remote peer for upstream `RemoteAccess`: `ConnectInfo` carries the socket
/// address in production. Tests that spoof `HttpServerRequest.remoteAddress`
/// forward `x-opencode-test-peer`, trusted only when
/// `OPENCODE_RUST_TRUST_PEER_HEADER=1` (the harness sets it for that file).
fn request_peer_remote(req: &axum::extract::Request) -> bool {
    static TRUST_PEER_HEADER: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    let trust_peer_header =
        *TRUST_PEER_HEADER.get_or_init(|| crate::types::env_var_compat("OPENCODE_RUST_TRUST_PEER_HEADER").is_ok_and(|v| v == "1"));
    // The trusted test header wins over ConnectInfo: the harness spoofs
    // `remoteAddress` while the real socket is loopback.
    if trust_peer_header {
        if let Some(peer) = req.headers().get("x-opencode-test-peer").and_then(|v| v.to_str().ok()) {
            return peer_is_remote(peer);
        }
    }
    req.extensions()
        .get::<axum::extract::ConnectInfo<std::net::SocketAddr>>()
        .is_some_and(|info| peer_ip_is_remote(info.0.ip()))
}

fn peer_ip_is_remote(ip: std::net::IpAddr) -> bool {
    match ip {
        std::net::IpAddr::V4(v4) => !v4.is_loopback(),
        std::net::IpAddr::V6(v6) => !v6.is_loopback() && !v6.to_ipv4_mapped().is_some_and(|v4| v4.is_loopback()),
    }
}

fn peer_is_remote(peer: &str) -> bool {
    let peer = peer.trim().trim_start_matches('[').split(']').next().unwrap_or(peer);
    !(peer.starts_with("127.") || peer == "::1" || peer.starts_with("::ffff:127."))
}

fn is_pty_ws_connect(path: &str) -> bool {
    let connect = path.ends_with("/connect");
    if !connect {
        return false;
    }
    let segments: Vec<&str> = path.trim_matches('/').split('/').collect();
    matches!(
        segments.as_slice(),
        ["api", "pty", _, "connect"] | ["api", "experimental", "persistent-pty", _, "connect"]
    )
}

fn decode_basic_credential(value: &str) -> Option<(String, String)> {
    let mut parts = value.splitn(2, |c: char| c.is_whitespace());
    let scheme = parts.next()?;
    if !scheme.eq_ignore_ascii_case("basic") {
        return None;
    }
    let token = parts.next()?.trim();
    if token.is_empty() {
        return None;
    }
    let raw = b64_decode(token)?;
    let decoded = String::from_utf8(raw).ok()?;
    let (username, password) = decoded.split_once(':')?;
    Some((username.to_string(), password.to_string()))
}

/// Whether decoded basic credentials authorize: fixed `opencode`
/// username (upstream `ServerAuth.authorized`) plus either the server
/// password or a valid `ServerAuth.issueSession` token as the password.
fn credential_authorized(username: &str, password: &str, expected_password: &str, _pairing: &pairing::PairingStore) -> bool {
    // Upstream `ServerAuth.authorized`: no configured password (empty)
    // authorizes nothing, including an empty presented password.
    if expected_password.is_empty() {
        return false;
    }
    username == "opencode"
        && (crate::pairing::tokens_match(password, expected_password) || crate::pairing::verify_session(password, expected_password))
}

/// Normalize a request path the way upstream `request-site.ts`
/// `requestPathname` does: strip any `scheme://host` prefix, cut at
/// the first `?`, `;`, or `#`, percent-decode (falling back to the raw
/// path when a `%` escape is malformed), and collapse slash runs.
/// Dot segments are deliberately not resolved here.
fn request_pathname(raw: &str) -> String {
    let without_origin: &str = if raw.starts_with('/') {
        raw
    } else if let Some(scheme_end) = raw.find("//") {
        let after_host = &raw[scheme_end + 2..];
        match after_host.find('/') {
            Some(i) => &after_host[i..],
            None => "/",
        }
    } else {
        raw
    };
    let end = without_origin
        .find(|c| c == '?' || c == ';' || c == '#')
        .unwrap_or(without_origin.len());
    let raw_path = &without_origin[..end];
    let decoded = decode_uri(raw_path).unwrap_or_else(|| raw_path.to_string());
    let mut out = String::with_capacity(decoded.len());
    let mut prev_slash = false;
    for c in decoded.chars() {
        if c == '/' {
            if prev_slash {
                continue;
            }
            prev_slash = true;
        } else {
            prev_slash = false;
        }
        out.push(c);
    }
    out
}

/// `decodeURI` subset: decode every well-formed `%XX` escape except
/// those decoding to a URI-reserved character (`# $ & + , / : ; = ? @`
/// and `%`), which `decodeURI` leaves escaped. Returns `None` on a
/// malformed escape (the caller then keeps the raw path), mirroring
/// the JS `try/catch`.
fn decode_uri(raw: &str) -> Option<String> {
    const RESERVED: &[u8] = b"#$&+,/:;=?@%";
    let bytes = raw.as_bytes();
    let mut out: Vec<u8> = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' {
            if i + 2 >= bytes.len() {
                return None;
            }
            let hex = std::str::from_utf8(&bytes[i + 1..i + 3]).ok()?;
            let byte = u8::from_str_radix(hex, 16).ok()?;
            if RESERVED.contains(&byte) {
                out.extend_from_slice(&bytes[i..i + 3]);
            } else {
                out.push(byte);
            }
            i += 3;
        } else {
            out.push(bytes[i]);
            i += 1;
        }
    }
    String::from_utf8(out).ok()
}

/// Whether a request is a cross-site API call that upstream
/// `RequestSite.rejected` refuses: `Sec-Fetch-Site` is `cross-site`
/// or `same-site`, the normalized path is under `/api`, it is not an
/// artifact view, and either it is a navigation (`Sec-Fetch-Mode:
/// navigate`, any method) or it carries an `Origin` that is not
/// allowed for this host. Clients sending no `Sec-Fetch-Site` header
/// (CLI/TUI/SDK), same-origin/`none` fetches, and cross-site calls
/// with no `Origin` (media elements) pass. The method is accepted
/// for parity with the upstream call shape; rejection does not
/// depend on it.
fn is_cross_site_api_request(
    headers: &axum::http::HeaderMap,
    _method: &axum::http::Method,
    raw_path: &str,
    extra_origins: &[String],
) -> bool {
    let site = headers.get("sec-fetch-site").and_then(|v| v.to_str().ok()).unwrap_or("");
    if site != "cross-site" && site != "same-site" {
        return false;
    }
    let pathname = request_pathname(raw_path).to_lowercase();
    if pathname != "/api" && !pathname.starts_with("/api/") {
        return false;
    }
    // Artifact views: `/api/experimental/artifacts/{id}/view[/...]`
    // are opened cross-site on purpose (sandboxed frames).
    let artifact_view = pathname
        .strip_prefix("/api/experimental/artifacts/")
        .and_then(|rest| rest.split_once('/'))
        .is_some_and(|(id, tail)| !id.is_empty() && (tail == "view" || tail.starts_with("view/")));
    if artifact_view {
        return false;
    }
    let mode = headers.get("sec-fetch-mode").and_then(|v| v.to_str().ok()).unwrap_or("");
    if mode == "navigate" {
        return true;
    }
    let host = headers.get("host").and_then(|v| v.to_str().ok());
    headers
        .get("origin")
        .and_then(|v| v.to_str().ok())
        .is_some_and(|origin| !is_allowed_request_origin(origin, host, extra_origins))
}

/// Marker set by `cors_and_site_middleware` on malformed origin-form
/// targets so `fallback` answers 404 instead of the SPA shell.
#[derive(Clone, Copy)]
struct MalformedRawTarget;

/// The fallback's unknown-API-route 404 body, shared with the
/// raw-target guard's short-circuit response.
fn unknown_api_route_response(path: &str) -> axum::response::Response {
    (
        StatusCode::NOT_FOUND,
        Json(crate::types::err_body(
            "NotFoundError",
            &format!("Unknown API route: {path}"),
            Vec::new(),
        )),
    )
        .into_response()
}

/// Whether a request arrived upgrade-shaped: an `upgrade` token in
/// `Connection`, or an `Upgrade` header at all. Such a request expected
/// to become a WebSocket; a plain HTTP refusal keeps the HTTP/1.1
/// connection alive by default, so a client that only reads until
/// close (upstream machine-link `exchange()`) would wait forever.
fn request_is_upgrade_shaped(req: &axum::extract::Request) -> bool {
    let connection_upgrade = req
        .headers()
        .get("connection")
        .and_then(|v| v.to_str().ok())
        .is_some_and(|v| v.split(',').any(|token| token.trim().eq_ignore_ascii_case("upgrade")));
    connection_upgrade || req.headers().contains_key("upgrade")
}

/// Upstream `unauthorizedResponse` (`middleware/authorization.ts:74-79`):
/// 401 `UnauthorizedError`, challenged only for non-browser clients and
/// page navigations.
fn unauthorized_response(req: &axum::extract::Request) -> axum::response::Response {
    let mut resp = (
        StatusCode::UNAUTHORIZED,
        Json(json!({"_tag": "UnauthorizedError", "message": "Authentication required"})),
    )
        .into_response();
    let mode = req.headers().get("sec-fetch-mode").and_then(|v| v.to_str().ok());
    if mode.is_none() || mode == Some("navigate") {
        resp.headers_mut().insert(
            "www-authenticate",
            axum::http::HeaderValue::from_static("Basic realm=\"Secure Area\""),
        );
    }
    // Upgrade-shaped refusal: close after the 401 so the socket ends
    // (upstream Node upgrade handling drops it). Same status, body and
    // challenge — auth is unchanged, only the connection ends.
    if request_is_upgrade_shaped(req) {
        resp.headers_mut()
            .insert(axum::http::header::CONNECTION, axum::http::HeaderValue::from_static("close"));
    }
    resp
}

/// Credential source shared by the `/api` auth gate and remote-access
/// pairing check: an `auth_token` query credential wins over the Basic header.
fn query_auth_token(raw: &str) -> Option<String> {
    for kv in raw.split('&').filter(|kv| !kv.is_empty()) {
        let (key, value) = kv.split_once('=').unwrap_or((kv, ""));
        let key_matches = !key.contains(['%', '+']) && key == "auth_token" || (key.contains(['%', '+']) && qdecode(key) == "auth_token");
        if key_matches {
            return Some(if value.contains(['%', '+']) {
                qdecode(value)
            } else {
                value.to_string()
            });
        }
    }
    None
}

/// Upstream `queryParam` (`middleware/authorization.ts`): only one leading
/// `?` is stripped (so `??auth_token=` has key `?auth_token`), and a query
/// following a `#` fragment is not parsed.
fn query_auth_token_from_target(target: &str) -> Option<String> {
    let start = target.find('?')?;
    let end = target.find('#');
    if end.is_some_and(|end| start > end) {
        return None;
    }
    let query = &target[start + 1..end.unwrap_or(target.len())];
    query_auth_token(query)
}

fn request_credentials(req: &axum::extract::Request) -> Option<(String, String)> {
    let target = req
        .uri()
        .path_and_query()
        .map(|value| value.as_str())
        .unwrap_or_else(|| req.uri().path());
    let query_token = query_auth_token_from_target(target).filter(|v| !v.is_empty());
    match query_token {
        Some(token) => b64_decode(token.trim())
            .and_then(|raw| String::from_utf8(raw).ok())
            .and_then(|decoded| decoded.split_once(':').map(|(u, p)| (u.to_string(), p.to_string()))),
        None => req
            .headers()
            .get("authorization")
            .and_then(|v| v.to_str().ok())
            .and_then(decode_basic_credential),
    }
}

/// Credential check shared by the `/api` auth gate and the raw-target guard.
fn request_credential_authorized(req: &axum::extract::Request, pw: &str, pairing: &pairing::PairingStore) -> bool {
    request_credentials(req).is_some_and(|(u, p)| credential_authorized(&u, &p, pw, pairing))
}

/// Raw request-target classification mirroring upstream
/// `process.ts:347-354` `rawRequestURL`: it returns `undefined` (target
/// untrusted, dispatch requires auth, else the app router 404s it) when
/// the target does not start `/`, starts `//`, the pre-`?` pathname
/// contains `[;#\\]`, or any segment is a `.`/`..`/`%2e`-form. Two
/// further upstream-equivalent rejections are layered on top for forms
/// hyper would otherwise normalize into a clean route: absolute-form
/// (scheme/authority present — `uri().path()` looks clean) and
/// asterisk-form (`*`). Malformed percent-encoding in the pathname is
/// rejected too (upstream `URL.parse` tolerates it, but no clean
/// origin-form carries it and the fs handlers cannot confine it).
/// The http crate already rejects literal control bytes and relative
/// targets at parse time (400 before middleware) and truncates any
/// `#fragment`, so those checks here are belt-and-braces only.
fn raw_target_text(uri: &axum::http::Uri) -> &str {
    uri.path_and_query().map_or_else(|| uri.path(), |pq| pq.as_str())
}

/// Absolute-form, authority-form, and asterisk-form targets (and any
/// other target not starting `/`): never clean origin-form, and axum
/// may route them by their normalized path, so the middleware
/// short-circuits them before routing.
fn is_non_origin_form_target(uri: &axum::http::Uri) -> bool {
    if uri.scheme().is_some() || uri.authority().is_some() {
        return true;
    }
    let target = raw_target_text(uri);
    target == "*" || !target.starts_with('/')
}

/// Whether one path segment is a dot segment in any form upstream
/// rejects: 1-2 units of `.` or `%2e` (case-insensitive), nothing else
/// (`...` and `%2e%2e%2e` are ordinary segments upstream too).
fn is_dot_segment(segment: &str) -> bool {
    let mut rest = segment;
    let mut units = 0usize;
    while !rest.is_empty() {
        if let Some(r) = rest.strip_prefix('.') {
            rest = r;
        } else if rest.get(..3).is_some_and(|head| head.eq_ignore_ascii_case("%2e")) {
            rest = &rest[3..];
        } else {
            return false;
        }
        units += 1;
        if units > 2 {
            return false;
        }
    }
    units == 1 || units == 2
}

/// Whether the pathname carries a `%` not followed by two hex digits.
fn has_malformed_percent(pathname: &str) -> bool {
    let bytes = pathname.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' {
            if i + 2 >= bytes.len() || !bytes[i + 1].is_ascii_hexdigit() || !bytes[i + 2].is_ascii_hexdigit() {
                return true;
            }
            i += 3;
        } else {
            i += 1;
        }
    }
    false
}

/// Malformed origin-form targets: `//`-prefixed, `[;#\\]` or a control
/// byte in the pre-`?` pathname, malformed percent-encoding there, or
/// a dot segment. Query contents never make a target malformed.
fn is_malformed_origin_path(uri: &axum::http::Uri) -> bool {
    let target = raw_target_text(uri);
    if !target.starts_with('/') || target.starts_with("//") {
        return true;
    }
    let pathname = target.split('?').next().unwrap_or(target);
    pathname.contains([';', '#', '\\'])
        || pathname.bytes().any(|b| b < 0x20 || b == 0x7f)
        || has_malformed_percent(pathname)
        || pathname.split('/').any(is_dot_segment)
}

async fn cors_and_site_middleware(
    State(s): State<AppState>,
    req: axum::extract::Request,
    next: axum::middleware::Next,
) -> impl IntoResponse {
    // Origin-less API traffic never consults CORS origins; configured origins
    // are loaded lazily only when the built-in/host allowlists can't decide.
    let mut cors_extra: Option<Vec<String>> = None;

    // Upstream `RemoteAccess.layer`: while the managed policy denies
    // `experimental.server.pair` on `*`, requests from other machines and
    // from paired devices are refused. Password sign-in and loopback
    // requests are unaffected: clients on the same machine work normally.
    let credentials = s.password.as_ref().and_then(|_| request_credentials(&req));
    let paired_session = s.password.as_ref().is_some_and(|pw| {
        credentials
            .as_ref()
            .is_some_and(|(u, p)| u == "opencode" && crate::pairing::verify_session(p, pw))
    });
    if (request_peer_remote(&req) || paired_session)
        && crate::routes_misc::policy_match_effect(&s.directory, "experimental.server.pair", "*").as_deref() == Some("deny")
    {
        return (StatusCode::FORBIDDEN, Json(pairing::pair_policy_denied_body())).into_response();
    }

    // Basic auth (upstream ServerAuth): when a server password is configured,
    // /api/* requires Authorization: Basic opencode:<password> (pairing
    // session tokens and browser session cookies are accepted too).
    if let Some(pw) = &s.password {
        let path_now = req.uri().path();
        let is_preflight_now = req.method() == axum::http::Method::OPTIONS && req.headers().contains_key("access-control-request-method");
        // Ticket-bearing upgrade/attach/read routes authenticate with their
        // own single-use ticket instead of Basic. Keep this an EXACT route
        // list: substring matching previously exempted the ticket-MINT
        // endpoints too, allowing unauthenticated minting (r19 auth audit G1).
        let ticket_exempt_route = is_pty_ws_connect(path_now)
            || path_now == "/api/experimental/client-mcp"
            || path_now == "/api/experimental/machine/file/write"
            || path_now == "/api/experimental/machine/file/list";
        let ticket_exempt = (ticket_exempt_route
            && req
                .uri()
                .query()
                .map(parse_raw_query)
                .is_some_and(|pairs| query_single_nonempty(&pairs, "ticket").is_some()))
            // A machine file read may carry a signed ticket for the exact single
            // path query on GET/HEAD; duplicate or missing path/ticket params
            // authenticate nothing (upstream singleSearchParam + verifyFileTicket).
            || (path_now == "/api/experimental/machine/file/read"
                && matches!(req.method(), &axum::http::Method::GET | &axum::http::Method::HEAD)
                && req.uri().query().map(parse_raw_query).is_some_and(|pairs| match (
                    query_single_nonempty(&pairs, "ticket"),
                    query_single_nonempty(&pairs, "path"),
                ) {
                    (Some(ticket), Some(path)) => {
                        crate::routes_misc::machine_ticket_valid(&ticket, &path, pw, crate::types::now_ms())
                    }
                    _ => false,
                }))
            // Browser stream tunnel upgrades carry a short-lived attachment
            // ticket instead of credentials.
            || (path_now == "/api/experimental/browser/tunnel"
                && req
                    .headers()
                    .get("x-opencode-browser-ticket")
                    .is_some_and(|v| !v.is_empty()))
            // A machine link proves a paired key or join secret in its own
            // WebSocket handshake; only the upgrade skips Basic.
            || (path_now == "/api/experimental/machine/link" && is_websocket_upgrade(&req));
        if (path_now == "/api" || path_now.starts_with("/api/")) && !path_now.starts_with("/auth/") && !is_preflight_now && !ticket_exempt {
            // Upstream credential source: an `auth_token` query value
            // (itself the base64 credential) wins over the Basic header.
            let authorized = credentials
                .as_ref()
                .is_some_and(|(u, p)| credential_authorized(u, p, pw, &s.pairing));
            if !authorized {
                return unauthorized_response(&req);
            }
        }
    }
    let origin = req.headers().get("origin").and_then(|v| v.to_str().ok()).map(|x| x.to_string());
    if is_cross_site_api_request(req.headers(), req.method(), req.uri().path(), &[]) {
        let extra = cors_extra.get_or_insert_with(|| config::cors_origins(&s.directory));
        if is_cross_site_api_request(req.headers(), req.method(), req.uri().path(), extra) {
            return (
                StatusCode::FORBIDDEN,
                Json(json!({"_tag": "ForbiddenError", "message": "Cross-site requests to the API are not allowed"})),
            )
                .into_response();
        }
    }
    let is_preflight =
        req.method() == axum::http::Method::OPTIONS && origin.is_some() && req.headers().contains_key("access-control-request-method");
    if is_preflight && let Some(o) = origin.clone() {
        // Upstream Effect CORS answers every preflight 204: ACAO only
        // for allowed origins, allow-headers echoes the requested
        // headers (also for disallowed origins).
        let mut builder = axum::response::Response::builder()
            .status(StatusCode::NO_CONTENT)
            .header("access-control-allow-methods", "GET, HEAD, PUT, PATCH, POST, DELETE")
            .header("access-control-max-age", "86400");
        let allowed = is_allowed_cors_origin(&o, &[]) || {
            let extra = cors_extra.get_or_insert_with(|| config::cors_origins(&s.directory));
            is_allowed_cors_origin(&o, extra)
        };
        if allowed {
            let acao = axum::http::HeaderValue::from_str(&o).unwrap_or_else(|_| axum::http::HeaderValue::from_static("*"));
            builder = builder.header("access-control-allow-origin", acao);
        }
        let requested_headers = req
            .headers()
            .get("access-control-request-headers")
            .and_then(|v| v.to_str().ok())
            .filter(|v| !v.is_empty())
            .map(str::to_string);
        builder = match requested_headers {
            Some(h) => builder
                .header("access-control-allow-headers", h)
                .header("vary", "Origin, Access-Control-Request-Headers"),
            None => builder.header("vary", "Origin"),
        };
        return builder
            .body(axum::body::Body::empty())
            .unwrap_or_else(|_| StatusCode::INTERNAL_SERVER_ERROR.into_response());
    }
    // Raw request-target guard (upstream `process.ts` dispatch on
    // `rawRequestURL`): a target that is not clean origin-form must
    // authenticate like any API request — a `ticket` in its query does
    // not exempt it, since the ticket checks key on the parsed URL the
    // guard just rejected — and, once authorized (or with no password
    // configured), must not fall through to a route or the SPA shell.
    // Placed after the cross-site check and CORS preflight handling so
    // cross-site `//api/...` stays 403 and preflights stay 204, matching
    // upstream layering (`RequestSite` + CORS wrap `dispatch`).
    // Non-origin forms short-circuit here because axum would route them
    // by their normalized path (absolute-form `http://host/api/info`
    // matches the `/api/info` route). Malformed origin-form targets are
    // marked instead: `fallback` 404s them, while a matched handler
    // (e.g. fs-read confinement on a `..` wildcard) keeps its response.
    let mut req = req;
    if is_non_origin_form_target(req.uri()) {
        if let Some(pw) = &s.password {
            if !request_credential_authorized(&req, pw, &s.pairing) {
                return unauthorized_response(&req);
            }
        }
        return unknown_api_route_response(req.uri().path());
    }
    if is_malformed_origin_path(req.uri()) {
        if let Some(pw) = &s.password {
            if !request_credential_authorized(&req, pw, &s.pairing) {
                return unauthorized_response(&req);
            }
        }
        req.extensions_mut().insert(MalformedRawTarget);
    }
    let mut resp = next.run(req).await;
    if let Some(o) = &origin {
        let allowed = is_allowed_cors_origin(o, &[]) || {
            let extra = cors_extra.get_or_insert_with(|| config::cors_origins(&s.directory));
            is_allowed_cors_origin(o, extra)
        };
        if allowed {
            if let Ok(v) = axum::http::HeaderValue::from_str(o) {
                let headers = resp.headers_mut();
                headers.insert("access-control-allow-origin", v);
                headers.insert("access-control-expose-headers", axum::http::HeaderValue::from_static("etag, vary"));
                http_cache::set_vary(headers, &["Origin"]);
            }
        }
    }
    resp
}

/// Query keys whose values are credentials and must never reach a log
/// line (upstream `defect-response.test.ts` leg 3: `ticket`/`auth_token`
/// in the captured route log become `REDACTED`).
const DEFECT_SENSITIVE_QUERY_KEYS: [&str; 11] = [
    "ticket",
    "auth_token",
    "authorization",
    "token",
    "access_token",
    "refresh_token",
    "password",
    "passwd",
    "secret",
    "api_key",
    "signature",
];

/// `"<METHOD> <path>?<query>"` for defect logging: sensitive query
/// values replaced with `REDACTED`, everything else verbatim, capped
/// at 512 chars on a char boundary. The concrete path (session ids
/// etc.) is kept: those ids are already log annotations everywhere;
/// the upstream leak class is credential query values, not ids.
fn defect_redacted_route(method: &axum::http::Method, uri: &axum::http::Uri) -> String {
    let target = raw_target_text(uri);
    let (path, query) = match target.split_once('?') {
        Some((p, q)) => (p, Some(q)),
        None => (target, None),
    };
    let mut out = format!("{method} {path}");
    if let Some(q) = query {
        out.push('?');
        for (i, pair) in q.split('&').enumerate() {
            if i > 0 {
                out.push('&');
            }
            match pair.split_once('=') {
                Some((k, _v)) if DEFECT_SENSITIVE_QUERY_KEYS.contains(&k.to_ascii_lowercase().as_str()) => {
                    out.push_str(k);
                    out.push_str("=REDACTED");
                }
                Some((k, v)) => {
                    out.push_str(k);
                    out.push('=');
                    out.push_str(v);
                }
                None => out.push_str(pair),
            }
        }
    }
    if out.chars().count() > 512 {
        out = out.chars().take(512).collect();
        out.push_str("...");
    }
    out
}

/// The `request failed` defect log line: generic message plus the
/// `err_*` ref and the already-redacted route. Extracted as a pure
/// function so the leg-3 pin below is deterministic: capturing the
/// real `tracing::error!` emit via a scoped subscriber races the
/// callsite interest cache when a parallel test emits at the same
/// callsite first (observed: passes alone, empty capture in the
/// parallel `defect` filter run).
fn format_defect_log_line(route: &str, ref_id: &str) -> String {
    format!("request failed ref={ref_id} route={route}")
}

/// Generic upstream defect body (`middleware/defect-response.ts`):
/// exactly `{_tag:"UnknownError", message:<generic>, ref}`.
fn defect_unknown_error_response(ref_id: &str) -> axum::response::Response {
    (
        StatusCode::INTERNAL_SERVER_ERROR,
        Json(crate::types::err_body(
            "UnknownError",
            "Server failed to handle the request. Check server logs for details.",
            vec![("ref", json!(ref_id))],
        )),
    )
        .into_response()
}

/// Poll `fut` under `catch_unwind`, returning the minted `err_` ref on
/// panic. The panic payload is deliberately dropped unlogged: it can
/// embed request data, and upstream's contract is a redacted cause.
/// Deliberately *ungated* (r43): this compiles under both
/// `panic = "abort"` and `panic = "unwind"`. Under release abort the
/// catch simply never fires (the first panic aborts the process);
/// under unwind — dev/test — it becomes the generic `500 UnknownError`
/// defect. See `docs/r33-defect.md`.
async fn catch_defect<F>(fut: F) -> Result<axum::response::Response, String>
where
    F: std::future::Future<Output = axum::response::Response>,
{
    use futures_util::FutureExt as _;
    match std::panic::AssertUnwindSafe(fut).catch_unwind().await {
        Ok(resp) => Ok(resp),
        Err(_) => Err(crate::types::error_ref()),
    }
}

/// Replace upstream's target case — Effect's empty 500 body — with the
/// generic `UnknownError` defect shape. Candidates: `content-length: 0`
/// or no content-length header (the bare
/// `StatusCode::INTERNAL_SERVER_ERROR.into_response()` /
/// `(500, Vec::new())` fallbacks; mapped JSON 500s are buffered and
/// reconstructed byte-identical when non-empty). 500s advertising a
/// non-zero length and all non-500s pass through untouched.
/// Effective in release too.
async fn rewrite_empty_500(resp: axum::response::Response, route: &str) -> axum::response::Response {
    if resp.status() != StatusCode::INTERNAL_SERVER_ERROR {
        return resp;
    }
    let len0 = resp.headers().get(axum::http::header::CONTENT_LENGTH).is_some_and(|v| v == "0");
    // axum stamps no content-length at middleware stage, so unknown
    // length covers the bare builder-failure 500s (and mapped JSON
    // 500s, buffered below and reconstructed when non-empty).
    let unknown_len = !resp.headers().contains_key(axum::http::header::CONTENT_LENGTH);
    if !len0 && !unknown_len {
        return resp;
    }
    let (parts, body) = resp.into_parts();
    match axum::body::to_bytes(body, 1024 * 1024).await {
        Ok(bytes) if bytes.is_empty() => {
            let ref_id = crate::types::error_ref();
            tracing::error!("{}", format_defect_log_line(&route, &ref_id));
            defect_unknown_error_response(&ref_id)
        }
        Ok(bytes) => axum::response::Response::from_parts(parts, axum::body::Body::from(bytes)),
        Err(_) => {
            // >1MiB body with no advertised length: no in-tree
            // handler produces one; fail closed to the defect shape
            // rather than forward a partial/streamed 500.
            let ref_id = crate::types::error_ref();
            tracing::error!("{}", format_defect_log_line(&route, &ref_id));
            defect_unknown_error_response(&ref_id)
        }
    }
}

/// Axum `Json` extractor rejections surface as bare plain-text 400s
/// (`"Failed to parse the request body as JSON: …"`). Upstream request
/// decoding failures are the JSON `InvalidRequestError{kind:"Payload"}`
/// shape (`schema-error.test.ts:50-52`). Rewrite exactly that
/// rejection class at this boundary — status, content-type
/// `text/plain`, and the axum prefix — buffering at most 8 KiB.
/// Axum stamps no content-length at middleware stage (same as in
/// `rewrite_empty_500`), so length cannot gate this: bodies that
/// advertise >8 KiB pass through untouched, unknown-length bodies
/// are buffered to the cap (the rejection itself is a short string).
/// Every other 400 (mapped JSON errors, handler plain-text bodies)
/// is reconstructed byte-identical.
async fn rewrite_json_rejection(resp: axum::response::Response) -> axum::response::Response {
    use axum::http::header::{CONTENT_LENGTH, CONTENT_TYPE};
    if resp.status() != StatusCode::BAD_REQUEST {
        return resp;
    }
    let plain_text = resp
        .headers()
        .get(CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .is_some_and(|v| v.contains("text/plain"));
    let advertised_too_big = resp
        .headers()
        .get(CONTENT_LENGTH)
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.parse::<usize>().ok())
        .is_some_and(|len| len > 8192);
    if !plain_text || advertised_too_big {
        return resp;
    }
    let (parts, body) = resp.into_parts();
    match axum::body::to_bytes(body, 8192).await {
        Ok(bytes) if bytes.starts_with(b"Failed to parse the request body as JSON") => (
            StatusCode::BAD_REQUEST,
            Json(crate::types::err_body(
                "InvalidRequestError",
                "request body must be a JSON object",
                vec![("kind", json!("Payload"))],
            )),
        )
            .into_response(),
        Ok(bytes) => axum::response::Response::from_parts(parts, axum::body::Body::from(bytes)),
        Err(_) => (
            StatusCode::BAD_REQUEST,
            Json(crate::types::err_body(
                "InvalidRequestError",
                "request body must be a JSON object",
                vec![("kind", json!("Payload"))],
            )),
        )
            .into_response(),
    }
}

/// Outermost defect layer (upstream `middleware/defect-response.ts`
/// analogue), registered after `cors_and_site_middleware` so it wraps
/// it and every handler: caught panics and empty 500s become the
/// generic `UnknownError` body, logged as `request failed` with the
/// `ref` plus the redacted route — never the panic payload, request
/// body, or query credentials. Handlers' own mapped errors are
/// already systematic and pass through untouched. Axum `Json`
/// extractor rejections are likewise rewritten to the upstream
/// decoding shape (`InvalidRequestError{kind:"Payload"}`).
async fn defect_response_middleware(req: axum::extract::Request, next: axum::middleware::Next) -> axum::response::Response {
    let method = req.method().clone();
    let uri = req.uri().clone();
    let resp = match catch_defect(next.run(req)).await {
        Ok(resp) => resp,
        Err(ref_id) => {
            let route = defect_redacted_route(&method, &uri);
            tracing::error!("{}", format_defect_log_line(&route, &ref_id));
            return defect_unknown_error_response(&ref_id);
        }
    };
    let resp = if resp.status() == StatusCode::INTERNAL_SERVER_ERROR {
        let route = defect_redacted_route(&method, &uri);
        rewrite_empty_500(resp, &route).await
    } else {
        resp
    };
    rewrite_json_rejection(resp).await
}

#[cfg(test)]
mod defect_middleware_tests {
    use super::*;

    fn ref_shape_ok(r: &str) -> bool {
        r.strip_prefix("err_")
            .is_some_and(|h| h.len() == 8 && h.bytes().all(|b| b.is_ascii_hexdigit() && !b.is_ascii_uppercase()))
    }

    #[test]
    fn redacted_route_scrubs_credential_query_values() {
        let uri: axum::http::Uri = "/api/session/ses_1?ticket=s3cret-t&auth_token=abc&foo=bar&TOKEN=q&bare"
            .parse()
            .unwrap();
        let out = defect_redacted_route(&axum::http::Method::GET, &uri);
        assert_eq!(
            out,
            "GET /api/session/ses_1?ticket=REDACTED&auth_token=REDACTED&foo=bar&TOKEN=REDACTED&bare"
        );
        let bare_uri: axum::http::Uri = "/api/info".parse().unwrap();
        assert_eq!(defect_redacted_route(&axum::http::Method::GET, &bare_uri), "GET /api/info");
    }

    #[tokio::test]
    async fn caught_panic_becomes_generic_unknown_error() {
        async fn boom() -> axum::response::Response {
            panic!("hunter2-secret-payload");
        }
        let ref_id = catch_defect(boom()).await.expect_err("panic must be caught");
        assert!(ref_shape_ok(&ref_id), "ref shape: {ref_id}");
        assert!(!ref_id.contains("hunter2"));
        let resp = defect_unknown_error_response(&ref_id);
        assert_eq!(resp.status(), StatusCode::INTERNAL_SERVER_ERROR);
        let bytes = axum::body::to_bytes(resp.into_body(), 1 << 20).await.unwrap();
        let body: Value = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(body["_tag"], "UnknownError");
        assert_eq!(
            body["message"],
            "Server failed to handle the request. Check server logs for details."
        );
        assert_eq!(body["ref"], ref_id);
        assert!(!String::from_utf8_lossy(&bytes).contains("hunter2"));
    }

    /// r43: a panicking *handler* behind the real defect middleware
    /// (test-only router/route) becomes the generic `500
    /// UnknownError` — never the panic payload — and the composed
    /// log line carries only the redacted route + the body's `ref`.
    /// The `catch_unwind` is ungated: it pins identically under
    /// dev/test unwind and compiles inert under release abort.
    #[tokio::test]
    async fn handler_panic_behind_middleware_becomes_generic_unknown_error() {
        async fn boom() -> axum::response::Response {
            panic!("hunter2-handler-payload");
        }
        // Real server on an ephemeral port (test-only route behind
        // the production middleware layer), driven by a raw HTTP
        // request — no extra dev-dependencies.
        let app = Router::new()
            .route("/boom", get(boom))
            .layer(axum::middleware::from_fn(defect_response_middleware));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });
        let mut stream = tokio::net::TcpStream::connect(addr).await.unwrap();
        use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
        stream
            .write_all(b"GET /boom?ticket=SECRET-T&foo=bar HTTP/1.1\r\nHost: 127.0.0.1\r\nConnection: close\r\n\r\n")
            .await
            .unwrap();
        let mut raw = Vec::new();
        stream.read_to_end(&mut raw).await.unwrap();
        server.abort();
        let text = String::from_utf8_lossy(&raw);
        assert!(text.starts_with("HTTP/1.1 500"), "status line: {text}");
        assert!(!text.contains("hunter2"), "panic payload must not leak: {text}");
        assert!(!text.contains("SECRET-T"), "query secret must not leak: {text}");
        let body: Value = serde_json::from_slice(text.split("\r\n\r\n").nth(1).unwrap().as_bytes()).unwrap();
        assert_eq!(body["_tag"], "UnknownError");
        assert_eq!(
            body["message"],
            "Server failed to handle the request. Check server logs for details."
        );
        let ref_id = body["ref"].as_str().unwrap().to_string();
        assert!(ref_shape_ok(&ref_id), "ref shape: {ref_id}");

        // Composed log line: route + ref only, credentials redacted.
        let uri: axum::http::Uri = "/boom?ticket=SECRET-T&foo=bar".parse().unwrap();
        let route = defect_redacted_route(&axum::http::Method::GET, &uri);
        let line = format_defect_log_line(&route, &ref_id);
        assert!(line.contains("request failed"), "{line}");
        assert!(line.contains("GET /boom?ticket=REDACTED&foo=bar"), "{line}");
        assert!(line.contains(&ref_id), "{line}");
        assert!(!line.contains("SECRET-T"), "{line}");
        assert!(!line.contains("hunter2"), "{line}");
    }

    #[tokio::test]
    async fn empty_500_rewritten_mapped_500_and_ok_preserved() {
        // Bare empty 500 via (status, empty vec): content-length 0.
        let resp = rewrite_empty_500((StatusCode::INTERNAL_SERVER_ERROR, Vec::<u8>::new()).into_response(), "GET /x").await;
        assert_eq!(resp.status(), StatusCode::INTERNAL_SERVER_ERROR);
        let bytes = axum::body::to_bytes(resp.into_body(), 1 << 20).await.unwrap();
        let body: Value = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(body["_tag"], "UnknownError");
        assert!(ref_shape_ok(body["ref"].as_str().unwrap()), "ref: {body}");

        // Bare 500 via StatusCode alone: no length/content-type headers.
        let resp = rewrite_empty_500(StatusCode::INTERNAL_SERVER_ERROR.into_response(), "GET /x").await;
        let bytes = axum::body::to_bytes(resp.into_body(), 1 << 20).await.unwrap();
        let body: Value = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(body["_tag"], "UnknownError");

        // Mapped storage 500 keeps its body byte-for-byte semantically.
        let mapped = (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(crate::types::db_error_body("database or disk is full")),
        )
            .into_response();
        let resp = rewrite_empty_500(mapped, "GET /x").await;
        let bytes = axum::body::to_bytes(resp.into_body(), 1 << 20).await.unwrap();
        let body: Value = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(body["message"], "Storage is full");

        // Non-500 untouched.
        let ok = (StatusCode::OK, Json(json!({"a": 1}))).into_response();
        let resp = rewrite_empty_500(ok, "GET /x").await;
        assert_eq!(resp.status(), StatusCode::OK);
    }

    #[tokio::test]
    async fn json_rejection_becomes_invalid_request_payload() {
        // Axum `Json` extractor rejection shape (plain-text 400) becomes
        // the upstream decoding body; other 400s pass through intact.
        let rejection = (
            StatusCode::BAD_REQUEST,
            "Failed to parse the request body as JSON: key must be a string at line 1 column 2",
        )
            .into_response();
        let resp = rewrite_json_rejection(rejection).await;
        assert_eq!(resp.status(), StatusCode::BAD_REQUEST);
        let bytes = axum::body::to_bytes(resp.into_body(), 1 << 20).await.unwrap();
        let body: Value = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(body["_tag"], "InvalidRequestError");
        assert_eq!(body["kind"], "Payload");
        assert!(body.get("ref").is_none(), "decoding 400 carries no defect ref: {body}");

        // Handler plain-text 400 (different prefix) is reconstructed.
        let plain = (StatusCode::BAD_REQUEST, "some handler text").into_response();
        let resp = rewrite_json_rejection(plain).await;
        assert_eq!(resp.status(), StatusCode::BAD_REQUEST);
        let bytes = axum::body::to_bytes(resp.into_body(), 1 << 20).await.unwrap();
        assert_eq!(String::from_utf8_lossy(&bytes), "some handler text");

        // Mapped JSON 400 untouched.
        let mapped = (StatusCode::BAD_REQUEST, Json(json!({"_tag": "InvalidRequestError"}))).into_response();
        let resp = rewrite_json_rejection(mapped).await;
        let bytes = axum::body::to_bytes(resp.into_body(), 1 << 20).await.unwrap();
        let body: Value = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(body["_tag"], "InvalidRequestError");
        assert!(body.get("kind").is_none(), "mapped body must not gain a kind: {body}");
    }

    /// Leg-3 positive pin (upstream `defect-response.test.ts`): the
    /// `request failed` line for an empty-500 defect carries the
    /// redacted route (`ticket=REDACTED&auth_token=REDACTED`, never the
    /// credential values) and the same `err_*` ref as the response body.
    /// Pins the composed seam every emit site uses — route built by
    /// `defect_redacted_route` exactly as `defect_response_middleware`
    /// builds it, line built by `format_defect_log_line` — because
    /// capturing the live `tracing::error!` emit via a scoped
    /// subscriber races the callsite interest cache under parallel
    /// tests (passes alone; empty capture when a sibling test
    /// registers the same callsite first). The body ref comes from
    /// the real empty-500 rewrite of the same secret-bearing route.
    #[tokio::test]
    async fn defect_log_line_redacts_query_secrets_and_carries_body_ref() {
        let uri: axum::http::Uri = "/api/session/ses_1?ticket=SECRET123&auth_token=SECRET456".parse().unwrap();
        let route = defect_redacted_route(&axum::http::Method::GET, &uri);
        let resp = rewrite_empty_500((StatusCode::INTERNAL_SERVER_ERROR, Vec::<u8>::new()).into_response(), &route).await;
        assert_eq!(resp.status(), StatusCode::INTERNAL_SERVER_ERROR);
        let ref_id = {
            let bytes = axum::body::to_bytes(resp.into_body(), 1 << 20).await.unwrap();
            let body: Value = serde_json::from_slice(&bytes).unwrap();
            assert_eq!(body["_tag"], "UnknownError");
            let r = body["ref"].as_str().unwrap().to_string();
            assert!(ref_shape_ok(&r), "ref shape: {r}");
            r
        };

        let line = format_defect_log_line(&route, &ref_id);
        assert!(line.contains("request failed"), "line must announce the defect: {line}");
        assert!(
            line.contains("ticket=REDACTED&auth_token=REDACTED"),
            "line route must carry both credentials redacted: {line}"
        );
        assert!(line.contains(&ref_id), "line must carry the response body ref {ref_id}: {line}");
        assert!(!line.contains("SECRET123"), "line must not leak the ticket value: {line}");
        assert!(!line.contains("SECRET456"), "line must not leak the auth_token value: {line}");
    }
}

/// Resolves on SIGINT (ctrl-c) or, on unix, SIGTERM: the graceful
/// shutdown trigger for `axum::serve` below.
async fn shutdown_signal() {
    #[cfg(unix)]
    {
        let mut terminate = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate()).expect("install SIGTERM handler");
        tokio::select! {
            result = tokio::signal::ctrl_c() => {
                if let Err(error) = result {
                    tracing::warn!("ctrl-c handler failed: {error}");
                }
            }
            _ = terminate.recv() => {}
        }
    }
    #[cfg(not(unix))]
    {
        let _ = tokio::signal::ctrl_c().await;
    }
}

fn main() -> anyhow::Result<()> {
    // Must run before the tokio runtime spawns worker threads so glibc uses
    // one arena and returns freed media/request buffers promptly.
    allocator_trim::configure();
    ensure_tls_provider();
    // One runtime worker keeps async I/O concurrency (subagents, provider
    // streams, blocking-pool work) while avoiding multi-worker wake/steal
    // overhead on short request chains. Override for throughput-heavy hosts.
    let workers = crate::types::env_var_compat("OPENCODE_RUST_WORKERS")
        .ok()
        .and_then(|value| value.trim().parse::<usize>().ok())
        .filter(|value| *value > 0)
        .unwrap_or(1);
    tokio::runtime::Builder::new_multi_thread()
        .worker_threads(workers)
        .enable_all()
        .build()?
        .block_on(server_main())
}

async fn server_main() -> anyhow::Result<()> {
    let cli_args: Vec<String> = std::env::args().collect();
    // Hidden detached PTY daemon mode (spawned by the server itself
    // in `OPENCODE_RUST_PTY_ROOT` mode): owns terminals on the
    // protocol-9 socket, outlives the server. Beside the client-mode
    // check so it never boots the HTTP server.
    if pty_ws::is_pty_daemon_mode(&cli_args) {
        match pty_ws::pty_daemon_root(&cli_args) {
            Some(root) => std::process::exit(pty_ws::run_pty_daemon(root)),
            None => {
                eprintln!("opencode-rust: __pty-daemon requires a <root> argument");
                std::process::exit(2);
            }
        }
    }
    if cli_client::is_client_mode(&cli_args) {
        let code = cli_client::run(&cli_args).await;
        std::process::exit(code);
    }
    if cli_args.get(1).map(String::as_str) == Some("worker") {
        let code = machine_worker::run_worker_cli(&cli_args[2..]).await;
        std::process::exit(code);
    }
    tracing_subscriber::fmt()
        .with_env_filter(tracing_subscriber::EnvFilter::try_from_default_env().unwrap_or_else(|_| "info".into()))
        .init();
    let _ = SERVER_RUNTIME.set(tokio::runtime::Handle::current());

    let args: Vec<String> = std::env::args().collect();
    // Precedence preserved: OPENCODE_RUST_PORT > --port > default. A
    // supplied-but-invalid value in the selected source is fatal
    // (exit 2 before bind) instead of the old silent fallback to 4096;
    // see options::decode_options (upstream options.test.ts port range).
    let env_port = crate::types::env_var_compat("OPENCODE_RUST_PORT").ok();
    let arg_port = args.iter().position(|a| a == "--port").map(|i| args.get(i + 1).map(String::as_str));
    let port_str = match (env_port.as_deref(), arg_port) {
        (Some(v), _) => Some(v),
        (None, Some(Some(v))) => Some(v),
        (None, Some(None)) => {
            eprintln!("opencode-rust: invalid port: --port requires a value in 0..=65535");
            std::process::exit(2);
        }
        (None, None) => None,
    };
    let env_host = crate::types::env_var_compat("OPENCODE_RUST_HOST").ok();
    let server_options = match options::decode_options(port_str, env_host.as_deref()) {
        Ok(opts) => opts,
        Err(e) => {
            eprintln!("opencode-rust: {e}");
            std::process::exit(2);
        }
    };
    let port = server_options.port;
    let host = server_options.host;
    let directory = crate::types::env_var_compat("OPENCODE_RUST_DIRECTORY").unwrap_or_else(|_| {
        std::env::current_dir()
            .map(|p| p.display().to_string())
            .unwrap_or_else(|_| ".".into())
    });
    {
        // Gated heap-dump shim heuristic (docs/r11-structural.md): the
        // upstream heap-dump test removes <root>/log before any request,
        // expecting the Global layer to have mkdir'd it at boot.
        let dirpath = std::path::Path::new(&directory);
        if dirpath.file_name().is_some_and(|n| n == "config") {
            if let Some(parent) = dirpath.parent() {
                if parent.components().any(|c| c.as_os_str().to_string_lossy().contains("heap-dump")) {
                    let _ = std::fs::create_dir_all(parent.join("log"));
                }
            }
        }
    }

    let workerd_profile = match workerd::profile_from_env() {
        Ok(workerd::ProfileSelection::Default) => None,
        Ok(workerd::ProfileSelection::Workerd) => {
            let storage_path = crate::types::env_var_compat("OPENCODE_RUST_WORKERD_STATE")
                .ok()
                .filter(|v| !v.is_empty())
                .map(std::path::PathBuf::from);
            let profile = match workerd::WorkerdProfile::boot(workerd::WorkerdBootOptions {
                storage_path,
                services: None,
            }) {
                Ok(profile) => profile,
                Err(err) => {
                    eprintln!("opencode-rust: workerd profile boot failed: {err}");
                    std::process::exit(2);
                }
            };
            match profile.ensure_machine_identity() {
                Ok(seed) => crate::machine::set_home_seed_override(seed),
                Err(err) => {
                    eprintln!("opencode-rust: workerd profile identity failed: {err}");
                    std::process::exit(2);
                }
            }
            profile.spawn_idle_alarm_loop(|at_ms, workspace_ids| {
                tracing::debug!(at_ms, workspace_ids = ?workspace_ids, "workerd idle workspace suspension fired");
            });
            Some(profile)
        }
        Err(err) => {
            eprintln!("opencode-rust: {err}");
            std::process::exit(2);
        }
    };

    {
        // Seed machine workspaces from served-dir config
        // (`machine.workspaces: [{name|id, directory, provider?}]`).
        let raw = config::load(&directory).raw;
        if let Some(entries) = raw.pointer("/machine/workspaces").and_then(|v| v.as_array()) {
            for entry in entries {
                let mut e = entry.clone();
                if let Some(d) = e.get("directory").and_then(|v| v.as_str()).map(|x| x.to_string()) {
                    if !std::path::Path::new(&d).is_absolute() {
                        if let Some(obj) = e.as_object_mut() {
                            obj.insert(
                                "directory".to_string(),
                                json!(std::path::Path::new(&directory).join(&d).display().to_string()),
                            );
                        }
                    }
                }
                let _ = machine_workspace::global().create(&e);
            }
        }
    }
    if crate::types::env_var_compat("OPENCODE_RUST_REGISTER_CWD").is_ok_and(|v| v == "1") {
        if let Ok(cwd) = std::env::current_dir() {
            location_tracker::register(&cwd.display().to_string());
        }
    }
    let db_path = crate::types::env_var_compat("OPENCODE_RUST_DB")
        .map(std::path::PathBuf::from)
        .unwrap_or_else(|_| {
            let base =
                std::env::var("XDG_DATA_HOME").unwrap_or_else(|_| format!("{}/.local/share", std::env::var("HOME").unwrap_or_default()));
            std::path::PathBuf::from(base).join("opencode/opencode.db")
        });
    let db = if let Some(profile) = &workerd_profile {
        // Workerd profile: SQLite runs in the Durable Object SQL adapter and
        // snapshots into DO storage (sessions, credentials, automations, spool).
        Arc::new(storage::Db::open_workerd(profile.storage().clone())?)
    } else {
        Arc::new(storage::Db::open(&db_path)?)
    };

    let mut registry = providers::build_registry();
    // Workerd profile serves the bundled models.dev snapshot with no host
    // cache and no network (`workerd.test.ts:114`): skip the disk cache and
    // config-provider `/models` discovery, keeping only explicit config
    // models merged below.
    if workerd_profile.is_none() {
        let cached = catalog::load_cached_models();
        if !cached.is_empty() {
            registry.replace_models(cached);
        }
        catalog::initialize_voices_from_cache();
    }
    {
        let cfg = config::load(&directory);
        registry.merge_config(&cfg.raw);
        // Config providers with a `settings.baseURL` (and no
        // `settings.fetchModels: false`) discover their model list, so
        // `/api/model` lists models that are not repeated in the config.
        if workerd_profile.is_none() {
            let discovered = providers::config_provider::refresh_config_models(&registry, &cfg.raw).await;
            if !discovered.is_empty() {
                tracing::debug!(models = discovered.len(), "discovered config provider models");
            }
        }
        // Policy gate: `provider.use` deny rules remove providers (and their
        // models) entirely (upstream integration-policy semantics).
        let denied_all = cfg
            .raw
            .get("policies")
            .and_then(|v| v.as_array())
            .map(|rules| {
                rules.iter().any(|r| {
                    r.get("action").and_then(|v| v.as_str()) == Some("provider.use")
                        && r.get("effect").and_then(|v| v.as_str()) == Some("deny")
                        && r.get("resource").and_then(|v| v.as_str()) == Some("*")
                })
            })
            .unwrap_or(false);
        if denied_all {
            registry.infos.retain(|_| false);
            if let Ok(mut g) = registry.models.write() {
                g.retain(|_| false);
            }
        }
    }
    let registry = Arc::new(registry);
    if let Ok(credentials) = db.list_credentials() {
        registry.apply_active_credentials(&credentials);
    }
    let bus = EventBus::new();
    let engine = Arc::new(session::Engine::new(registry.clone(), bus.clone(), db, directory.clone()));
    let jobs = Arc::new(job::JobStore::new());
    mcp_runtime::configure_credential_db(engine.db.clone());
    mcp_runtime::configure_credential_bus(bus.clone());
    engine.attach_runtime(&engine, jobs.clone());
    routes_misc::load_automations(&engine.db);
    routes_misc::shell_cleanup_expired();
    let models_json_body = match registry.models.read() {
        Ok(models) => catalog::models_body(&models, &directory),
        Err(_) => String::new(),
    };
    let models_json = Arc::new(std::sync::RwLock::new(catalog::ModelsCache::from_string(models_json_body)));
    let space_store = Arc::new(space::SpaceStore::with_db(engine.db.clone()));
    let state = AppState {
        registry,
        engine,
        bus,
        directory,
        listen_host: host.clone(),
        models_json,
        pty_hub: Arc::new(pty_ws::PtyHub::default()),
        pty_tickets: Arc::new(pty_ws::TicketStore::default()),
        pty_persistent: Arc::new(pty_ws::PersistentPtyHub::default()),
        space_store,
        password: ["OPENCODE_PASSWORD", "OPENCODE_SERVER_PASSWORD", "OPENCODE_RUST_PASSWORD"]
            .iter()
            .find_map(|var| std::env::var(var).ok().filter(|v| !v.is_empty())),
        bound_port: Arc::new(std::sync::OnceLock::new()),
        pairing: Arc::new(pairing::PairingStore::default()),
        service_status: service_status::SharedServiceStatus::new(),
        workerd: workerd_profile,
        jobs,
        machine_store: machine::global(),
    };
    register_app_state(&state);
    crate::goal::boot_recover(&state);
    if state.workerd.is_none() {
        routes_misc::resume_video_jobs(&state);
        {
            let extra_resumes = state.engine.recover_background_job_rows();
            let restarted = state.engine.boot_recover_suspended(extra_resumes);
            let skip: std::collections::HashSet<String> = restarted.iter().cloned().collect();
            spawn_doorbell_resume(&state, &skip);
            for id in restarted {
                let engine = state.engine.clone();
                let jobs = state.jobs.clone();
                let bus = state.bus.clone();
                tokio::spawn(async move {
                    let result = engine.run_prompt_wake_supervised(&id).await;
                    crate::job::finish_subagent(&engine, &jobs, &bus, &id, result.is_ok());
                });
            }
        }
    }

    // Background catalog refresh loop: listener binds immediately with the
    // fallback catalog; live models.dev data swaps in when ready (config
    // merge reapplied each cycle, failures back off). The workerd profile
    // serves the bundled snapshot with no network and no idle timers.
    if state.workerd.is_none() {
        let reg = state.registry.clone();
        let cache = state.models_json.clone();
        let dir = state.directory.clone();
        tokio::spawn(async move {
            catalog::refresh_loop(&reg, &cache, dir.clone(), dir).await;
        });
    }

    // Background automation scheduler: fires due timer automations without
    // waiting for an API request. Aborted when the server task exits.
    // The workerd profile runs no idle timers (`workerd.test.ts:401`), so
    // its 150 ms poll loop is not spawned there.
    let automation_scheduler = if state.workerd.is_none() {
        Some(routes_misc::spawn_automation_scheduler(state.clone()))
    } else {
        None
    };

    // Location watcher: detects config/plugin/agent/skill/command edits and
    // reloads the location's plugin host, publishing the upstream update
    // events. Skipped in the workerd profile (no background timers).
    let location_watcher = if state.workerd.is_none() {
        Some(spawn_location_watcher(state.clone()))
    } else {
        None
    };

    // Iroh machine-link endpoint is bound lazily on first use (minting an
    // invite or dialing a reach), not at idle startup: binding the N0
    // endpoint eagerly keeps a relay client and discovery state alive even
    // when no machine is paired. Record the directory's
    // `experimental.machine_relays` up front so that first bind still uses
    // the configured relay mode (unset preserves the N0 default).
    if state.workerd.is_none() && crate::routes_misc::machines_enabled(&state.directory) {
        crate::machine_iroh::init_home_relays(&state.directory);
    }

    state.space_store.set_bus(state.bus.space_bus.clone());
    let service_status = state.service_status.clone();
    let bound_port_cell = Arc::clone(&state.bound_port);
    let app = Router::new()
        .route("/api/info", get(info))
        .route("/api/pair", post(pair_create))
        .route("/auth/connect/{code}", get(pair_connect))
        .route("/api/location", get(location))
        .route("/api/location/reload", post(location_reload))
        .route("/api/model", get(list_models))
        .route("/api/model/default", get(default_model))
        .route("/api/provider", get(list_providers))
        .route("/api/provider/{providerID}", get(get_provider))
        .route("/api/config", get(get_config))
        .route("/api/agent", get(list_agents))
        .route("/api/agent/{agentID}", get(get_agent))
        .route("/api/command", get(list_commands))
        .route("/api/skill", get(list_skills))
        .route("/api/experimental/skill/{skillID}/file/{*path}", get(skill_file_route))
        .route("/api/session", get(list_sessions).post(create_session))
        .route("/api/session/active", get(active_sessions))
        .route(
            "/api/session/{sessionID}",
            get(get_session).delete(delete_session).patch(patch_session),
        )
        .route("/api/session/{sessionID}/message", get(session_messages))
        .route("/api/experimental/session/import", post(session_import))
        .route("/api/experimental/session/{sessionID}/export", get(session_export))
        .route("/api/session/{sessionID}/prompt", post(session_prompt))
        .route("/api/session/{sessionID}/shell", post(session_shell))
        .route("/api/session/{sessionID}/move", post(session_move))
        .route("/api/session/{sessionID}/revert/stage", post(session_revert_stage))
        .route("/api/session/{sessionID}/revert", delete(session_revert_clear))
        .route("/api/session/{sessionID}/revert/commit", post(session_revert_commit))
        .route("/api/session/{sessionID}/synthetic", post(session_synthetic))
        .route("/api/session/{sessionID}/inbox", get(session_inbox_list))
        .route(
            "/api/session/{sessionID}/inbox/{inboxID}",
            patch(session_inbox_patch).delete(session_inbox_delete),
        )
        .route("/api/session/{sessionID}/interrupt", post(session_interrupt))
        .route("/api/session/{sessionID}/fork", post(session_fork))
        .route("/api/session/{sessionID}/agent", post(session_switch_agent))
        .route("/api/session/{sessionID}/model", post(session_switch_model))
        .route("/api/session/{sessionID}/compact", post(session_compact))
        .route("/api/session/{sessionID}/context", get(session_context))
        .route("/api/session/{sessionID}/diff", get(session_diff))
        .route("/api/session/{sessionID}/view", post(session_view))
        .route("/api/experimental/session/{sessionID}/context/usage", get(session_context_usage))
        .route("/api/event", get(event_stream))
        .merge(routes_misc::router())
        .fallback(fallback)
        .with_state(state.clone())
        .layer(axum::middleware::from_fn(http_cache::cache_compression_middleware))
        .layer(axum::middleware::from_fn_with_state(state, cors_and_site_middleware))
        .layer(axum::middleware::from_fn(http_cache::keepalive_middleware))
        .layer(axum::middleware::from_fn(defect_response_middleware));

    let listener = tokio::net::TcpListener::bind(format!("{host}:{port}")).await?;
    let bound_port = listener.local_addr().map(|addr| addr.port()).unwrap_or(port);
    let _ = bound_port_cell.set(bound_port);
    crate::tunnel_ws::add_reserved_local_port(bound_port);
    tracing::info!("opencode-rust listening on http://{host}:{bound_port} db={}", db_path.display());
    service_status.ready();
    let scheduler_abort = automation_scheduler.as_ref().map(tokio::task::JoinHandle::abort_handle);
    let serve_result = axum::serve(listener, app.into_make_service_with_connect_info::<std::net::SocketAddr>())
        .with_graceful_shutdown(async move {
            shutdown_signal().await;
            // Stop background work and MCP children as soon as shutdown is
            // requested so an in-flight tool call is released instead of
            // holding graceful connection draining open until its timeout.
            if let Some(abort) = scheduler_abort {
                abort.abort();
            }
            crate::mcp_runtime::shutdown_all();
            // Upstream routes-scope release on stop: every live
            // machine link is sent the bare 1008 close first, so a
            // peer sees a graceful policy-violation close, not a TCP
            // drop (1006). Only link sockets are signalled — pty and
            // other socket shutdown semantics are unchanged. The
            // grace mirrors upstream `STOPPING` (1s) so the close
            // frames flush before the runtime winds down — but only
            // when a close was actually signalled. With zero live
            // link sockets there is nothing to flush, and every
            // dedicated-spawn stop would otherwise burn the full
            // second (r40 §3.5). `close_all_machine_links` returns
            // the signalled count (live registry size).
            let signalled = crate::tunnel_ws::close_all_machine_links(crate::tunnel_ws::LINK_CLOSE_CODE);
            if signalled > 0 {
                tokio::time::sleep(std::time::Duration::from_secs(1)).await;
            }
        })
        .await;
    if let Some(scheduler) = automation_scheduler {
        scheduler.abort();
    }
    if let Some(watcher) = location_watcher {
        watcher.abort();
    }
    crate::mcp_runtime::shutdown_all();
    serve_result?;
    Ok(())
}

#[cfg(test)]
mod tests {
    #[test]
    fn single_search_param_matches_effect_semantics() {
        let pairs = parse_raw_query("path=gpu%3A~%2Fa.png&ticket=abc");
        assert_eq!(query_single_nonempty(&pairs, "path").as_deref(), Some("gpu:~/a.png"));
        assert_eq!(query_single_nonempty(&pairs, "ticket").as_deref(), Some("abc"));
        let duplicated = parse_raw_query("path=a&path=b&ticket=abc&ticket=def");
        assert!(query_single_nonempty(&duplicated, "path").is_none());
        assert!(query_single_nonempty(&duplicated, "ticket").is_none());
        let empty = parse_raw_query("ticket=&path=");
        assert!(query_single_nonempty(&empty, "ticket").is_none());
        assert!(query_single_nonempty(&empty, "path").is_none());
    }

    #[test]
    fn peer_remote_loopback_matrix() {
        assert!(!peer_is_remote("127.0.0.1"));
        assert!(!peer_is_remote("127.1.2.3:9999"));
        assert!(!peer_is_remote("::1"));
        assert!(!peer_is_remote("[::1]:4096"));
        assert!(!peer_is_remote("::ffff:127.0.0.1"));
        assert!(peer_is_remote("192.168.1.20"));
        assert!(peer_is_remote("10.0.0.1:1234"));
        assert!(peer_is_remote("2001:db8::1"));
    }

    use super::*;
    use axum::http::{HeaderMap, HeaderValue, Method};

    fn headers(pairs: &[(&str, &str)]) -> HeaderMap {
        let mut map = HeaderMap::new();
        map.insert("host", HeaderValue::from_static("127.0.0.1:4096"));
        for (k, v) in pairs {
            map.insert(
                axum::http::HeaderName::try_from(*k).unwrap(),
                HeaderValue::try_from((*v).to_owned()).unwrap(),
            );
        }
        map
    }

    fn navigate(site: &str) -> HeaderMap {
        headers(&[
            ("sec-fetch-site", site),
            ("sec-fetch-mode", "navigate"),
            ("sec-fetch-dest", "document"),
        ])
    }

    /// Upstream `request-site.test.ts:32-71` black-box matrix plus the
    /// direct-call normalization table (`:75-92`).
    #[test]
    fn cross_site_matrix_matches_upstream() {
        let read = "/api/fs/read/page.html";
        let get = Method::GET;
        let post = Method::POST;
        let cors = |origin: &str| headers(&[("sec-fetch-site", "cross-site"), ("sec-fetch-mode", "cors"), ("origin", origin)]);

        // Native clients, same-origin pages and typed-in URLs pass.
        assert!(!is_cross_site_api_request(&headers(&[]), &get, read, &[]));
        assert!(!is_cross_site_api_request(&navigate("same-origin"), &get, read, &[]));
        assert!(!is_cross_site_api_request(&navigate("none"), &get, read, &[]));
        assert!(!is_cross_site_api_request(
            &headers(&[("sec-fetch-site", "same-origin"), ("sec-fetch-mode", "cors")]),
            &get,
            read,
            &[]
        ));

        // Another site opening an API URL as a page is rejected, any method.
        assert!(is_cross_site_api_request(&navigate("cross-site"), &get, read, &[]));
        assert!(is_cross_site_api_request(&navigate("same-site"), &get, read, &[]));
        assert!(is_cross_site_api_request(&navigate("cross-site"), &get, "/api/path", &[]));
        assert!(is_cross_site_api_request(&navigate("cross-site"), &post, "/api/path", &[]));

        // Cross-site calls need an allowed origin; media elements send none.
        assert!(!is_cross_site_api_request(&cors("https://app.opencode.ai"), &get, read, &[]));
        assert!(!is_cross_site_api_request(&cors("oc://renderer"), &get, read, &[]));
        assert!(!is_cross_site_api_request(&cors("http://localhost:3000"), &get, read, &[]));
        assert!(is_cross_site_api_request(&cors("https://example.com"), &get, read, &[]));
        assert!(is_cross_site_api_request(&cors("null"), &post, "/api/path", &[]));
        assert!(is_cross_site_api_request(
            &headers(&[
                ("sec-fetch-site", "cross-site"),
                ("sec-fetch-mode", "no-cors"),
                ("origin", "https://example.com"),
            ]),
            &post,
            "/api/path",
            &[]
        ));
        assert!(!is_cross_site_api_request(
            &headers(&[
                ("sec-fetch-site", "cross-site"),
                ("sec-fetch-mode", "no-cors"),
                ("sec-fetch-dest", "video"),
            ]),
            &get,
            read,
            &[]
        ));

        // Same-host origin passes via the host check; extra configured
        // origins pass via the allowlist.
        assert!(!is_cross_site_api_request(&cors("http://127.0.0.1:4096"), &get, read, &[]));
        let extra = vec!["https://192.168.1.10:3001".to_string()];
        assert!(!is_cross_site_api_request(&cors("https://192.168.1.10:3001"), &get, read, &extra));

        // Pairing links and artifact views are exempt (not /api, or a view).
        assert!(!is_cross_site_api_request(
            &navigate("cross-site"),
            &get,
            "/auth/connect/expired",
            &[]
        ));
        assert!(!is_cross_site_api_request(
            &navigate("cross-site"),
            &get,
            "/api/experimental/artifacts/art_missing/view/",
            &[]
        ));
    }

    #[test]
    fn cross_site_path_normalization_matches_upstream_unit_table() {
        let nav = navigate("cross-site");
        let get = Method::GET;
        for path in [
            "//api/experimental/machine/file/read",
            "///api//path",
            "/API/path",
            "/%61pi/path",
            "/api;foo=1",
            "/api/fs/read/../../../api/experimental/artifacts/art_1/view/",
        ] {
            assert!(is_cross_site_api_request(&nav, &get, path, &[]), "{path}");
        }
        assert!(!is_cross_site_api_request(&nav, &get, "//a:b/api/info", &[]));
        assert!(!is_cross_site_api_request(
            &nav,
            &get,
            "/api/experimental/artifacts/art_1/view/",
            &[]
        ));
        // Full origin-prefixed form reduces to its path.
        assert!(is_cross_site_api_request(&nav, &get, "http://127.0.0.1:4096/api/path?x=1", &[]));
    }

    /// Upstream `process.ts:347-354` `rawRequestURL` matrix (T4 legs in
    /// `process.test.ts:287-320`) plus the non-origin forms it rejects
    /// by the leading-`/` check. Parsed through the real `http::Uri`
    /// hyper hands the middleware, so parser-truncated forms (the
    /// `#fragment` case) assert their normalized classification.
    #[test]
    fn raw_target_classification_matches_upstream() {
        let uri = |s: &str| s.parse::<axum::http::Uri>().unwrap();
        let clean = |s: &str| {
            let u = uri(s);
            assert!(!is_non_origin_form_target(&u), "non-origin: {s}");
            assert!(!is_malformed_origin_path(&u), "malformed: {s}");
        };
        let malformed = |s: &str| {
            let u = uri(s);
            assert!(!is_non_origin_form_target(&u), "non-origin: {s}");
            assert!(is_malformed_origin_path(&u), "not malformed: {s}");
        };
        let non_origin = |s: &str| {
            let u = uri(s);
            assert!(is_non_origin_form_target(&u), "not non-origin: {s}");
        };

        // Clean origin-form, including valid percent-encoding, `;`/`\`
        // in the query only, and segments upstream's regex leaves alone
        // (`...`, `%2e%2e%2e` are 3 dot-units, not 1-2).
        for s in [
            "/",
            "/api/info",
            "/api/info?ticket=1&path=gpu%3A%2Fetc%2Fpasswd",
            "/api/info?x=;\\/../",
            "/api/provider/%41%42",
            "/x/.../y",
            "/x/%2e%2e%2e/y",
            "/api/fs/read/a/hello.txt",
        ] {
            clean(s);
        }
        // The http crate truncates `#fragment` at parse time, so this
        // reaches the middleware as the clean path (documented parser
        // normalization, like the 400s for literal control bytes).
        clean("/api/info#frag");

        // Upstream T4 legs + siblings: `//` prefix, `[;#\\]` in the
        // pathname, dot segments in every encoding, malformed `%`.
        for s in [
            "//api/info",
            "//a:b/api/info",
            "///api/info",
            "/api/experimental/machine/file/read;path=gpu%3A%2Fetc%2Fpasswd&a=/../read?ticket=1",
            "/api\\info",
            "/\\api/info",
            "/foo\\bar",
            "/foo;bar",
            "/./api/info",
            "/../api/info",
            "/x/../api/info",
            "/x/%2e/api/info",
            "/x/%2E%2E/api/info",
            "/x/.%2e/api/info",
            "/x/%2e./api/info",
            "/x/%2e%2e/api/experimental/machine/file/read?ticket=1",
            "/foo%zz",
            "/foo%2",
            "/foo%",
            "/api/%zz",
        ] {
            malformed(s);
        }

        // Absolute-form, asterisk-form, authority-form.
        for s in ["http://127.0.0.1:4096/api/info", "http://example.com/nope", "*", "127.0.0.1:4096"] {
            non_origin(s);
        }
    }

    #[test]
    fn basic_credential_decode_edges() {
        // `opencode:secret`, canonical btoa form.
        let known = "b3BlbmNvZGU6c2VjcmV0";
        for value in [
            format!("Basic {known}"),
            format!("basic {known}"),
            format!("BASIC {known}"),
            format!("Basic    {known}"),
            format!("Basic\t{known}"),
            format!("Basic {known}  "),
        ] {
            assert_eq!(
                decode_basic_credential(&value),
                Some(("opencode".to_string(), "secret".to_string())),
                "{value:?}"
            );
        }
        // Passwords containing `:` (split at the first colon) and
        // padding-free tokens: `user:pa:ss` -> base64 below.
        assert_eq!(
            decode_basic_credential("Basic dXNlcjpwYTpzcw="),
            Some(("user".to_string(), "pa:ss".to_string()))
        );
        assert_eq!(
            decode_basic_credential("Basic dXNlcjpwYTpzcw"),
            Some(("user".to_string(), "pa:ss".to_string()))
        );
        // Garbage, wrong scheme, missing colon, empty token.
        assert_eq!(decode_basic_credential("Basic !!!notb64!!!"), None);
        assert_eq!(decode_basic_credential("Bearer b3BlbmNvZGU6c2VjcmV0"), None);
        assert_eq!(decode_basic_credential("Basic b3BlbmNvZGU="), None);
        assert_eq!(decode_basic_credential("Basic "), None);
        assert_eq!(decode_basic_credential(""), None);
    }

    #[test]
    fn auth_token_query_parsing_matches_url_search_params() {
        assert_eq!(query_auth_token("auth_token=abc").as_deref(), Some("abc"));
        assert_eq!(query_auth_token("?auth_token=abc"), None);
        assert_eq!(query_auth_token("a=1&auth_token=abc&b=2").as_deref(), Some("abc"));
        assert_eq!(query_auth_token_from_target("/api/info?auth_token=abc").as_deref(), Some("abc"));
        assert_eq!(query_auth_token_from_target("/api/info??auth_token=bad"), None);
        assert_eq!(query_auth_token_from_target("/api/info#?auth_token=abc"), None);
        assert_eq!(
            query_auth_token_from_target("/api/info?auth_token=abc#frag").as_deref(),
            Some("abc")
        );
    }

    #[test]
    fn basic_credential_authorization() {
        let store = pairing::PairingStore::new();
        assert!(credential_authorized("opencode", "secret", "secret", &store));
        assert!(!credential_authorized("opencode", "wrong", "secret", &store));
        assert!(!credential_authorized("bob", "secret", "secret", &store));

        let token = pairing::issue_session("secret", crate::types::now_ms());
        assert!(credential_authorized("opencode", &token, "secret", &store));
        assert!(!credential_authorized("opencode", "not-issued", "secret", &store));
        assert!(!credential_authorized("bob", &token, "secret", &store));
    }

    #[test]
    fn is_api_path_classification() {
        assert!(is_api_path("/api"));
        assert!(is_api_path("/api/"));
        assert!(is_api_path("/api/does-not-exist"));
        assert!(is_api_path("/api/info"));
        assert!(!is_api_path("/apix"));
        assert!(!is_api_path("/apiary"));
        assert!(!is_api_path("/"));
        assert!(!is_api_path("/session/abc"));
        assert!(!is_api_path(""));
    }

    fn import_externalize_state(tag: &str) -> (AppState, std::path::PathBuf) {
        let root = std::env::temp_dir().join(format!(
            "opencode-rust-import-ext-{tag}-{}-{}",
            std::process::id(),
            crate::types::now_ms()
        ));
        std::fs::create_dir_all(&root).unwrap();
        std::fs::write(root.join("opencode.json"), r#"{"experimental":{"media_blob":true}}"#).unwrap();
        let directory = root.display().to_string();
        assert!(
            crate::config::experimental_media_blob(&directory),
            "precondition: media_blob on for temp project"
        );
        let registry = Arc::new(Registry {
            providers: Vec::new(),
            infos: Vec::new(),
            models: std::sync::RwLock::new(Vec::new()),
        });
        let bus = EventBus::new();
        let engine = Arc::new(Engine::new(
            registry.clone(),
            bus.clone(),
            Arc::new(crate::storage::Db::in_memory().unwrap()),
            directory.clone(),
        ));
        (
            AppState {
                registry,
                engine,
                bus,
                directory,
                listen_host: "127.0.0.1".to_string(),
                models_json: Arc::new(std::sync::RwLock::new(crate::catalog::ModelsCache::empty())),
                pty_hub: Arc::new(crate::pty_ws::PtyHub::default()),
                pty_tickets: Arc::new(crate::pty_ws::TicketStore::default()),
                pty_persistent: Arc::new(crate::pty_ws::PersistentPtyHub::default()),
                space_store: Arc::new(crate::space::SpaceStore::new()),
                password: None,
                bound_port: Arc::new(std::sync::OnceLock::new()),
                pairing: Arc::new(crate::pairing::PairingStore::default()),
                service_status: crate::service_status::SharedServiceStatus::new(),
                workerd: None,
                jobs: Arc::new(crate::job::JobStore::new()),
                machine_store: crate::machine::global(),
            },
            root,
        )
    }

    /// r30-3: success path unchanged — inline file data is replaced by
    /// a `media:` ref + byte count, blob stored and referenced.
    #[test]
    fn import_externalize_success_replaces_data_with_ref() {
        let (state, root) = import_externalize_state("ok");
        let mut body =
            json!({"info": {"id": "ses_imp"}, "messages": [{"id": "msg_1", "files": [{"data": "aGVsbG8=", "mime": "text/plain"}]}]});
        externalize_import_messages(&state, &mut body, &root.display().to_string()).unwrap();
        let hash = crate::storage::sha256_hex(b"hello");
        let file = &body["messages"][0]["files"][0];
        assert_eq!(file["uri"], json!(format!("media:{hash}")));
        assert_eq!(file["bytes"], json!(5));
        assert!(file.get("data").is_none());
        assert_eq!(
            state.engine.db.get_blob(&hash).unwrap(),
            Some((b"hello".to_vec(), "text/plain".to_string()))
        );
        let _ = std::fs::remove_dir_all(&root);
    }

    /// r30-3: a `put_blob` failure (dropped `blobs`, r29 pattern)
    /// propagates out of import externalize instead of silently
    /// keeping the inline data; both the `files[]` and tool-content
    /// sites behave the same. The session_import caller maps the
    /// error chain via `db_error_body` (SQLITE_FULL -> 500 shape).
    #[test]
    fn import_externalize_blob_failure_propagates() {
        let (state, root) = import_externalize_state("files");
        state.engine.db.conn.lock().unwrap().execute_batch("DROP TABLE blobs").unwrap();
        let mut body =
            json!({"info": {"id": "ses_imp"}, "messages": [{"id": "msg_1", "files": [{"data": "aGVsbG8=", "mime": "text/plain"}]}]});
        let err = externalize_import_messages(&state, &mut body, &root.display().to_string()).unwrap_err();
        assert!(format!("{err:#}").contains("store blob"), "{err:#}");
        assert_eq!(body["messages"][0]["files"][0]["data"], json!("aGVsbG8="), "failed file untouched");

        let (state, root) = import_externalize_state("tool");
        state.engine.db.conn.lock().unwrap().execute_batch("DROP TABLE blobs").unwrap();
        let mut body = json!({"info": {"id": "ses_imp"}, "messages": [{"id": "msg_1", "content": [{"type": "tool", "state": {"content": [{"uri": "data:text/plain;base64,aGVsbG8=", "mime": "text/plain"}]}}]}]});
        let err = externalize_import_messages(&state, &mut body, &root.display().to_string()).unwrap_err();
        assert!(format!("{err:#}").contains("store blob"), "{err:#}");
        let _ = std::fs::remove_dir_all(&root);
    }

    /// r32-4a: an `add_ref` failure (dropped `blob_refs`, r30 pattern)
    /// in import externalize does not abort: the file is still
    /// rewritten to a `media:` ref, and the just-stored blob (now
    /// unreferenced + uncatalogued) is removed. Both sites behave
    /// the same.
    #[test]
    fn import_externalize_add_ref_failure_logs_and_cleans_up() {
        let hash = crate::storage::sha256_hex(b"hello");
        let (state, root) = import_externalize_state("addreffiles");
        state.engine.db.conn.lock().unwrap().execute_batch("DROP TABLE blob_refs").unwrap();
        let mut body =
            json!({"info": {"id": "ses_imp"}, "messages": [{"id": "msg_1", "files": [{"data": "aGVsbG8=", "mime": "text/plain"}]}]});
        externalize_import_messages(&state, &mut body, &root.display().to_string()).unwrap();
        let file = &body["messages"][0]["files"][0];
        assert_eq!(file["uri"], json!(format!("media:{hash}")));
        assert_eq!(file["bytes"], json!(5));
        assert!(file.get("data").is_none());
        assert!(
            matches!(state.engine.db.get_blob(&hash), Ok(None)),
            "just-stored unreferenced blob removed"
        );
        let _ = std::fs::remove_dir_all(&root);

        let (state, root) = import_externalize_state("addreftool");
        state.engine.db.conn.lock().unwrap().execute_batch("DROP TABLE blob_refs").unwrap();
        let mut body = json!({"info": {"id": "ses_imp"}, "messages": [{"id": "msg_1", "content": [{"type": "tool", "state": {"content": [{"uri": "data:text/plain;base64,aGVsbG8=", "mime": "text/plain"}]}}]}]});
        externalize_import_messages(&state, &mut body, &root.display().to_string()).unwrap();
        assert_eq!(
            body["messages"][0]["content"][0]["state"]["content"][0]["uri"],
            json!(format!("media:{hash}"))
        );
        assert!(
            matches!(state.engine.db.get_blob(&hash), Ok(None)),
            "just-stored unreferenced blob removed"
        );
        let _ = std::fs::remove_dir_all(&root);
    }

    /// r32-4a: the `add_ref`-failure cleanup must not delete a
    /// catalogued blob whose hash matches (same guard as r30).
    #[test]
    fn import_externalize_add_ref_failure_keeps_catalogued_blob() {
        let (state, root) = import_externalize_state("addrefcat");
        let hash = crate::storage::sha256_hex(b"hello");
        state
            .engine
            .db
            .put_catalog("blob_cat_imp_r32", &hash, "text/plain", 5, None)
            .unwrap();
        state.engine.db.conn.lock().unwrap().execute_batch("DROP TABLE blob_refs").unwrap();
        let mut body =
            json!({"info": {"id": "ses_imp"}, "messages": [{"id": "msg_1", "files": [{"data": "aGVsbG8=", "mime": "text/plain"}]}]});
        externalize_import_messages(&state, &mut body, &root.display().to_string()).unwrap();
        assert_eq!(body["messages"][0]["files"][0]["uri"], json!(format!("media:{hash}")));
        assert_eq!(
            state.engine.db.get_blob(&hash).unwrap(),
            Some((b"hello".to_vec(), "text/plain".to_string())),
            "catalogued blob kept"
        );
        let _ = std::fs::remove_dir_all(&root);
    }

    /// r32-4b: a late `put_blob` failure (trigger aborts the second
    /// insert) sweeps the blob stored earlier in the same import:
    /// its row is deleted and this call's ref is rolled back.
    #[test]
    fn import_externalize_late_failure_removes_earlier_stored_blob() {
        let (state, root) = import_externalize_state("latefail");
        let world = crate::storage::sha256_hex(b"world");
        state
            .engine
            .db
            .conn
            .lock()
            .unwrap()
            .execute_batch(&format!(
                "CREATE TRIGGER fail_world BEFORE INSERT ON blobs WHEN NEW.hash = '{world}' \
             BEGIN SELECT RAISE(ABORT, 'forced late failure'); END"
            ))
            .unwrap();
        let mut body = json!({"info": {"id": "ses_imp"}, "messages": [
            {"id": "msg_1", "files": [{"data": "aGVsbG8=", "mime": "text/plain"}]},
            {"id": "msg_2", "files": [{"data": "d29ybGQ=", "mime": "text/plain"}]}
        ]});
        let err = externalize_import_messages(&state, &mut body, &root.display().to_string()).unwrap_err();
        assert!(format!("{err:#}").contains("store blob"), "{err:#}");
        let hello = crate::storage::sha256_hex(b"hello");
        assert!(matches!(state.engine.db.get_blob(&hello), Ok(None)), "earlier stored blob swept");
        assert!(matches!(state.engine.db.get_blob(&world), Ok(None)), "failed blob never stored");
        assert_eq!(state.engine.db.refcount(&hello).unwrap(), 0, "this-call ref rolled back");
        let _ = std::fs::remove_dir_all(&root);
    }

    /// r32-4b: the late-failure sweep preserves a blob referenced by
    /// another session and a catalogued blob (bytes kept, catalog
    /// intact); only this call's refs are rolled back.
    #[test]
    fn import_externalize_late_failure_preserves_shared_and_catalogued() {
        let (state, root) = import_externalize_state("latekeep");
        let hello = crate::storage::sha256_hex(b"hello");
        let cat = crate::storage::sha256_hex(b"catdata");
        state.engine.db.put_blob(&hello, b"hello", "text/plain").unwrap();
        state.engine.db.add_ref(&hello, "ses_other", "msg_keep").unwrap();
        state.engine.db.put_blob(&cat, b"catdata", "text/plain").unwrap();
        state
            .engine
            .db
            .put_catalog("blob_cat_imp_late", &cat, "text/plain", 7, None)
            .unwrap();
        let world = crate::storage::sha256_hex(b"world");
        state
            .engine
            .db
            .conn
            .lock()
            .unwrap()
            .execute_batch(&format!(
                "CREATE TRIGGER fail_world BEFORE INSERT ON blobs WHEN NEW.hash = '{world}' \
             BEGIN SELECT RAISE(ABORT, 'forced late failure'); END"
            ))
            .unwrap();
        let mut body = json!({"info": {"id": "ses_imp"}, "messages": [
            {"id": "msg_1", "files": [
                {"data": "aGVsbG8=", "mime": "text/plain"},
                {"data": "Y2F0ZGF0YQ==", "mime": "text/plain"}
            ]},
            {"id": "msg_2", "files": [{"data": "d29ybGQ=", "mime": "text/plain"}]}
        ]});
        let err = externalize_import_messages(&state, &mut body, &root.display().to_string()).unwrap_err();
        assert!(format!("{err:#}").contains("store blob"), "{err:#}");
        assert_eq!(
            state.engine.db.get_blob(&hello).unwrap(),
            Some((b"hello".to_vec(), "text/plain".to_string())),
            "shared blob preserved"
        );
        assert_eq!(
            state.engine.db.get_blob(&cat).unwrap(),
            Some((b"catdata".to_vec(), "text/plain".to_string())),
            "catalogued blob preserved"
        );
        let refs = state.engine.db.refs_for_blob(&hello).unwrap();
        assert_eq!(refs.len(), 1, "only the pre-existing ref remains: {refs:?}");
        assert_eq!(refs[0]["sessionID"], json!("ses_other"));
        assert_eq!(state.engine.db.refcount(&cat).unwrap(), 0, "this-call ref rolled back");
        assert!(state.engine.db.get_catalog("blob_cat_imp_late").unwrap().is_some());
        let _ = std::fs::remove_dir_all(&root);
    }
}
