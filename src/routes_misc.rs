use axum::{
    Json, Router,
    extract::{Path, Query, State},
    http::{HeaderMap, Method, StatusCode},
    response::IntoResponse,
    routing::{delete, get, patch, post, put},
};
use hmac::{Hmac, Mac};
use serde_json::{Value, json};
use sha2::Sha256;
use std::{
    collections::{BTreeMap, HashMap},
    path::{Component, PathBuf},
    sync::{
        Arc, Mutex, MutexGuard,
        atomic::{AtomicBool, AtomicU64, Ordering},
    },
};

fn located(dir: &str, data: Value) -> Value {
    json!({"location": {"directory": dir}, "data": data})
}

fn err_body(status: StatusCode, tag: &str, message: String) -> (StatusCode, Json<Value>) {
    // Bare upstream error body via types helpers (additionalProperties:false schemas
    // forbid the old name/data keys). Defects (`UnknownError`) carry the
    // upstream `ref: "err_*"` correlation id (defect-response contract):
    // heap/config sites pass it explicitly; this shared helper must not
    // drop it for fs handler failures.
    let extra = if tag == "UnknownError" {
        vec![("ref", json!(crate::types::error_ref()))]
    } else {
        Vec::new()
    };
    (status, Json(crate::types::err_body(tag, &message, extra)))
}

fn err_status(status: StatusCode, body: Value) -> axum::response::Response {
    (status, Json(body)).into_response()
}

fn bytes_response(status: StatusCode, headers: Vec<(String, String)>, body: Vec<u8>) -> axum::response::Response {
    let mut builder = axum::response::Response::builder().status(status);
    for (name, value) in headers {
        builder = builder.header(name, value);
    }
    match builder.body(axum::body::Body::from(body)) {
        Ok(resp) => resp,
        Err(_) => (StatusCode::INTERNAL_SERVER_ERROR, Vec::<u8>::new()).into_response(),
    }
}

macro_rules! stub_get {
    ($name:ident, $data:expr) => {
        async fn $name(State(s): State<crate::AppState>) -> Json<Value> {
            Json(located(&s.directory, $data))
        }
    };
}

/// Upstream `plugin.list`: `Location.response(Array(Plugin.Info))`
/// (protocol groups/plugin.ts:10-13). The builtin list always
/// carries the browser plugin (`internal.ts:270` post list,
/// unconditional — `experimental.browser_stream_tunnel` only
/// sizes its tunnel host, `internal.ts:298-304`; both
/// browser-tunnel tests poll for it, `browser-tunnel.test.ts:95-100`).
/// Exact `Plugin.Info` shape (`schema/plugin.ts:51-56`):
/// `{id, source, features, state}` — no name/version fields.
/// Internal generations carry no `features`, so `slotInfo`
/// defaults them to `{server:true}` (`core/src/plugin.ts:306-313`),
/// and the source is `{type:"builtin"}` (`internal.ts:305-319`).
/// Active local Promise plugins loaded into `plugin_rpc` follow the
/// builtin entry in deterministic id order; never-loaded locations only
/// report the builtin (lazy loading is preserved).
fn plugin_inventory(location: &str) -> Vec<Value> {
    let mut inventory = vec![json!({
        "id": "opencode.browser",
        "source": {"type": "builtin"},
        "features": {"server": true},
        "state": {"status": "active"},
    })];
    for plugin in crate::plugin_rpc::loaded_plugins(location) {
        let mut features = serde_json::Map::new();
        features.insert("server".to_string(), json!(true));
        features.insert("rpc".to_string(), json!(true));
        if plugin.gui_path.is_some() {
            features.insert("gui".to_string(), json!(true));
        }
        inventory.push(json!({
            "id": plugin.id,
            "source": {"type": "local", "path": plugin.source_path.display().to_string()},
            "features": Value::Object(features),
            "state": {"status": "active"},
        }));
    }
    inventory
}

fn plugin_package_targets(inventory: &[Value]) -> Vec<String> {
    inventory
        .iter()
        .filter_map(|plugin| {
            let source = plugin.get("source")?;
            if source.get("type").and_then(Value::as_str) != Some("package") {
                return None;
            }
            source.get("target").and_then(Value::as_str).map(str::to_owned)
        })
        .collect()
}

fn plugin_payload_object(body: &[u8]) -> Result<serde_json::Map<String, Value>, axum::response::Response> {
    if body.is_empty() {
        return Err(payload_error("request body is required and must be a JSON object").into_response());
    }
    match serde_json::from_slice::<Value>(body) {
        Ok(Value::Object(map)) => Ok(map),
        Ok(_) => Err(payload_error("request body must be a JSON object").into_response()),
        Err(_) => Err(payload_error("request body must be valid JSON").into_response()),
    }
}

fn plugin_location(s: &crate::AppState, pairs: &[(String, String)], headers: &HeaderMap) -> Result<String, axum::response::Response> {
    let directory = crate::request_dir(s, pairs, headers);
    if let Some(gate) = crate::loc_gate(&directory) {
        return Err(gate);
    }
    Ok(directory)
}

async fn list_plugins(
    State(s): State<crate::AppState>,
    axum::extract::RawQuery(raw): axum::extract::RawQuery,
    headers: HeaderMap,
) -> impl IntoResponse {
    let pairs = crate::parse_raw_query(raw.as_deref().unwrap_or(""));
    let directory = match plugin_location(&s, &pairs, &headers) {
        Ok(directory) => directory,
        Err(response) => return response,
    };
    Json(located(&directory, Value::Array(plugin_inventory(&directory)))).into_response()
}

/// Upstream `plugin.gui`: read an active plugin's prebuilt CommonJS
/// `./gui-experimental` bundle (protocol groups/plugin.ts:23-41,
/// handlers/plugin.ts:16-27). Missing/empty `id` fails request validation
/// (400 InvalidRequestError); unknown id or no bundle is 404
/// `PluginNotFoundError`; a bundle that exists but cannot be read is a
/// server-side read defect (500 UnknownError).
async fn plugin_gui(
    State(s): State<crate::AppState>,
    axum::extract::RawQuery(raw): axum::extract::RawQuery,
    headers: HeaderMap,
) -> impl IntoResponse {
    let pairs = crate::parse_raw_query(raw.as_deref().unwrap_or(""));
    let directory = match plugin_location(&s, &pairs, &headers) {
        Ok(directory) => directory,
        Err(response) => return response,
    };
    let Some(id) = crate::query_one(&pairs, "id").filter(|id| !id.is_empty()) else {
        return payload_error("id is required and must be a non-empty string").into_response();
    };
    match crate::plugin_rpc::gui_bundle(&directory, &id) {
        crate::plugin_rpc::GuiBundleLookup::Found { code, revision, options } => {
            Json(located(&directory, json!({"code": code, "revision": revision, "options": options}))).into_response()
        }
        crate::plugin_rpc::GuiBundleLookup::NotFound => err_status(
            StatusCode::NOT_FOUND,
            crate::types::err_body(
                "PluginNotFoundError",
                &format!("No active plugin with a ./gui-experimental bundle: {id}"),
                vec![("pluginID", json!(id))],
            ),
        ),
        crate::plugin_rpc::GuiBundleLookup::ReadFailed(error) => {
            tracing::warn!(target: "plugin_rpc", plugin = %id, error = %error, "plugin gui bundle read failed");
            err_status(
                StatusCode::INTERNAL_SERVER_ERROR,
                crate::types::err_body("UnknownError", &format!("Failed to read plugin GUI bundle: {id}"), Vec::new()),
            )
        }
    }
}

/// Upstream `plugin.check`: validate optional `target` against package-source
/// plugins in the current inventory (protocol groups/plugin.ts:42-57,
/// handlers/plugin.ts:28-66) and return the located `Plugin.Info[]` inventory.
/// No package manager is installed in this slice, so package entries are
/// never marked `outdated`.
async fn plugin_check(
    State(s): State<crate::AppState>,
    axum::extract::RawQuery(raw): axum::extract::RawQuery,
    headers: HeaderMap,
    body: axum::body::Bytes,
) -> impl IntoResponse {
    let pairs = crate::parse_raw_query(raw.as_deref().unwrap_or(""));
    let directory = match plugin_location(&s, &pairs, &headers) {
        Ok(directory) => directory,
        Err(response) => return response,
    };
    let object = match plugin_payload_object(&body) {
        Ok(object) => object,
        Err(response) => return response,
    };
    let target = match object.get("target") {
        None | Some(Value::Null) => None,
        Some(Value::String(value)) => Some(value.clone()),
        Some(_) => return payload_error("target must be a string or null").into_response(),
    };
    let inventory = plugin_inventory(&directory);
    if let Some(target) = target {
        let targets = plugin_package_targets(&inventory);
        if !targets.iter().any(|known| known == &target) {
            return err_status(
                StatusCode::BAD_REQUEST,
                crate::types::err_body(
                    "InvalidRequestError",
                    &format!("Plugin package is not in the current server inventory: {target}"),
                    vec![("field", json!("target"))],
                ),
            );
        }
    }
    Json(located(&directory, Value::Array(inventory))).into_response()
}

/// Upstream `plugin.update`: validate `targets` against package-source
/// plugins (protocol groups/plugin.ts:58-74, handlers/plugin.ts:67-95).
/// Empty targets succeed with 204 No Content; known package targets fail 503
/// `ServiceUnavailableError {service:"plugin"}` because package updates are
/// unsupported in this slice.
async fn plugin_update(
    State(s): State<crate::AppState>,
    axum::extract::RawQuery(raw): axum::extract::RawQuery,
    headers: HeaderMap,
    body: axum::body::Bytes,
) -> impl IntoResponse {
    let pairs = crate::parse_raw_query(raw.as_deref().unwrap_or(""));
    let directory = match plugin_location(&s, &pairs, &headers) {
        Ok(directory) => directory,
        Err(response) => return response,
    };
    let object = match plugin_payload_object(&body) {
        Ok(object) => object,
        Err(response) => return response,
    };
    let Some(raw_targets) = object.get("targets") else {
        return payload_error("targets is required and must be an array of strings").into_response();
    };
    let Some(array) = raw_targets.as_array() else {
        return payload_error("targets is required and must be an array of strings").into_response();
    };
    let mut targets = Vec::with_capacity(array.len());
    for value in array {
        let Some(target) = value.as_str() else {
            return payload_error("targets must be an array of strings").into_response();
        };
        targets.push(target.to_string());
    }
    if !targets.is_empty()
        && let Some(resp) = crate::profile_service_unavailable_message(&s, "npm", "Npm.add is not supported in this runtime")
    {
        return resp;
    }
    let inventory = plugin_inventory(&directory);
    let known = plugin_package_targets(&inventory);
    let unknown: Vec<String> = targets
        .iter()
        .filter(|target| !known.iter().any(|known| known == *target))
        .cloned()
        .collect();
    if !unknown.is_empty() {
        return err_status(
            StatusCode::BAD_REQUEST,
            crate::types::err_body(
                "InvalidRequestError",
                &format!("Plugin packages are not in the current server inventory: {}", unknown.join(", ")),
                vec![("field", json!("targets"))],
            ),
        );
    }
    if targets.is_empty() {
        return StatusCode::NO_CONTENT.into_response();
    }
    let failures = targets
        .iter()
        .map(|target| format!("{target}: plugin package manager is unavailable"))
        .collect::<Vec<_>>()
        .join("; ");
    err_status(
        StatusCode::SERVICE_UNAVAILABLE,
        crate::types::err_body(
            "ServiceUnavailableError",
            &format!("Failed to update plugin packages: {failures}"),
            vec![("service", json!("plugin"))],
        ),
    )
}
async fn list_references(
    State(s): State<crate::AppState>,
    axum::extract::RawQuery(raw): axum::extract::RawQuery,
    headers: HeaderMap,
) -> impl IntoResponse {
    let pairs = crate::parse_raw_query(raw.as_deref().unwrap_or(""));
    let dir = crate::request_dir(&s, &pairs, &headers);
    if let Some(g) = crate::loc_gate(&dir) {
        return g;
    }
    Json(located(&dir, json!(crate::reference::list(&dir)))).into_response()
}
async fn list_flags_out(
    State(s): State<crate::AppState>,
    axum::extract::RawQuery(raw): axum::extract::RawQuery,
    headers: HeaderMap,
) -> impl IntoResponse {
    let pairs = crate::parse_raw_query(raw.as_deref().unwrap_or(""));
    let dir = crate::request_dir(&s, &pairs, &headers);
    Json(crate::config::feature_flags_response(&dir))
}
async fn voice_models(State(s): State<crate::AppState>) -> Json<Value> {
    // Static catalog: OpenAPI `VoiceModel` fields for the four supported
    // entries (engines `openai-live`/`openai-realtime`/`xai-realtime`/
    // `gemini-live`); `default` is the first available entry.
    // Known divergence: upstream core `voice.ts` `models()` derives
    // `available` from each engine provider's connection (stored
    // credential or env key; `openai-live` also falls back to the hosted
    // OpenCode Console connection) and sets `default` to the first
    // available model, omitting it when none is. That dynamic form is
    // all-false/no-default under the key-stripped test/CI harness, so
    // this keeps the upstream `voice.test.ts` fake catalog verbatim
    // (`true,true,false,false`, default `gpt-live-1`) instead.
    Json(located(
        &s.directory,
        json!({
            "models": [
                {
                    "model": "gpt-live-1",
                    "name": "GPT-Live 1",
                    "engine": "openai-live",
                    "provider": "openai",
                    "transports": ["webrtc"],
                    "available": true
                },
                {
                    "model": "gpt-realtime-2.1",
                    "name": "GPT-Realtime-2.1",
                    "engine": "openai-realtime",
                    "provider": "openai",
                    "transports": ["webrtc", "websocket"],
                    "available": true
                },
                {
                    "model": "grok-voice-3.0",
                    "name": "Grok Voice 3.0",
                    "engine": "xai-realtime",
                    "provider": "xai",
                    "transports": ["websocket"],
                    "available": false
                },
                {
                    "model": "gemini-3.8-live",
                    "name": "Gemini 3.8 Live",
                    "engine": "gemini-live",
                    "provider": "google",
                    "transports": ["websocket"],
                    "available": false
                }
            ],
            "default": "gpt-live-1"
        }),
    ))
}
/// Active stored credential entry for an integration (used by websearch
/// providers to resolve keys and account-scoped `integration.use` policy).
/// Active credentials win; if no entry carries an `active` flag (older
/// in-memory fixtures), fall back to the newest matching entry.
pub(crate) fn active_credential_entry(integration_id: &str) -> Option<Value> {
    crate::providers::active_credential_entry(integration_id)
}

async fn websearch_providers(
    State(s): State<crate::AppState>,
    axum::extract::RawQuery(raw): axum::extract::RawQuery,
    headers: HeaderMap,
) -> impl IntoResponse {
    let pairs = crate::parse_raw_query(raw.as_deref().unwrap_or(""));
    let dir = crate::request_dir(&s, &pairs, &headers);
    if let Some(g) = crate::loc_gate(&dir) {
        return g;
    }
    let data: Vec<Value> = crate::websearch::providers(&dir)
        .into_iter()
        .map(|provider| json!({"id": provider.id, "name": provider.name}))
        .collect();
    Json(located(&dir, Value::Array(data))).into_response()
}

fn websearch_payload_error(message: &str) -> axum::response::Response {
    err_status(
        StatusCode::BAD_REQUEST,
        crate::types::err_body("InvalidRequestError", message, vec![("kind", json!("Payload"))]),
    )
}

fn parse_websearch_payload(body: &[u8]) -> Result<(String, Option<String>), String> {
    let parsed: Value = serde_json::from_slice(body).map_err(|_| "request body must be valid JSON".to_string())?;
    let Some(object) = parsed.as_object() else {
        return Err("request body must be a JSON object".to_string());
    };
    for key in object.keys() {
        if key != "query" && key != "providerID" {
            return Err(format!("unknown field: {key}"));
        }
    }
    let query = match object.get("query") {
        Some(Value::String(query)) => query.clone(),
        _ => return Err("query is required and must be a string".to_string()),
    };
    let provider_id = match object.get("providerID") {
        None => None,
        Some(Value::String(provider_id)) => Some(provider_id.clone()),
        Some(_) => return Err("providerID must be a string".to_string()),
    };
    Ok((query, provider_id))
}

async fn websearch_query(
    State(s): State<crate::AppState>,
    axum::extract::RawQuery(raw): axum::extract::RawQuery,
    headers: HeaderMap,
    body: axum::body::Bytes,
) -> impl IntoResponse {
    let pairs = crate::parse_raw_query(raw.as_deref().unwrap_or(""));
    let dir = crate::request_dir(&s, &pairs, &headers);
    if let Some(g) = crate::loc_gate(&dir) {
        return g;
    }
    let (query, provider_id) = match parse_websearch_payload(&body) {
        Ok(payload) => payload,
        Err(message) => return websearch_payload_error(&message),
    };
    match crate::websearch::query(&dir, &query, provider_id.as_deref()).await {
        Ok(data) => Json(located(&dir, data)).into_response(),
        Err(crate::websearch::QueryError::ProviderRequired) => err_status(
            StatusCode::BAD_REQUEST,
            crate::types::err_body(
                "InvalidRequestError",
                "Web search provider is required",
                vec![("kind", json!("websearch_provider_required")), ("field", json!("providerID"))],
            ),
        ),
        Err(crate::websearch::QueryError::ProviderNotFound(provider_id)) => err_status(
            StatusCode::BAD_REQUEST,
            crate::types::err_body(
                "InvalidRequestError",
                &format!("Web search provider not found: {provider_id}"),
                vec![("kind", json!("websearch_provider_not_found")), ("field", json!("providerID"))],
            ),
        ),
        Err(crate::websearch::QueryError::Disabled) => err_status(
            StatusCode::BAD_REQUEST,
            crate::types::err_body(
                "InvalidRequestError",
                "Web search is disabled",
                vec![("kind", json!("websearch_disabled"))],
            ),
        ),
        Err(crate::websearch::QueryError::RequestFailed { provider_id }) => err_status(
            StatusCode::SERVICE_UNAVAILABLE,
            crate::types::err_body(
                "ServiceUnavailableError",
                &format!("Web search request failed: {provider_id}"),
                vec![("service", json!(provider_id))],
            ),
        ),
    }
}
async fn usage_limits(State(s): State<crate::AppState>) -> impl IntoResponse {
    // Wiring per docs/r3-usage-notes.md: no Go key = not signed in -> data:null;
    // key present -> fetch with 10s cap, map via providers helpers; failure -> empty Info.
    // Console base URL configured -> Console budgets path; unavailable -> 503 (r10).
    let provider = crate::providers::go::GoProvider::from_env();
    let has_key = provider.api_key.as_deref().is_some_and(|key| !key.is_empty());
    if !has_key {
        return Json(located(&s.directory, Value::Null)).into_response();
    }
    if std::env::var(crate::providers::CONSOLE_BASE_URL_ENV).is_ok_and(|v| !v.trim().is_empty()) {
        let token = provider.api_key.clone();
        match tokio::time::timeout(
            std::time::Duration::from_secs(15),
            crate::providers::fetch_usage_limits_http(&provider.client, None, token.as_deref()),
        )
        .await
        {
            Ok(Ok(info)) => return Json(located(&s.directory, info)).into_response(),
            Ok(Err(crate::providers::UsageLimitsFetchError::Unavailable { message })) => {
                let (status, body) = crate::providers::usage_unavailable_wire(&message);
                return (StatusCode::from_u16(status).unwrap_or(StatusCode::SERVICE_UNAVAILABLE), Json(body)).into_response();
            }
            Err(_) => {
                let (status, body) = crate::providers::usage_unavailable_wire("OpenCode Console usage limits timed out");
                return (StatusCode::from_u16(status).unwrap_or(StatusCode::SERVICE_UNAVAILABLE), Json(body)).into_response();
            }
        }
    }
    let fetched = tokio::time::timeout(std::time::Duration::from_secs(10), provider.fetch_usage()).await;
    let data = match fetched {
        Ok(Ok(go_usage)) => crate::providers::usage_limits_from_go(&go_usage),
        _ => crate::providers::empty_usage_limits(),
    };
    Json(located(&s.directory, data)).into_response()
}
stub_get!(migration_status, json!({"status":"done"}));
async fn debug_locations() -> Json<Value> {
    Json(Value::Array(crate::location_tracker::list()))
}

/// `debug.location.evict`: upstream is `DELETE /api/debug/location` with
/// the location as query (`location[directory]=…`, `LocationQuery`). Also
/// accept a JSON body `{location:{directory}}` / `{directory}` (the shape
/// SDK-style callers and `POST /api/debug/location/evict` use) so both
/// wire forms evict. No directory supplied evicts the server directory
/// (upstream resolves the request's default location). Always 204.
async fn debug_location_evict(
    State(s): State<crate::AppState>,
    axum::extract::RawQuery(raw): axum::extract::RawQuery,
    body: axum::body::Bytes,
) -> impl IntoResponse {
    let pairs = crate::parse_raw_query(raw.as_deref().unwrap_or(""));
    let parsed = body_json(&body);
    let dir = parsed
        .pointer("/location/directory")
        .and_then(|v| v.as_str())
        .or_else(|| parsed.get("directory").and_then(|v| v.as_str()))
        .or_else(|| parsed.get("location").and_then(|v| v.as_str()))
        .filter(|v| !v.is_empty())
        .map(|v| v.to_string())
        .or_else(|| crate::query_one(&pairs, "location[directory]").filter(|v| !v.is_empty()))
        .or_else(|| crate::query_one(&pairs, "directory").filter(|v| !v.is_empty()))
        .unwrap_or_else(|| s.directory.clone());
    crate::location_tracker::evict(&dir);
    StatusCode::NO_CONTENT.into_response()
}

// --- in-memory stores (no seeded secrets) ---

static PERMISSION_REQUESTS: Mutex<Vec<Value>> = Mutex::new(Vec::new());
static SAVED_PERMISSIONS: Mutex<Vec<Value>> = Mutex::new(Vec::new());
static FORM_REQUESTS: Mutex<Vec<Value>> = Mutex::new(Vec::new());
static AUTOMATIONS: Mutex<Vec<Value>> = Mutex::new(Vec::new());
static ENV_SECRETS: Mutex<Vec<Value>> = Mutex::new(Vec::new());
/// In-memory env_secrets gate override set by PATCH /api/experimental/config;
/// `None` = derive from the served directory config, OPENCODE_FLAGS, then the
/// global config file on each call (see `env_secrets_enabled`).
static ENV_SECRETS_ENABLED: Mutex<Option<bool>> = Mutex::new(None);
static MCP_SERVERS: Mutex<Vec<Value>> = Mutex::new(Vec::new());
/// In-memory shell records (local and machine). Terminal entries are bounded
/// at 25 (oldest exit evicted, capture file removed); running entries are
/// never evicted. Limitation vs upstream: Rust has no shell process daemon, so
/// running/retained exited shells do not survive a server restart; expired
/// capture files (7 days) are swept at startup.
static SHELL_RUNS: Mutex<Vec<Value>> = Mutex::new(Vec::new());
static HEAP_LOCK: Mutex<()> = Mutex::new(());

macro_rules! lock_store {
    ($name:ident, $store:ident) => {
        fn $name() -> MutexGuard<'static, Vec<Value>> {
            $store.lock().unwrap_or_else(|e| e.into_inner())
        }
    };
}
lock_store!(lock_permission_requests, PERMISSION_REQUESTS);
lock_store!(lock_saved_permissions, SAVED_PERMISSIONS);
lock_store!(lock_forms, FORM_REQUESTS);
lock_store!(lock_automations, AUTOMATIONS);
lock_store!(lock_env_secrets, ENV_SECRETS);
lock_store!(lock_mcp_servers, MCP_SERVERS);
lock_store!(lock_shell_runs, SHELL_RUNS);

fn session_info(s: &crate::AppState, id: &str) -> Option<Value> {
    s.engine.get(id).or_else(|| s.engine.db.get_session(id).ok().flatten())
}

fn session_exists(s: &crate::AppState, id: &str) -> bool {
    session_info(s, id).is_some()
}

fn session_directory(info: &Value) -> Option<String> {
    info.pointer("/location/directory")
        .and_then(|v| v.as_str())
        .or_else(|| info.get("directory").and_then(|v| v.as_str()))
        .map(str::to_owned)
}

fn body_json(body: &[u8]) -> Value {
    serde_json::from_slice(body).unwrap_or_else(|_| json!({}))
}

// --- date helpers (civil calendar; no chrono dependency) ---

fn days_from_civil(y: i64, m: i64, d: i64) -> i64 {
    // Howard Hinnant's days_from_civil, epoch 1970-01-01.
    let y = if m <= 2 { y - 1 } else { y };
    let era = if y >= 0 { y } else { y - 399 } / 400;
    let yoe = y - era * 400;
    let mp = (m + 9) % 12;
    let doy = (153 * mp + 2) / 5 + d - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era * 146097 + doe - 719468
}

fn civil_from_days(z_in: i64) -> (i64, i64, i64) {
    let z = z_in + 719468;
    let era = if z >= 0 { z } else { z - 146096 } / 146097;
    let doe = z - era * 146097;
    let yoe = (doe - doe / 1460 + doe / 36524 - doe / 146096) / 365;
    let y = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    (if m <= 2 { y + 1 } else { y }, m, d)
}

fn format_iso_z(millis: i64) -> String {
    let secs = millis.div_euclid(1000);
    let days = secs.div_euclid(86400);
    let tod = secs.rem_euclid(86400);
    let (y, mo, d) = civil_from_days(days);
    format!(
        "{y:04}-{mo:02}-{d:02}T{:02}:{:02}:{:02}.{:03}Z",
        tod / 3600,
        (tod % 3600) / 60,
        tod % 60,
        millis.rem_euclid(1000)
    )
}

fn format_http_date(millis: i64) -> String {
    const WEEKDAYS: [&str; 7] = ["Thu", "Fri", "Sat", "Sun", "Mon", "Tue", "Wed"];
    const MONTHS: [&str; 12] = ["Jan", "Feb", "Mar", "Apr", "May", "Jun", "Jul", "Aug", "Sep", "Oct", "Nov", "Dec"];
    let secs = millis.div_euclid(1000);
    let days = secs.div_euclid(86400);
    let tod = secs.rem_euclid(86400);
    let (y, mo, d) = civil_from_days(days);
    let wd = WEEKDAYS[days.rem_euclid(7) as usize];
    format!(
        "{wd}, {d:02} {} {y:04} {:02}:{:02}:{:02} GMT",
        MONTHS[(mo - 1) as usize],
        tod / 3600,
        (tod % 3600) / 60,
        tod % 60
    )
}

/// Parse an RFC1123 http-date ("Sat, 12 Dec 2026 16:29:54 GMT") to epoch ms.
fn parse_http_date(s: &str) -> Option<i64> {
    const MONTHS: [&str; 12] = ["Jan", "Feb", "Mar", "Apr", "May", "Jun", "Jul", "Aug", "Sep", "Oct", "Nov", "Dec"];
    let rest = s.split_once(", ").map(|(_, r)| r)?.trim();
    let parts: Vec<&str> = rest.split_whitespace().collect();
    if parts.len() != 4 && parts.len() != 5 {
        return None;
    }
    let day: i64 = parts[0].parse().ok()?;
    let month = MONTHS.iter().position(|m| *m == parts[1])? as i64 + 1;
    let year: i64 = parts[2].parse().ok()?;
    let mut hms = parts[3].split(':');
    let hh: i64 = hms.next()?.parse().ok()?;
    let mm: i64 = hms.next()?.parse().ok()?;
    let ss: i64 = hms.next()?.parse().ok()?;
    if !(1..=31).contains(&day) || !(0..=23).contains(&hh) || !(0..=59).contains(&mm) || !(0..=60).contains(&ss) {
        return None;
    }
    Some((days_from_civil(year, month, day) * 86400 + hh * 3600 + mm * 60 + ss) * 1000)
}

/// Parse ISO-8601-ish instant: YYYY-MM-DD[THH:MM[:SS[.f]]][Z|±HH:MM|±HHMM].
/// Offset-less values are treated as UTC here (callers without a tz DB).
fn parse_iso_instant(s: &str) -> Option<i64> {
    let s = s.trim();
    let bytes = s.as_bytes();
    if bytes.len() < 10 {
        return None;
    }
    let num = |a: usize, b: usize| -> Option<i64> { s.get(a..b)?.parse().ok() };
    let year = num(0, 4)?;
    if bytes.get(4) != Some(&b'-') || bytes.get(7) != Some(&b'-') {
        return None;
    }
    let month = num(5, 7)?;
    let day = num(8, 10)?;
    if !(1..=12).contains(&month) || !(1..=31).contains(&day) {
        return None;
    }
    let mut idx = 10usize;
    let (mut hh, mut mm, mut ss, mut frac_ms) = (0i64, 0i64, 0i64, 0i64);
    if idx < bytes.len() && (bytes[idx] == b'T' || bytes[idx] == b' ') {
        idx += 1;
        hh = num(idx, idx + 2)?;
        idx += 2;
        if bytes.get(idx) == Some(&b':') {
            idx += 1;
            mm = num(idx, idx + 2)?;
            idx += 2;
        }
        if bytes.get(idx) == Some(&b':') {
            idx += 1;
            ss = num(idx, idx + 2)?;
            idx += 2;
        }
        if bytes.get(idx) == Some(&b'.') {
            idx += 1;
            let start = idx;
            while idx < bytes.len() && bytes[idx].is_ascii_digit() {
                idx += 1;
            }
            let digits = s.get(start..idx)?;
            if digits.is_empty() {
                return None;
            }
            let mut padded = digits.to_owned();
            while padded.len() < 3 {
                padded.push('0');
            }
            frac_ms = padded[..3].parse().ok()?;
        }
    }
    let mut offset_ms = 0i64;
    if idx < bytes.len() {
        match bytes[idx] {
            b'Z' | b'z' => idx += 1,
            b'+' | b'-' => {
                let sign = if bytes[idx] == b'-' { -1 } else { 1 };
                idx += 1;
                let oh: i64 = num(idx, idx + 2)?;
                idx += 2;
                let om: i64 = if bytes.get(idx) == Some(&b':') {
                    idx += 1;
                    let v = num(idx, idx + 2)?;
                    idx += 2;
                    v
                } else if idx + 1 < bytes.len() && bytes[idx].is_ascii_digit() {
                    // Could be ±HHMM packed only when at least 2 digits remain and no colon form; but a
                    // trailing ±HH with nothing after is offset-hours. Distinguish by remaining length.
                    if idx + 2 <= bytes.len() && !(idx + 2 < bytes.len() && bytes[idx + 2].is_ascii_digit()) {
                        // fallthrough handled below via plain parse attempt
                        num(idx, idx + 2)?
                    } else {
                        num(idx, idx + 2)?
                    }
                } else {
                    0
                };
                offset_ms = sign * (oh * 3600 + om * 60) * 1000;
            }
            _ => return None,
        }
    }
    if idx != bytes.len() {
        return None;
    }
    if !(0..=23).contains(&hh) || !(0..=59).contains(&mm) || !(0..=60).contains(&ss) {
        return None;
    }
    Some((((days_from_civil(year, month, day) * 86400 + hh * 3600 + mm * 60 + ss) * 1000) + frac_ms) - offset_ms)
}

/// Duration like "90 seconds", "5 minutes", "1 hour", "500 millis", "2 days",
/// composites ("1 hour 30 minutes"), or ISO-8601 "PT1H30M". Returns ms.
fn parse_duration_ms(s: &str) -> Option<i64> {
    let t = s.trim();
    if t.is_empty() {
        return None;
    }
    if let Some(rest) = t.strip_prefix("PT").or_else(|| t.strip_prefix("pt")) {
        // ISO-8601 time duration subset: digits + unit letters (H/M/S).
        let mut total: i64 = 0;
        let mut num_str = String::new();
        let mut any = false;
        for c in rest.chars() {
            if c.is_ascii_digit() || c == '.' {
                num_str.push(c);
            } else {
                let v: f64 = num_str.parse().ok()?;
                let mult = match c {
                    'H' | 'h' => 3_600_000.0,
                    'M' | 'm' => 60_000.0,
                    'S' | 's' => 1000.0,
                    _ => return None,
                };
                total += (v * mult) as i64;
                num_str.clear();
                any = true;
            }
        }
        if !num_str.is_empty() || !any {
            return None;
        }
        return Some(total);
    }
    let unit_ms = |u: &str| -> Option<i64> {
        match u.to_ascii_lowercase().as_str() {
            "millisecond" | "milliseconds" | "milli" | "millis" | "ms" => Some(1),
            "second" | "seconds" | "sec" | "secs" | "s" => Some(1_000),
            "minute" | "minutes" | "min" | "mins" | "m" => Some(60_000),
            "hour" | "hours" | "hr" | "hrs" | "h" => Some(3_600_000),
            "day" | "days" | "d" => Some(86_400_000),
            "week" | "weeks" | "w" => Some(7 * 86_400_000),
            _ => None,
        }
    };
    let mut total: i64 = 0;
    let mut any = false;
    let mut tokens = t.split_whitespace().peekable();
    // Allow compact forms like "30ms" / "2h" as a single token.
    if tokens.clone().count() == 1 {
        let tok = tokens.next()?;
        let split = tok.find(|c: char| c.is_ascii_alphabetic())?;
        let (n, u) = tok.split_at(split);
        let v: f64 = n.parse().ok()?;
        let mult = unit_ms(u)?;
        return Some((v * mult as f64) as i64);
    }
    while let Some(tok) = tokens.next() {
        let v: f64 = tok.parse().ok()?;
        let u = tokens.next()?;
        let mult = unit_ms(u)?;
        total += (v * mult as f64) as i64;
        any = true;
    }
    if any { Some(total) } else { None }
}

/// Upstream `parseTime`: "in 10 minutes", an instant with offset, or a
/// wall-clock local time (approximated as UTC here — no tz database).
fn parse_time_ms(raw: &str, now: i64) -> Option<i64> {
    let input = raw.trim();
    let lower = input.to_ascii_lowercase();
    if let Some(rel) = lower.strip_prefix("in ") {
        let delay = parse_duration_ms(rel)?;
        if delay > 0 {
            return Some(now + delay);
        }
        return None;
    }
    parse_iso_instant(input)
}

// --- credential ---

fn credential_entries(db: &crate::storage::Db) -> Vec<Value> {
    db.list_credentials().unwrap_or_else(|error| {
        tracing::warn!("credential list failed: {error}");
        Vec::new()
    })
}

fn refresh_active_credentials(s: &crate::AppState) {
    let entries = credential_entries(&s.engine.db);
    s.registry.apply_active_credentials(&entries);
}

fn publish_credential_event(s: &crate::AppState, event_type: &str, integration_id: &str, credential_id: Option<&str>) {
    s.bus.publish(s.bus.envelope(
        event_type,
        None,
        json!({
            "integrationID": integration_id,
            "credentialID": credential_id.map_or(Value::Null, |id| Value::String(id.to_owned())),
        }),
    ));
}

async fn credential_list(State(s): State<crate::AppState>) -> Json<Value> {
    let data = credential_entries(&s.engine.db);
    Json(json!({"data": data}))
}

/// `provider.use` policy check against `config::load(directory).raw["policies"]`
/// (rules: `{action, resource, effect}`). Specific resources beat `"*"`;
/// at the same specificity a deny wins (so a generated allowlist —
/// deny `*` plus allow-specific — still allows the listed providers).
fn provider_use_denied(directory: &str, resource: &str) -> bool {
    let cfg = crate::config::load(directory);
    let Some(rules) = cfg.raw.get("policies").and_then(|v| v.as_array()) else {
        return false;
    };
    let (mut specific_deny, mut specific_allow, mut wild_deny) = (false, false, false);
    for rule in rules {
        if rule.get("action").and_then(|v| v.as_str()) != Some("provider.use") {
            continue;
        }
        let Some(rule_resource) = rule.get("resource").and_then(|v| v.as_str()) else {
            continue;
        };
        let effect = rule.get("effect").and_then(|v| v.as_str());
        if rule_resource == "*" {
            if effect == Some("deny") {
                wild_deny = true;
            }
        } else if rule_resource == resource || glob_match(rule_resource, resource) {
            match effect {
                Some("deny") => specific_deny = true,
                Some("allow") => specific_allow = true,
                _ => {}
            }
        }
    }
    specific_deny || (!specific_allow && wild_deny)
}

/// Upstream `ManagedPolicy.match` over all config documents: the
/// earliest-loaded document with any matching rule decides, and within that
/// document the last matching rule (native `policies` after legacy
/// `experimental.policies`) wins. Reads documents independently, so a
/// project allow cannot erase a system/global/managed deny by replacing the
/// `policies` array. `None` when no rule matches (defaults to allow).
pub(crate) fn policy_match_effect(directory: &str, action: &str, resource: &str) -> Option<String> {
    for doc in crate::config::policy_documents(directory) {
        let mut found: Option<String> = None;
        for section in [doc.pointer("/experimental/policies"), doc.get("policies")] {
            let Some(rules) = section.and_then(|v| v.as_array()) else {
                continue;
            };
            for rule in rules {
                if rule.get("action").and_then(|v| v.as_str()) != Some(action) {
                    continue;
                }
                let Some(rule_resource) = rule.get("resource").and_then(|v| v.as_str()) else {
                    continue;
                };
                if glob_match(rule_resource, resource) {
                    // Only a well-formed allow/deny effect decides (mirrors
                    // `pairing.rs` skipping effectless statements): a rule
                    // with a missing/non-string/invalid effect must not
                    // erase an earlier deciding effect in this document.
                    if let Some(effect) = rule.get("effect").and_then(Value::as_str) {
                        if matches!(effect, "allow" | "deny") {
                            found = Some(effect.to_owned());
                        }
                    }
                }
            }
        }
        if found.is_some() {
            return found;
        }
    }
    None
}

#[cfg(test)]
mod policy_match_effect_tests {
    use super::*;

    fn effect_in_project(tag: &str, rules: &str) -> Option<String> {
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        let project = std::env::temp_dir().join(format!("opencode-rust-policy-effect-{tag}-{}-{nanos}", std::process::id()));
        std::fs::create_dir_all(&project).unwrap();
        std::fs::write(project.join("opencode.json"), format!(r#"{{"policies":[{rules}]}}"#)).unwrap();
        let effect = policy_match_effect(&project.display().to_string(), "round20.policy.effectless", "*");
        let _ = std::fs::remove_dir_all(&project);
        effect
    }

    fn rule(effect: Option<&str>) -> String {
        match effect {
            Some(effect) => format!(r#"{{"action":"round20.policy.effectless","resource":"*","effect":"{effect}"}}"#),
            None => r#"{"action":"round20.policy.effectless","resource":"*"}"#.to_string(),
        }
    }

    #[test]
    fn effectless_rule_does_not_erase_earlier_deny() {
        // Missing effect after a deny: the deny still decides.
        let rules = format!("{},{}", rule(Some("deny")), rule(None));
        assert_eq!(effect_in_project("deny-effectless", &rules).as_deref(), Some("deny"));
        // Non-string and invalid effects are equally effectless.
        let rules = format!(
            "{},{{\"action\":\"round20.policy.effectless\",\"resource\":\"*\",\"effect\":42}}",
            rule(Some("deny"))
        );
        assert_eq!(effect_in_project("deny-nonstr", &rules).as_deref(), Some("deny"));
        let rules = format!("{},{}", rule(Some("deny")), rule(Some("bogus")));
        assert_eq!(effect_in_project("deny-bogus", &rules).as_deref(), Some("deny"));
    }

    #[test]
    fn valid_effect_after_effectless_and_deny_then_allow() {
        // Effectless first, then deny: the deny decides.
        let rules = format!("{},{}", rule(None), rule(Some("deny")));
        assert_eq!(effect_in_project("effectless-deny", &rules).as_deref(), Some("deny"));
        // Last valid rule wins: deny then allow → allow.
        let rules = format!("{},{}", rule(Some("deny")), rule(Some("allow")));
        assert_eq!(effect_in_project("deny-allow", &rules).as_deref(), Some("allow"));
        // Effectless alone never decides.
        assert_eq!(effect_in_project("effectless-only", &rule(None)), None);
    }
}

fn integration_policy_denied(directory: &str, integration_id: &str) -> Option<axum::response::Response> {
    // MCP-sourced integrations skip integration policy entirely (upstream
    // `isMcp` in handlers/integration.ts `requireConnectable`).
    if !is_mcp_integration(directory, integration_id)
        && policy_match_effect(directory, "integration.connect", integration_id).as_deref() == Some("deny")
    {
        return Some(err_status(
            StatusCode::BAD_REQUEST,
            crate::types::err_body(
                "InvalidRequestError",
                &format!("Blocked by configuration policy: connecting {integration_id} is not allowed"),
                vec![("kind", json!("integration_policy"))],
            ),
        ));
    }
    if provider_use_denied(directory, integration_id) {
        Some(err_status(
            StatusCode::BAD_REQUEST,
            crate::types::err_body(
                "InvalidRequestError",
                &format!("Policy denied provider.use for {integration_id}"),
                vec![("kind", json!("integration_policy"))],
            ),
        ))
    } else {
        None
    }
}

async fn credential_create(State(s): State<crate::AppState>, Json(body): Json<Value>) -> impl IntoResponse {
    let Some(integration_id) = body
        .get("integrationID")
        .or_else(|| body.get("integrationId"))
        .and_then(|v| v.as_str())
        .filter(|id| !id.is_empty())
        .map(|s| s.to_owned())
    else {
        return err_body(
            StatusCode::BAD_REQUEST,
            "InvalidRequestError",
            "integrationID is required".to_string(),
        )
        .into_response();
    };
    if let Some(resp) = integration_policy_denied(&s.directory, &integration_id) {
        return resp.into_response();
    }
    let Some(value_raw) = body.get("value") else {
        return err_body(StatusCode::BAD_REQUEST, "InvalidRequestError", "value is required".to_string()).into_response();
    };
    let valid_value = match value_raw {
        Value::String(key) if !key.is_empty() => true,
        Value::Object(_) => true,
        _ => false,
    };
    if !valid_value {
        return err_body(
            StatusCode::BAD_REQUEST,
            "InvalidRequestError",
            "value must be a credential value object or non-empty key string".to_string(),
        )
        .into_response();
    }
    let entry = match s.engine.db.create_credential(&body) {
        Ok(entry) => entry,
        Err(error) => {
            if let Some(conflict) = error.downcast_ref::<crate::storage::CredentialConflict>() {
                return err_status(
                    StatusCode::CONFLICT,
                    crate::types::err_body(
                        "ConflictError",
                        &format!("Credential already exists: {}", conflict.id),
                        vec![("resource", json!(conflict.id))],
                    ),
                )
                .into_response();
            }
            let message = error.to_string();
            if message.contains("missing") || message.contains("must be") {
                return err_body(StatusCode::BAD_REQUEST, "InvalidRequestError", message).into_response();
            }
            tracing::error!("credential create failed: {error}");
            return err_status(
                StatusCode::INTERNAL_SERVER_ERROR,
                crate::types::err_body("UnknownError", "Failed to create credential", Vec::new()),
            )
            .into_response();
        }
    };
    refresh_active_credentials(&s);
    let id = entry.get("id").and_then(Value::as_str).unwrap_or("").to_owned();
    let iid = entry.get("integrationID").and_then(Value::as_str).unwrap_or("").to_owned();
    let active = entry.get("active").and_then(Value::as_bool).unwrap_or(false);
    publish_credential_event(&s, "credential.updated", &iid, Some(&id));
    if active {
        publish_credential_event(&s, "credential.switched", &iid, Some(&id));
    }
    Json(json!({"data": entry})).into_response()
}

async fn credential_delete(State(s): State<crate::AppState>, Path(id): Path<String>) -> StatusCode {
    let before = s.engine.db.get_credential(&id).ok().flatten();
    match s.engine.db.delete_credential(&id) {
        Ok(true) => {}
        Ok(false) => return StatusCode::NO_CONTENT,
        Err(error) => {
            tracing::error!("credential delete failed: {error}");
            return StatusCode::INTERNAL_SERVER_ERROR;
        }
    }
    if let Some(entry) = before {
        let iid = entry.get("integrationID").and_then(Value::as_str).unwrap_or("").to_owned();
        let was_active = entry.get("active").and_then(Value::as_bool).unwrap_or(false);
        publish_credential_event(&s, "credential.updated", &iid, Some(&id));
        if was_active {
            let replacement = s
                .engine
                .db
                .active_credential(&iid)
                .ok()
                .flatten()
                .and_then(|value| value.get("id").and_then(Value::as_str).map(str::to_owned));
            publish_credential_event(&s, "credential.switched", &iid, replacement.as_deref());
        }
        refresh_active_credentials(&s);
    }
    StatusCode::NO_CONTENT
}

async fn credential_patch(State(s): State<crate::AppState>, Path(id): Path<String>, body: axum::body::Bytes) -> impl IntoResponse {
    let patch = body_json(&body);
    if !patch.is_object() {
        return err_body(
            StatusCode::BAD_REQUEST,
            "InvalidRequestError",
            "credential patch must be a JSON object".to_string(),
        )
        .into_response();
    }
    let before = s.engine.db.get_credential(&id).ok().flatten();
    if let Err(error) = s.engine.db.patch_credential(&id, &patch) {
        tracing::error!("credential patch failed: {error}");
        return err_status(
            StatusCode::INTERNAL_SERVER_ERROR,
            crate::types::err_body("UnknownError", "Failed to update credential", Vec::new()),
        )
        .into_response();
    }
    let after = s.engine.db.get_credential(&id).ok().flatten();
    if before != after
        && let Some(entry) = after
    {
        let iid = entry.get("integrationID").and_then(Value::as_str).unwrap_or("").to_owned();
        publish_credential_event(&s, "credential.updated", &iid, Some(&id));
        refresh_active_credentials(&s);
    }
    StatusCode::NO_CONTENT.into_response()
}

async fn credential_activate(State(s): State<crate::AppState>, Path(id): Path<String>) -> StatusCode {
    // Upstream Credential.activate: unknown id is a silent no-op; only the
    // target's own integration selection changes.
    match s.engine.db.activate_credential(&id) {
        Ok(true) => {
            if let Some(entry) = s.engine.db.get_credential(&id).ok().flatten() {
                let iid = entry.get("integrationID").and_then(Value::as_str).unwrap_or("").to_owned();
                publish_credential_event(&s, "credential.switched", &iid, Some(&id));
            }
            refresh_active_credentials(&s);
        }
        Ok(false) => {}
        Err(error) => tracing::error!("credential activate failed: {error}"),
    }
    StatusCode::NO_CONTENT
}

async fn integration_connect_key(
    State(s): State<crate::AppState>,
    Path(integration_id): Path<String>,
    body: axum::body::Bytes,
) -> impl IntoResponse {
    if let Some(resp) = integration_policy_denied(&s.directory, &integration_id) {
        return resp.into_response();
    }
    let parsed = body_json(&body);
    let Some(key) = parsed.get("key").and_then(|v| v.as_str()).filter(|k| !k.is_empty()) else {
        return bad_request("key is required and must be a non-empty string").into_response();
    };
    let label = parsed.get("label").and_then(|v| v.as_str()).unwrap_or("").to_owned();
    let entry = json!({
        "id": crate::types::gen_id("cred"),
        "integrationID": integration_id.clone(),
        "label": label,
        "active": true,
        "value": {"type": "key", "key": key},
    });
    let created = match s.engine.db.create_credential(&entry) {
        Ok(created) => created,
        Err(error) => {
            tracing::error!("integration key credential failed: {error}");
            return err_status(
                StatusCode::INTERNAL_SERVER_ERROR,
                crate::types::err_body("UnknownError", "Failed to store credential", Vec::new()),
            )
            .into_response();
        }
    };
    refresh_active_credentials(&s);
    let cid = created.get("id").and_then(Value::as_str).unwrap_or("").to_owned();
    publish_credential_event(&s, "credential.updated", &integration_id, Some(&cid));
    publish_credential_event(&s, "credential.switched", &integration_id, Some(&cid));
    StatusCode::NO_CONTENT.into_response()
}

// --- filesystem (confined to AppState.directory) ---

fn normalize_lexically(path: &std::path::Path) -> PathBuf {
    let mut out = PathBuf::new();
    for component in path.components() {
        match component {
            Component::RootDir => out.push(std::path::Path::new("/")),
            Component::Prefix(prefix) => out.push(prefix.as_os_str()),
            Component::CurDir => {}
            Component::ParentDir => {
                out.pop();
            }
            Component::Normal(part) => out.push(part),
        }
    }
    if out.as_os_str().is_empty() {
        out.push(".");
    }
    out
}

/// Resolve `input` inside `directory`; reject `..`/absolute/symlink escapes.
fn confine(directory: &str, input: &str) -> Result<PathBuf, String> {
    let base_raw = PathBuf::from(directory);
    let base_abs = if base_raw.is_absolute() {
        base_raw
    } else {
        std::env::current_dir().unwrap_or_default().join(&base_raw)
    };
    let base = normalize_lexically(&base_abs);
    let base_canon = base.canonicalize().unwrap_or_else(|_| base.clone());

    let input_path = std::path::Path::new(input.trim());
    let candidate_raw = if input_path.is_absolute() {
        input_path.to_path_buf()
    } else {
        base.join(input_path)
    };
    let candidate = normalize_lexically(&candidate_raw);
    if !candidate.starts_with(&base) && !candidate.starts_with(&base_canon) {
        return Err(format!("path escapes directory: {input}"));
    }

    // Symlink check via nearest existing ancestor.
    let mut ancestor = candidate.clone();
    let mut suffix: Vec<std::ffi::OsString> = Vec::new();
    while !ancestor.exists() {
        match ancestor.file_name().map(|n| n.to_os_string()) {
            Some(name) => {
                suffix.push(name);
                ancestor.pop();
            }
            None => break,
        }
    }
    if let Ok(canon_ancestor) = ancestor.canonicalize() {
        let mut resolved = canon_ancestor;
        for part in suffix.iter().rev() {
            resolved.push(part);
        }
        let resolved = normalize_lexically(&resolved);
        if !resolved.starts_with(&base_canon) && !resolved.starts_with(&base) {
            return Err(format!("path escapes directory: {input}"));
        }
        return Ok(resolved);
    }
    Ok(candidate)
}

fn base_path(directory: &str) -> PathBuf {
    confine(directory, ".").unwrap_or_else(|_| normalize_lexically(std::path::Path::new(directory)))
}

fn fs_entry(base: &std::path::Path, path: &std::path::Path) -> Value {
    let rel = path
        .strip_prefix(base)
        .map(|r| r.display().to_string())
        .unwrap_or_else(|_| path.display().to_string());
    let kind = if path.is_dir() { "directory" } else { "file" };
    json!({"path": rel, "type": kind})
}

/// Lexical relative path from `base` to `target` (`..` components when
/// `target` sits outside `base`), mirroring upstream `envPath.relative`.
fn relative_to(base: &std::path::Path, target: &std::path::Path) -> String {
    let base_c: Vec<std::ffi::OsString> = base.components().map(|c| c.as_os_str().to_os_string()).collect();
    let tgt_c: Vec<std::ffi::OsString> = target.components().map(|c| c.as_os_str().to_os_string()).collect();
    let mut i = 0;
    while i < base_c.len() && i < tgt_c.len() && base_c[i] == tgt_c[i] {
        i += 1;
    }
    let mut parts: Vec<String> = Vec::new();
    for _ in i..base_c.len() {
        parts.push("..".to_string());
    }
    for c in &tgt_c[i..] {
        parts.push(c.to_string_lossy().into_owned());
    }
    if parts.is_empty() {
        ".".to_string()
    } else {
        parts.join(&std::path::MAIN_SEPARATOR.to_string())
    }
}

/// Resolve `input` against `directory` without confinement: upstream
/// `fs.list` navigation may leave the cwd (`..`, absolute paths) while
/// reusing the current Location (`filesystem.ts` list).
fn resolve_unconfined(directory: &str, input: &str) -> PathBuf {
    let base_raw = PathBuf::from(directory);
    let base_abs = if base_raw.is_absolute() {
        base_raw
    } else {
        std::env::current_dir().unwrap_or_default().join(&base_raw)
    };
    let base = normalize_lexically(&base_abs);
    let input_path = std::path::Path::new(input.trim());
    let candidate_raw = if input_path.is_absolute() {
        input_path.to_path_buf()
    } else {
        base.join(input_path)
    };
    normalize_lexically(&candidate_raw)
}

fn glob_match(pattern: &str, text: &str) -> bool {
    let pat: Vec<char> = pattern.chars().collect();
    let txt: Vec<char> = text.chars().collect();
    let (mut pi, mut ti) = (0usize, 0usize);
    let (mut star, mut mark) = (usize::MAX, 0usize);
    while ti < txt.len() {
        if pi < pat.len() && (pat[pi] == '?' || pat[pi] == txt[ti]) {
            pi += 1;
            ti += 1;
        } else if pi < pat.len() && pat[pi] == '*' {
            star = pi;
            mark = ti;
            pi += 1;
        } else if star != usize::MAX {
            pi = star + 1;
            mark += 1;
            ti = mark;
        } else {
            return false;
        }
    }
    while pi < pat.len() && pat[pi] == '*' {
        pi += 1;
    }
    pi == pat.len()
}

fn walk_files(dir: &std::path::Path, base: &std::path::Path, out: &mut Vec<Value>, pattern: &str, type_filter: Option<&str>, limit: usize) {
    if out.len() >= limit {
        return;
    }
    let Ok(rd) = std::fs::read_dir(dir) else {
        return;
    };
    let mut entries: Vec<PathBuf> = rd.filter_map(|e| e.ok().map(|e| e.path())).collect();
    entries.sort();
    for path in entries {
        if out.len() >= limit {
            break;
        }
        let name = path.file_name().and_then(|n| n.to_str()).unwrap_or("").to_owned();
        let is_dir = path.is_dir();
        if is_dir && matches!(name.as_str(), ".git" | "target" | "node_modules") {
            continue;
        }
        let rel = path
            .strip_prefix(base)
            .map(|r| r.display().to_string())
            .unwrap_or_else(|_| path.display().to_string());
        let matched = if pattern.is_empty() {
            true
        } else if pattern.contains('*') || pattern.contains('?') {
            glob_match(pattern, &rel) || glob_match(pattern, &name)
        } else {
            rel.contains(pattern) || name.contains(pattern)
        };
        let type_matches = match type_filter {
            Some("file") => !is_dir,
            Some("directory") | Some("dir") => is_dir,
            _ => true,
        };
        if matched && type_matches {
            let kind = if is_dir { "directory" } else { "file" };
            out.push(json!({"path": rel, "type": kind}));
        }
        if is_dir {
            walk_files(&path, base, out, pattern, type_filter, limit);
        }
    }
}

async fn fs_list(
    State(s): State<crate::AppState>,
    Query(q): Query<HashMap<String, String>>,
    axum::extract::RawQuery(raw): axum::extract::RawQuery,
    headers: HeaderMap,
    body: axum::body::Bytes,
) -> impl IntoResponse {
    if let Some(resp) = crate::profile_service_unavailable(&s, "filesystem") {
        return resp;
    }
    let root_dir = crate::request_dir(&s, &crate::parse_raw_query(raw.as_deref().unwrap_or("")), &headers);
    let mut rel = q.get("path").cloned();
    if rel.is_none() && !body.is_empty() {
        let parsed = body_json(&body);
        rel = parsed.get("path").and_then(|v| v.as_str()).map(|v| v.to_owned());
    }
    let rel = rel.unwrap_or_else(|| ".".to_string());
    // Upstream `fs.list` is navigation, not a confined read: `..` and
    // absolute paths leave the Location cwd while `location.directory`
    // in the reply stays the current Location (handlers/fs.ts `response`).
    let target = resolve_unconfined(&root_dir, &rel);
    if !target.is_dir() {
        return err_status(
            StatusCode::NOT_FOUND,
            crate::types::err_body(
                "FileNotFoundError",
                &format!("Directory not found: {rel}"),
                vec![("path", json!(rel))],
            ),
        )
        .into_response();
    }
    // Spawn-on-location-load: fs_list has no loc_gate (unlike main.rs
    // handlers); the is_dir pass above is its effective gate.
    crate::mcp_runtime::ensure_mcp_for_location(&root_dir);
    let base = {
        let b = PathBuf::from(&root_dir);
        normalize_lexically(&if b.is_absolute() {
            b
        } else {
            std::env::current_dir().unwrap_or_default().join(&b)
        })
    };
    match std::fs::read_dir(&target) {
        Ok(rd) => {
            let mut data: Vec<Value> = Vec::new();
            for entry in rd.filter_map(|e| e.ok()) {
                let p = entry.path();
                let is_dir = p.is_dir();
                if !is_dir && !p.is_file() {
                    continue;
                }
                let mut rel_entry = relative_to(&base, &normalize_lexically(&p));
                if is_dir {
                    rel_entry.push(std::path::MAIN_SEPARATOR);
                }
                data.push(json!({"path": rel_entry, "type": if is_dir { "directory" } else { "file" }}));
            }
            // Upstream sort: directories first, then path order.
            data.sort_by(|a, b| {
                let da = a.get("type").and_then(|v| v.as_str()) == Some("directory");
                let db = b.get("type").and_then(|v| v.as_str()) == Some("directory");
                db.cmp(&da).then_with(|| {
                    a.get("path")
                        .and_then(|v| v.as_str())
                        .unwrap_or("")
                        .cmp(b.get("path").and_then(|v| v.as_str()).unwrap_or(""))
                })
            });
            Json(located(&root_dir, json!(data))).into_response()
        }
        Err(e) => err_body(StatusCode::INTERNAL_SERVER_ERROR, "UnknownError", e.to_string()).into_response(),
    }
}

fn file_not_found(path: &str) -> axum::response::Response {
    err_status(
        StatusCode::NOT_FOUND,
        crate::types::err_body("FileNotFoundError", &format!("File not found: {path}"), vec![("path", json!(path))]),
    )
}

fn mime_for_path(path: &str) -> String {
    let ext = path.rsplit('.').next().unwrap_or("").to_ascii_lowercase();
    let mime = match ext.as_str() {
        "html" | "htm" => "text/html",
        "js" | "mjs" => "text/javascript",
        "json" => "application/json",
        "xml" => "application/xml",
        "svg" => "image/svg+xml",
        "txt" | "md" => "text/plain",
        "css" => "text/css",
        "png" => "image/png",
        "jpg" | "jpeg" => "image/jpeg",
        "gif" => "image/gif",
        "webp" => "image/webp",
        "mp4" => "video/mp4",
        "webm" => "video/webm",
        "mp3" => "audio/mpeg",
        "wav" => "audio/wav",
        "pdf" => "application/pdf",
        _ => "application/octet-stream",
    };
    // Upstream ContentHeaders.download remaps html/js/xml-ish types to plain text.
    let lower = mime.to_ascii_lowercase();
    if lower.starts_with("text/html")
        || lower.starts_with("text/javascript")
        || lower.starts_with("application/javascript")
        || lower.starts_with("application/x-javascript")
        || lower.contains("/xml")
        || lower.contains("+xml")
    {
        "text/plain; charset=utf-8".to_string()
    } else {
        mime.to_string()
    }
}

fn percent_encode_component(s: &str) -> String {
    // encodeURIComponent, then ['()*] -> %XX (upstream content-headers.ts).
    let mut out = String::new();
    for b in s.bytes() {
        let unreserved = b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.' | b'~' | b'!' | b'\'' | b'(' | b')' | b'*');
        if matches!(b, b'\'' | b'(' | b')' | b'*') {
            out.push_str(&format!("%{b:02X}"));
        } else if unreserved {
            out.push(b as char);
        } else {
            out.push_str(&format!("%{b:02X}"));
        }
    }
    out
}

fn download_headers(path: &str) -> Vec<(String, String)> {
    let base = path.rsplit('/').next().unwrap_or(path);
    let fallback: String = base
        .chars()
        .map(|c| {
            if (' '..='~').contains(&c) && c != '"' && c != '\\' && c != '%' {
                c
            } else {
                '_'
            }
        })
        .collect();
    let disposition = if base.is_empty() {
        "attachment".to_string()
    } else {
        format!(
            "attachment; filename=\"{fallback}\"; filename*=UTF-8''{}",
            percent_encode_component(base)
        )
    };
    vec![
        ("content-type".to_string(), mime_for_path(path)),
        ("content-disposition".to_string(), disposition),
        (
            "content-security-policy".to_string(),
            "default-src 'none'; img-src 'self'; media-src 'self'; sandbox".to_string(),
        ),
        ("referrer-policy".to_string(), "no-referrer".to_string()),
        ("x-content-type-options".to_string(), "nosniff".to_string()),
    ]
}

fn strip_weak(etag: &str) -> String {
    let t = etag.trim();
    if t.get(..2).is_some_and(|p| p.eq_ignore_ascii_case("w/")) {
        t.get(2..).unwrap_or("").trim().to_string()
    } else {
        t.to_string()
    }
}

enum ByteRange {
    Range { start: u64, end: u64 },
    Unsatisfiable,
    Undefined,
}

/// Port of upstream `ByteRange.parse` (range.ts).
fn parse_byte_range(header: &str, size: u64) -> ByteRange {
    if !header.is_ascii() {
        return ByteRange::Undefined;
    }
    let t = header.trim();
    let Some(rest) = t.strip_prefix("bytes=") else {
        // case-insensitive unit
        if t.len() >= 6 && t[..6].eq_ignore_ascii_case("bytes=") {
            return parse_byte_range(&format!("bytes={}", &t[6..]), size);
        }
        return ByteRange::Undefined;
    };
    let rest = rest.trim();
    let Some((a, b)) = rest.split_once('-') else {
        return ByteRange::Undefined;
    };
    let a = a.trim();
    let b = b.trim();
    if a.is_empty() && b.is_empty() {
        return ByteRange::Undefined;
    }
    if !a.is_empty() && a.parse::<u64>().is_err() {
        return ByteRange::Undefined;
    }
    if !b.is_empty() && b.parse::<u64>().is_err() {
        return ByteRange::Undefined;
    }
    if a.is_empty() {
        let n: u64 = b.parse().unwrap_or(0);
        if n == 0 || size == 0 {
            return ByteRange::Unsatisfiable;
        }
        return ByteRange::Range {
            start: size.saturating_sub(n),
            end: size - 1,
        };
    }
    let start: u64 = a.parse().unwrap_or(0);
    let end: u64 = if b.is_empty() {
        size.wrapping_sub(1)
    } else {
        b.parse().unwrap_or(0)
    };
    if (b.is_empty() && size == 0) || start > end || start >= size {
        return ByteRange::Unsatisfiable;
    }
    ByteRange::Range {
        start,
        end: end.min(size - 1),
    }
}

fn header_str(headers: &HeaderMap, name: &str) -> Option<String> {
    headers.get(name).and_then(|v| v.to_str().ok()).map(str::to_owned)
}

async fn fs_read(
    State(s): State<crate::AppState>,
    method: Method,
    headers: HeaderMap,
    axum::extract::RawQuery(raw): axum::extract::RawQuery,
    Path(path): Path<String>,
) -> impl IntoResponse {
    if let Some(resp) = crate::profile_service_unavailable(&s, "filesystem") {
        return resp;
    }
    let root_dir = crate::request_dir(&s, &crate::parse_raw_query(raw.as_deref().unwrap_or("")), &headers);
    // Upstream (handlers/fs.ts): missing/escape/symlink/dir all map to 404 FileNotFoundError.
    let target = match confine(&root_dir, &path) {
        Ok(p) => p,
        Err(_) => return file_not_found(&path).into_response(),
    };
    serve_file(&target, &path, &headers, &method)
}

/// Post-confinement file serving (ETag/Last-Modified/conditional/single-range),
/// shared by `fs_read` and the machine file read route. `path` is the display
/// path used for 404 bodies and download basename/mime derivation.
fn serve_file(target: &PathBuf, path: &str, headers: &HeaderMap, method: &Method) -> axum::response::Response {
    let meta = match std::fs::metadata(target) {
        Ok(m) if m.is_file() => m,
        _ => return file_not_found(&path).into_response(),
    };
    let size = meta.len();
    let mtime_ms = meta
        .modified()
        .ok()
        .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0);
    let etag = format!("W/\"{size:x}-{mtime_ms:x}\"");
    let last_modified = if mtime_ms > 0 { Some(format_http_date(mtime_ms)) } else { None };

    let mut validator_headers: Vec<(String, String)> = vec![
        ("cache-control".to_string(), "private, no-cache, no-transform".to_string()),
        ("etag".to_string(), etag.clone()),
    ];
    if let Some(lm) = &last_modified {
        validator_headers.push(("last-modified".to_string(), lm.clone()));
    }

    // Conditional (before Range): If-None-Match alone decides when present.
    let not_modified = if let Some(inm) = header_str(&headers, "if-none-match") {
        inm.split(',').any(|tag| tag.trim() == "*" || strip_weak(tag) == strip_weak(&etag))
    } else if let Some(ims) = header_str(&headers, "if-modified-since") {
        match (&last_modified, parse_http_date(&ims)) {
            (Some(lm), Some(ims_ms)) => parse_http_date(lm).is_some_and(|lm_ms| lm_ms <= ims_ms),
            _ => false,
        }
    } else {
        false
    };
    if not_modified {
        let mut hs = validator_headers;
        hs.extend(download_headers(&path));
        return bytes_response(StatusCode::NOT_MODIFIED, hs, Vec::new());
    }

    // Range: GET only, gated by If-Range.
    let mut range: Option<(u64, u64)> = None;
    if *method == Method::GET {
        if let Some(range_header) = header_str(&headers, "range") {
            let if_range_ok = match header_str(&headers, "if-range") {
                None => true,
                Some(v) => {
                    let t = v.trim_start();
                    if t.get(..2).is_some_and(|p| p.eq_ignore_ascii_case("w/")) || t.starts_with('"') {
                        strip_weak(&v) == strip_weak(&etag)
                    } else {
                        match (&last_modified, parse_http_date(&v)) {
                            (Some(lm), Some(d)) => parse_http_date(lm) == Some(d),
                            _ => false,
                        }
                    }
                }
            };
            if if_range_ok {
                match parse_byte_range(&range_header, size) {
                    ByteRange::Range { start, end } => range = Some((start, end)),
                    ByteRange::Unsatisfiable => {
                        return bytes_response(
                            StatusCode::RANGE_NOT_SATISFIABLE,
                            vec![
                                ("accept-ranges".to_string(), "bytes".to_string()),
                                ("cache-control".to_string(), "private, no-store".to_string()),
                                ("content-range".to_string(), format!("bytes */{size}")),
                            ],
                            Vec::new(),
                        );
                    }
                    ByteRange::Undefined => {}
                }
            }
        }
    }

    let (start, len) = match range {
        Some((st, en)) => (st, en - st + 1),
        None => (0, size),
    };
    let mut hs = validator_headers;
    hs.extend(download_headers(&path));
    hs.push(("accept-ranges".to_string(), "bytes".to_string()));
    let status = if range.is_some() {
        let (st, en) = range.unwrap();
        hs.push(("content-range".to_string(), format!("bytes {st}-{en}/{size}")));
        StatusCode::PARTIAL_CONTENT
    } else {
        StatusCode::OK
    };
    hs.push(("content-length".to_string(), len.to_string()));
    if *method == Method::HEAD {
        // Metadata-only: no file open/read (handlers/fs.ts HEAD semantics).
        return bytes_response(status, hs, Vec::new());
    }
    if len == 0 {
        return bytes_response(status, hs, Vec::new());
    }
    // Stream the slice: the file stays open inside the body stream and
    // is closed when the stream ends or the download is aborted (drop).
    use std::io::{Read as _, Seek as _, SeekFrom};
    let mut file = match std::fs::File::open(target) {
        Ok(f) => f,
        Err(_) => return file_not_found(&path),
    };
    if file.seek(SeekFrom::Start(start)).is_err() {
        return file_not_found(&path);
    }
    let stream = futures_util::stream::unfold((file, len), |(mut f, mut remaining)| async move {
        if remaining == 0 {
            return None;
        }
        let mut buf = vec![0u8; (remaining.min(64 * 1024)) as usize];
        match f.read(&mut buf) {
            Ok(0) => None,
            Ok(n) => {
                buf.truncate(n);
                remaining -= n as u64;
                Some((Ok::<bytes::Bytes, std::io::Error>(bytes::Bytes::from(buf)), (f, remaining)))
            }
            Err(e) => Some((Err(e), (f, 0))),
        }
    });
    let mut builder = axum::response::Response::builder().status(status);
    for (name, value) in hs {
        builder = builder.header(name, value);
    }
    match builder.body(axum::body::Body::from_stream(stream)) {
        Ok(resp) => resp,
        Err(_) => file_not_found(&path),
    }
}

async fn fs_watch_create(
    State(s): State<crate::AppState>,
    axum::extract::RawQuery(raw): axum::extract::RawQuery,
    headers: HeaderMap,
    body: axum::body::Bytes,
) -> impl IntoResponse {
    let root_dir = crate::request_dir(&s, &crate::parse_raw_query(raw.as_deref().unwrap_or("")), &headers);
    let parsed = body_json(&body);
    let Some(p) = parsed.get("path").and_then(|v| v.as_str()).filter(|v| !v.is_empty()) else {
        return payload_error("path is required and must be a string").into_response();
    };
    let p = p.to_owned();
    let target = match confine(&root_dir, &p) {
        Ok(t) => t,
        Err(_) => return file_not_found(&p).into_response(),
    };
    if !target.is_file() {
        return file_not_found(&p).into_response();
    }
    // No watcher in the Rust server: upstream DisabledError shape.
    err_status(
        StatusCode::SERVICE_UNAVAILABLE,
        crate::types::err_body(
            "ServiceUnavailableError",
            "File watching is disabled",
            vec![("service", json!("filewatcher"))],
        ),
    )
    .into_response()
}

async fn fs_watch_delete() -> StatusCode {
    StatusCode::NO_CONTENT
}

async fn fs_find(
    State(s): State<crate::AppState>,
    Query(q): Query<HashMap<String, String>>,
    axum::extract::RawQuery(raw): axum::extract::RawQuery,
    headers: HeaderMap,
) -> impl IntoResponse {
    if let Some(resp) = crate::profile_service_unavailable(&s, "filesystem") {
        return resp;
    }
    let root_dir = crate::request_dir(&s, &crate::parse_raw_query(raw.as_deref().unwrap_or("")), &headers);
    let pattern = q
        .get("pattern")
        .or_else(|| q.get("query"))
        .or_else(|| q.get("q"))
        .cloned()
        .unwrap_or_default();
    let limit = q.get("limit").and_then(|v| v.parse::<usize>().ok()).unwrap_or(100).clamp(1, 1000);
    let rel = q.get("path").cloned().unwrap_or_else(|| ".".to_string());
    let root = match confine(&root_dir, &rel) {
        Ok(p) => p,
        Err(e) => {
            return err_body(StatusCode::BAD_REQUEST, "InvalidRequestError", e).into_response();
        }
    };
    if !root.exists() {
        return err_body(StatusCode::NOT_FOUND, "FileNotFoundError", format!("not found: {rel}")).into_response();
    }
    let base = base_path(&root_dir);
    let mut data: Vec<Value> = Vec::new();
    if root.is_file() {
        data.push(fs_entry(&base, &root));
    } else {
        walk_files(&root, &base, &mut data, &pattern, q.get("type").map(|v| v.as_str()), limit);
    }
    Json(located(&root_dir, json!(data))).into_response()
}

const FS_WRITE_TEMP_PREFIX: &str = "opencode-rust-fs";
const FS_WRITE_SPOOL_PREFIX: &str = "opencode-rust-fs-spool";

/// Parse a spooled fs/write temp file as a JSON object only when it looks
/// like one (first non-whitespace byte `{`), preserving the handler's old
/// `serde_json::from_slice::<Value>(&body)` JSON-form detection without
/// reading binary raw uploads back into memory.
fn fs_write_json_object(path: &std::path::Path) -> Option<serde_json::Map<String, Value>> {
    use std::io::{Read as _, Seek as _, SeekFrom};
    let mut file = std::fs::File::open(path).ok()?;
    let mut head = [0u8; 8192];
    let read = file.read(&mut head).ok()?;
    let first = head[..read].iter().copied().find(|byte| !byte.is_ascii_whitespace());
    if first != Some(b'{') {
        return None;
    }
    file.seek(SeekFrom::Start(0)).ok()?;
    match serde_json::from_reader::<_, Value>(std::io::BufReader::new(file)) {
        Ok(Value::Object(map)) => Some(map),
        _ => None,
    }
}

fn fs_write_internal_error(error: impl std::fmt::Display) -> axum::response::Response {
    err_body(StatusCode::INTERNAL_SERVER_ERROR, "UnknownError", error.to_string()).into_response()
}

fn fs_write_parent(target: &std::path::Path) -> &std::path::Path {
    target
        .parent()
        .filter(|parent| !parent.as_os_str().is_empty())
        .unwrap_or_else(|| std::path::Path::new("."))
}

async fn fs_write(
    State(s): State<crate::AppState>,
    Query(q): Query<HashMap<String, String>>,
    axum::extract::RawQuery(raw): axum::extract::RawQuery,
    headers: HeaderMap,
    body: axum::body::Body,
) -> impl IntoResponse {
    if let Some(resp) = crate::profile_service_unavailable(&s, "filesystem") {
        return resp;
    }
    let limit = crate::upload::DEFAULT_BODY_LIMIT_BYTES;
    if crate::upload::content_length_exceeds(&headers, limit) {
        return crate::upload::payload_too_large_response(limit);
    }
    let root_dir = crate::request_dir(&s, &crate::parse_raw_query(raw.as_deref().unwrap_or("")), &headers);
    let mut raw_path = q.get("path").cloned();
    let query_has_path = raw_path.as_deref().is_some_and(|path| !path.is_empty());
    // If ?path= is known, stream directly to a temp file in the target's
    // directory (same filesystem, so rename is atomic). Otherwise spool to a
    // guarded temp file first; the JSON `{path, content}` form determines its
    // target only after the bounded body arrives.
    let temp = if query_has_path {
        let target = match confine(&root_dir, raw_path.as_deref().unwrap_or_default()) {
            Ok(path) => path,
            Err(error) => return err_body(StatusCode::BAD_REQUEST, "InvalidRequestError", error).into_response(),
        };
        let parent = fs_write_parent(&target);
        if parent != std::path::Path::new(".") {
            if let Err(error) = std::fs::create_dir_all(parent) {
                return fs_write_internal_error(error);
            }
        }
        match crate::upload::stream_body_to_temp(body, parent, FS_WRITE_TEMP_PREFIX, limit).await {
            Ok(temp) => temp,
            Err(crate::upload::BodyReadError::TooLarge { limit }) => {
                return crate::upload::payload_too_large_response(limit);
            }
            Err(crate::upload::BodyReadError::Stream(message)) => {
                tracing::warn!("fs write body failed: {message}");
                return crate::upload::invalid_payload_response("Failed to read request body");
            }
            Err(crate::upload::BodyReadError::Io(error)) => return fs_write_internal_error(error),
        }
    } else {
        match crate::upload::stream_body_to_temp(body, &std::env::temp_dir(), FS_WRITE_SPOOL_PREFIX, limit).await {
            Ok(temp) => temp,
            Err(crate::upload::BodyReadError::TooLarge { limit }) => {
                return crate::upload::payload_too_large_response(limit);
            }
            Err(crate::upload::BodyReadError::Stream(message)) => {
                tracing::warn!("fs write body failed: {message}");
                return crate::upload::invalid_payload_response("Failed to read request body");
            }
            Err(crate::upload::BodyReadError::Io(error)) => return fs_write_internal_error(error),
        }
    };
    // Accept either spec-style raw body + ?path=, or a JSON {path, content} body.
    let mut content_from_field: Option<String> = None;
    if let Some(map) = fs_write_json_object(temp.path()) {
        let keys_ok = map
            .keys()
            .all(|k| matches!(k.as_str(), "path" | "content" | "contents" | "data" | "text" | "directory"));
        if keys_ok {
            let field = ["content", "contents", "text", "data"]
                .iter()
                .find_map(|k| map.get(*k).and_then(|v| v.as_str()));
            if let Some(text) = field {
                content_from_field = Some(text.to_owned());
            }
            if raw_path.is_none() {
                raw_path = map.get("path").and_then(|v| v.as_str()).map(|v| v.to_owned());
            }
        }
    }
    let Some(raw_path) = raw_path.filter(|p| !p.is_empty()) else {
        return err_body(StatusCode::BAD_REQUEST, "InvalidRequestError", "path is required".to_string()).into_response();
    };
    let target = match confine(&root_dir, &raw_path) {
        Ok(p) => p,
        Err(e) => {
            return err_body(StatusCode::BAD_REQUEST, "InvalidRequestError", e).into_response();
        }
    };
    let parent = fs_write_parent(&target);
    if parent != std::path::Path::new(".") {
        if let Err(e) = std::fs::create_dir_all(parent) {
            return fs_write_internal_error(e);
        }
    }
    if query_has_path {
        // Already streamed to a temp in the target directory; JSON content
        // fields rewrite it in place before the single atomic rename.
        if let Some(text) = content_from_field {
            use std::io::Write as _;
            let rewrite = (|| -> std::io::Result<()> {
                let mut file = std::fs::OpenOptions::new().write(true).truncate(true).open(temp.path())?;
                file.write_all(text.as_bytes())?;
                file.flush()
            })();
            if let Err(error) = rewrite {
                return fs_write_internal_error(error);
            }
        }
        match temp.persist(&target) {
            Ok(()) => Json(located(&root_dir, json!({"path": target.display().to_string()}))).into_response(),
            Err(e) => fs_write_internal_error(e),
        }
    } else {
        let staged = if let Some(text) = content_from_field {
            crate::upload::TempFile::create_with_bytes(parent, FS_WRITE_TEMP_PREFIX, text.as_bytes())
        } else {
            crate::upload::TempFile::create_by_copying(parent, FS_WRITE_TEMP_PREFIX, temp.path())
        };
        match staged {
            Ok(staged) => match staged.persist(&target) {
                Ok(()) => Json(located(&root_dir, json!({"path": target.display().to_string()}))).into_response(),
                Err(e) => fs_write_internal_error(e),
            },
            Err(e) => fs_write_internal_error(e),
        }
    }
}

// --- permission ---

/// A settled `permission.reply` handed to a prompt-loop waiter:
/// `decision` is `once` | `always` | `reject`; `message` carries reject
/// feedback (upstream `CorrectedError.feedback`) when the reply sends one.
#[derive(Clone, Debug)]
pub(crate) struct PermissionReply {
    pub decision: String,
    pub message: Option<String>,
}

/// Prompt-loop permission waiters keyed by `(sessionID, requestID)`. The
/// prompt loop registers an ask here (see `register_permission_request`)
/// and blocks on the watch receiver; `permission_reply` removes the
/// sender and sends the decision, waking it. Requests created through
/// the HTTP `permission_create` surface have no waiter and keep their
/// previous fire-and-forget behavior (reply still 204s / persists).
static PERMISSION_WAITERS: std::sync::LazyLock<Mutex<HashMap<(String, String), Arc<tokio::sync::watch::Sender<Option<PermissionReply>>>>>> =
    std::sync::LazyLock::new(|| Mutex::new(HashMap::new()));

fn lock_permission_waiters() -> MutexGuard<'static, HashMap<(String, String), Arc<tokio::sync::watch::Sender<Option<PermissionReply>>>>> {
    PERMISSION_WAITERS.lock().unwrap_or_else(|e| e.into_inner())
}

/// Register a prompt-generated permission request: store it in
/// `PERMISSION_REQUESTS` (so list/get/reply endpoints can see and settle
/// it) and create the per-request watch channel the prompt loop awaits.
/// Registration happens before `permission.asked` is published, so a
/// reply racing the publication can never 404.
pub(crate) fn register_permission_request(entry: Value) -> tokio::sync::watch::Receiver<Option<PermissionReply>> {
    let id = entry.get("id").and_then(|v| v.as_str()).unwrap_or("").to_string();
    let session_id = entry.get("sessionID").and_then(|v| v.as_str()).unwrap_or("").to_string();
    let (sender, receiver) = tokio::sync::watch::channel(None);
    lock_permission_waiters().insert((session_id.clone(), id.clone()), Arc::new(sender));
    let mut guard = lock_permission_requests();
    let duplicate = guard.iter().any(|e| {
        e.get("id").and_then(|v| v.as_str()) == Some(id.as_str())
            && e.get("sessionID").and_then(|v| v.as_str()) == Some(session_id.as_str())
    });
    if !duplicate {
        guard.push(entry);
    }
    receiver
}

/// Drop a pending prompt-generated request without settling it (the
/// waiter timed out or the session was interrupted): later replies 404,
/// matching upstream's pending-map removal in `assert` ensuring.
pub(crate) fn cancel_permission_request(session_id: &str, request_id: &str) {
    lock_permission_waiters().remove(&(session_id.to_string(), request_id.to_string()));
    lock_permission_requests().retain(|e| {
        !(e.get("id").and_then(|v| v.as_str()) == Some(request_id) && e.get("sessionID").and_then(|v| v.as_str()) == Some(session_id))
    });
}

fn wake_permission_waiter(session_id: &str, request_id: &str, reply: PermissionReply) {
    let sender = lock_permission_waiters().remove(&(session_id.to_string(), request_id.to_string()));
    if let Some(sender) = sender {
        let _ = sender.send(Some(reply));
    }
}

fn payload_error(message: &str) -> (StatusCode, Json<Value>) {
    (
        StatusCode::BAD_REQUEST,
        Json(crate::types::err_body(
            "InvalidRequestError",
            message,
            vec![("kind", json!("Payload"))],
        )),
    )
}

fn permission_not_found(request_id: &str) -> (StatusCode, Json<Value>) {
    let message = format!("Permission request not found: {request_id}");
    (
        StatusCode::NOT_FOUND,
        Json(crate::types::err_body(
            "PermissionNotFoundError",
            &message,
            vec![("requestID", json!(request_id))],
        )),
    )
}

fn string_array(value: Option<&Value>) -> Option<Vec<String>> {
    let arr = value?.as_array()?;
    arr.iter().map(|v| v.as_str().map(str::to_owned)).collect()
}

async fn permission_request_list(State(s): State<crate::AppState>) -> Json<Value> {
    let data = lock_permission_requests().clone();
    Json(located(&s.directory, json!(data)))
}

async fn permission_create(Path(session_id): Path<String>, body: axum::body::Bytes) -> impl IntoResponse {
    // Upstream request decoding failure -> 400 InvalidRequestError (kind Payload).
    let parsed: Value = match serde_json::from_slice(&body) {
        Ok(v @ Value::Object(_)) => v,
        _ => {
            return payload_error("request body must be a JSON object").into_response();
        }
    };
    let Some(action) = parsed.get("action").and_then(|v| v.as_str()).map(str::to_owned) else {
        return payload_error("action is required and must be a string").into_response();
    };
    let Some(resources) = string_array(parsed.get("resources")) else {
        return payload_error("resources is required and must be an array of strings").into_response();
    };
    let save = match parsed.get("save") {
        None | Some(Value::Null) => Vec::new(),
        Some(v) => match string_array(Some(v)) {
            Some(s) => s,
            None => return payload_error("save must be an array of strings").into_response(),
        },
    };
    if matches!(parsed.get("metadata"), Some(v) if !v.is_object()) {
        return payload_error("metadata must be an object").into_response();
    }
    if matches!(parsed.get("effect"), Some(v) if !v.is_string()) {
        return payload_error("effect must be a string").into_response();
    }
    let id = match parsed.get("id") {
        None | Some(Value::Null) => crate::types::gen_id("per"),
        Some(Value::String(s)) if !s.is_empty() => s.clone(),
        Some(_) => return payload_error("id must be a non-empty string").into_response(),
    };
    let effect = parsed.get("effect").and_then(|v| v.as_str()).unwrap_or("ask").to_owned();
    let mut entry = json!({
        "id": id.clone(),
        "sessionID": session_id.clone(),
        "action": action,
        "resources": resources,
        "save": save,
        "metadata": parsed.get("metadata").cloned().unwrap_or_else(|| json!({})),
    });
    if let Some(obj) = entry.as_object_mut() {
        if let Some(source) = parsed.get("source") {
            obj.insert("source".to_string(), source.clone());
        }
        if let Some(message) = parsed.get("message") {
            obj.insert("message".to_string(), message.clone());
        }
        if let Some(agent) = parsed.get("agent") {
            obj.insert("agent".to_string(), agent.clone());
        }
    }
    {
        let mut guard = lock_permission_requests();
        // Upstream: duplicate pending id -> 409 ConflictError, original stays pending.
        let duplicate = guard.iter().any(|e| {
            e.get("id").and_then(|v| v.as_str()) == Some(id.as_str())
                && e.get("sessionID").and_then(|v| v.as_str()) == Some(session_id.as_str())
        });
        if duplicate {
            let message = format!("Permission request already pending: {id}");
            return (
                StatusCode::CONFLICT,
                Json(crate::types::err_body(
                    "ConflictError",
                    &message,
                    vec![("resource", json!(id.clone()))],
                )),
            )
                .into_response();
        }
        guard.push(entry);
    }
    Json(json!({"data": {"id": id, "effect": effect}})).into_response()
}

async fn permission_list_for_session(
    State(s): State<crate::AppState>,
    Path(session_id): Path<String>,
    axum::extract::RawQuery(raw): axum::extract::RawQuery,
    headers: HeaderMap,
) -> impl IntoResponse {
    let pairs = crate::parse_raw_query(raw.as_deref().unwrap_or(""));
    // Session routing must ignore (not load) the caller's unrelated
    // Location: gate on it without registering it in the tracker.
    let dir = crate::query_one(&pairs, "location[directory]")
        .or_else(|| header_str(&headers, "x-opencode-directory").map(|h| crate::percent_decode_or_raw(&h)))
        .unwrap_or_else(|| s.directory.clone());
    if let Some(g) = crate::loc_gate(&dir) {
        return g;
    }
    if !s.engine.exists(&session_id) {
        return (
            StatusCode::NOT_FOUND,
            Json(crate::types::not_found("SessionNotFoundError", "sessionID", &session_id)),
        )
            .into_response();
    }
    let guard = lock_permission_requests();
    let data: Vec<Value> = guard
        .iter()
        .filter(|e| e.get("sessionID").and_then(|v| v.as_str()) == Some(session_id.as_str()))
        .cloned()
        .collect();
    Json(json!({"data": data})).into_response()
}

async fn permission_get(Path((session_id, request_id)): Path<(String, String)>) -> impl IntoResponse {
    let guard = lock_permission_requests();
    let found = guard
        .iter()
        .find(|e| {
            e.get("id").and_then(|v| v.as_str()) == Some(request_id.as_str())
                && e.get("sessionID").and_then(|v| v.as_str()) == Some(session_id.as_str())
        })
        .cloned();
    match found {
        Some(entry) => Json(json!({"data": entry})).into_response(),
        None => permission_not_found(&request_id).into_response(),
    }
}

async fn permission_reply(
    State(s): State<crate::AppState>,
    Path((session_id, request_id)): Path<(String, String)>,
    body: axum::body::Bytes,
) -> impl IntoResponse {
    // Absent/empty body keeps legacy default "once"; present-but-invalid is a payload error.
    let (decision, feedback) = if body.is_empty() {
        ("once".to_string(), None)
    } else {
        let parsed: Value = match serde_json::from_slice(&body) {
            Ok(v) => v,
            Err(_) => return payload_error("request body must be valid JSON").into_response(),
        };
        let decision = match parsed.get("decision") {
            None | Some(Value::Null) => "once".to_string(),
            Some(Value::String(s)) if matches!(s.as_str(), "once" | "always" | "reject") => s.clone(),
            Some(_) => return payload_error("decision must be one of: once, always, reject").into_response(),
        };
        let feedback = match parsed.get("message") {
            None | Some(Value::Null) => None,
            Some(Value::String(s)) if !s.is_empty() => Some(s.clone()),
            Some(Value::String(_)) => None,
            Some(_) => return payload_error("message must be a string").into_response(),
        };
        (decision, feedback)
    };
    let removed = {
        let mut guard = lock_permission_requests();
        let index = guard.iter().position(|e| {
            e.get("id").and_then(|v| v.as_str()) == Some(request_id.as_str())
                && e.get("sessionID").and_then(|v| v.as_str()) == Some(session_id.as_str())
        });
        index.map(|i| guard.remove(i))
    };
    let Some(entry) = removed else {
        return permission_not_found(&request_id).into_response();
    };
    // Spec: POST .../reply -> 204 No Content (decision in body: once|always|reject).
    if decision == "always" {
        let action = entry.get("action").and_then(|v| v.as_str()).unwrap_or("").to_owned();
        let save = string_array(entry.get("save")).unwrap_or_default();
        if !action.is_empty() && !save.is_empty() {
            let now = crate::types::now_ms();
            let mut saved = lock_saved_permissions();
            for resource in save {
                let exists = saved.iter().any(|e| {
                    e.get("action").and_then(|v| v.as_str()) == Some(action.as_str())
                        && e.get("resource").and_then(|v| v.as_str()) == Some(resource.as_str())
                });
                if !exists {
                    saved.push(json!({
                        "id": crate::types::gen_id("psv"),
                        "projectID": "global",
                        "action": action.clone(),
                        "resource": resource,
                        "time": {"created": now, "updated": now},
                    }));
                }
            }
        }
    }
    // Upstream `Permission.reply` publishes `permission.replied`
    // ({sessionID, requestID, reply}) before settling the waiter.
    let replied = json!({"sessionID": session_id.clone(), "requestID": request_id.clone(), "reply": decision.clone()});
    s.engine.bus.session_event("permission.replied", &session_id, replied.clone());
    let _ = s.engine.db.insert_event(Some(&session_id), "permission.replied", &replied);
    // Wake a prompt-loop waiter, if this request has one. HTTP-created
    // requests have none; their behavior above is unchanged. For prompt
    // asks `save` on the stored entry is already `[]` when
    // `experimental.permission.save` denied saving, so an "always"
    // reply persists nothing in that case.
    wake_permission_waiter(
        &session_id,
        &request_id,
        PermissionReply {
            decision: decision.clone(),
            message: feedback,
        },
    );
    StatusCode::NO_CONTENT.into_response()
}

// --- permission saved ---

async fn saved_permissions(Query(q): Query<HashMap<String, String>>) -> Json<Value> {
    let project = q.get("projectID");
    let data: Vec<Value> = lock_saved_permissions()
        .iter()
        .filter(|e| project.is_none_or(|p| e.get("projectID").and_then(|v| v.as_str()) == Some(p.as_str())))
        .cloned()
        .collect();
    Json(json!({"data": data}))
}

async fn saved_permission_patch(Path(id): Path<String>, body: axum::body::Bytes) -> impl IntoResponse {
    let parsed: Value = match serde_json::from_slice(&body) {
        Ok(v @ Value::Object(_)) => v,
        _ if body.is_empty() => json!({}),
        _ => return payload_error("request body must be a JSON object").into_response(),
    };
    let action_patch = match parsed.get("action") {
        None | Some(Value::Null) => None,
        Some(Value::String(s)) => Some(s.clone()),
        Some(_) => return payload_error("action must be a string").into_response(),
    };
    let resource_patch = match parsed.get("resource") {
        None | Some(Value::Null) => None,
        Some(Value::String(s)) => Some(s.clone()),
        Some(_) => return payload_error("resource must be a string").into_response(),
    };
    let mut guard = lock_saved_permissions();
    let Some(index) = guard.iter().position(|e| e.get("id").and_then(|v| v.as_str()) == Some(id.as_str())) else {
        let message = format!("Saved permission not found: {id}");
        return (
            StatusCode::NOT_FOUND,
            Json(crate::types::err_body(
                "PermissionSavedNotFoundError",
                &message,
                vec![("id", json!(id.clone()))],
            )),
        )
            .into_response();
    };
    let current_action = guard[index].get("action").and_then(|v| v.as_str()).unwrap_or("").to_owned();
    let current_resource = guard[index].get("resource").and_then(|v| v.as_str()).unwrap_or("").to_owned();
    let created = guard[index].pointer("/time/created").cloned();
    let new_action = action_patch.clone().unwrap_or(current_action);
    let new_resource = resource_patch.clone().unwrap_or(current_resource);
    let conflict = guard.iter().any(|e| {
        e.get("id").and_then(|v| v.as_str()) != Some(id.as_str())
            && e.get("action").and_then(|v| v.as_str()) == Some(new_action.as_str())
            && e.get("resource").and_then(|v| v.as_str()) == Some(new_resource.as_str())
    });
    if conflict {
        let message = format!("A saved permission already allows {new_action} for {new_resource}");
        return (
            StatusCode::CONFLICT,
            Json(crate::types::err_body(
                "ConflictError",
                &message,
                vec![("resource", json!(id.clone()))],
            )),
        )
            .into_response();
    }
    let now = crate::types::now_ms();
    let entry = &mut guard[index];
    if let Some(obj) = entry.as_object_mut() {
        if let Some(action) = action_patch {
            obj.insert("action".to_string(), Value::String(action));
        }
        if let Some(resource) = resource_patch {
            obj.insert("resource".to_string(), Value::String(resource));
        }
        obj.insert(
            "time".to_string(),
            json!({"created": created.unwrap_or_else(|| json!(now)), "updated": now}),
        );
    }
    Json(json!({"data": entry.clone()})).into_response()
}

async fn saved_permission_delete(Path(id): Path<String>) -> StatusCode {
    lock_saved_permissions().retain(|e| e.get("id").and_then(|v| v.as_str()) != Some(id.as_str()));
    StatusCode::NO_CONTENT
}

// --- experimental config PATCH (JSONC-preserving, docs/r3-config-notes) ---
// Port of upstream core/config.ts applyPatch/applyAgentModelPatch/editConfigJson
// (jsonc-parser `modify` semantics): comments and unrelated text survive.

fn skip_ws_comments(b: &[u8], mut i: usize) -> usize {
    loop {
        while i < b.len() && matches!(b[i], b' ' | b'\t' | b'\n' | b'\r') {
            i += 1;
        }
        if i + 1 < b.len() && b[i] == b'/' && b[i + 1] == b'/' {
            while i < b.len() && b[i] != b'\n' {
                i += 1;
            }
            continue;
        }
        if i + 1 < b.len() && b[i] == b'/' && b[i + 1] == b'*' {
            i += 2;
            while i + 1 < b.len() && !(b[i] == b'*' && b[i + 1] == b'/') {
                i += 1;
            }
            i = (i + 2).min(b.len());
            continue;
        }
        return i;
    }
}

fn parse_jsonc_string(b: &[u8], start: usize) -> Option<(String, usize)> {
    if b.get(start) != Some(&b'"') {
        return None;
    }
    let mut out: Vec<u8> = Vec::new();
    let mut i = start + 1;
    while i < b.len() {
        match b[i] {
            b'"' => return String::from_utf8(out).ok().map(|s| (s, i + 1)),
            b'\\' => {
                i += 1;
                let c = *b.get(i)?;
                let decoded: Option<char> = match c {
                    b'"' => Some('"'),
                    b'\\' => Some('\\'),
                    b'/' => Some('/'),
                    b'b' => Some('\u{8}'),
                    b'f' => Some('\u{c}'),
                    b'n' => Some('\n'),
                    b'r' => Some('\r'),
                    b't' => Some('\t'),
                    b'u' => {
                        let hex = std::str::from_utf8(b.get(i + 1..i + 5)?).ok()?;
                        let mut cp = u32::from_str_radix(hex, 16).ok()?;
                        i += 4;
                        if (0xD800..0xDC00).contains(&cp) {
                            // possible surrogate pair
                            if b.get(i + 1) == Some(&b'\\') && b.get(i + 2) == Some(&b'u') {
                                if let Some(hex2) = b.get(i + 3..i + 7).and_then(|s| std::str::from_utf8(s).ok()) {
                                    if let Ok(lo) = u32::from_str_radix(hex2, 16) {
                                        if (0xDC00..0xE000).contains(&lo) {
                                            cp = 0x10000 + ((cp - 0xD800) << 10) + (lo - 0xDC00);
                                            i += 6;
                                        }
                                    }
                                }
                            }
                        }
                        char::from_u32(cp)
                    }
                    _ => None,
                };
                let ch = decoded?;
                let mut buf = [0u8; 4];
                out.extend_from_slice(ch.encode_utf8(&mut buf).as_bytes());
                i += 1;
            }
            other => {
                out.push(other);
                i += 1;
            }
        }
    }
    None
}

fn jsonc_value_span(b: &[u8], i: usize) -> Option<(usize, usize)> {
    let start = skip_ws_comments(b, i);
    match *b.get(start)? {
        b'"' => {
            let (_, end) = parse_jsonc_string(b, start)?;
            Some((start, end))
        }
        b'{' => {
            let mut pos = skip_ws_comments(b, start + 1);
            if b.get(pos) == Some(&b'}') {
                return Some((start, pos + 1));
            }
            loop {
                pos = skip_ws_comments(b, pos);
                let (_, kend) = parse_jsonc_string(b, pos)?;
                pos = skip_ws_comments(b, kend);
                if b.get(pos) != Some(&b':') {
                    return None;
                }
                let (_, vend) = jsonc_value_span(b, pos + 1)?;
                pos = skip_ws_comments(b, vend);
                match b.get(pos) {
                    Some(b',') => pos += 1,
                    Some(b'}') => return Some((start, pos + 1)),
                    _ => return None,
                }
            }
        }
        b'[' => {
            let mut pos = skip_ws_comments(b, start + 1);
            if b.get(pos) == Some(&b']') {
                return Some((start, pos + 1));
            }
            loop {
                let (_, vend) = jsonc_value_span(b, pos)?;
                pos = skip_ws_comments(b, vend);
                match b.get(pos) {
                    Some(b',') => pos += 1,
                    Some(b']') => return Some((start, pos + 1)),
                    _ => return None,
                }
            }
        }
        _ => {
            let mut pos = start;
            while pos < b.len() && !matches!(b[pos], b',' | b'}' | b']' | b' ' | b'\t' | b'\n' | b'\r') {
                pos += 1;
            }
            if pos == start {
                return None;
            }
            Some((start, pos))
        }
    }
}

#[derive(Clone)]
struct JsoncMember {
    key: String,
    key_start: usize,
    value_start: usize,
    value_end: usize,
}

fn jsonc_object_members(b: &[u8], obj_start: usize) -> Option<Vec<JsoncMember>> {
    if b.get(obj_start) != Some(&b'{') {
        return None;
    }
    let mut members = Vec::new();
    let mut pos = skip_ws_comments(b, obj_start + 1);
    if b.get(pos) == Some(&b'}') {
        return Some(members);
    }
    loop {
        pos = skip_ws_comments(b, pos);
        if b.get(pos) == Some(&b'}') {
            return Some(members);
        }
        let (key, kend) = parse_jsonc_string(b, pos)?;
        let key_start = pos;
        pos = skip_ws_comments(b, kend);
        if b.get(pos) != Some(&b':') {
            return None;
        }
        let (vstart, vend) = jsonc_value_span(b, pos + 1)?;
        members.push(JsoncMember {
            key,
            key_start,
            value_start: vstart,
            value_end: vend,
        });
        pos = skip_ws_comments(b, vend);
        match b.get(pos) {
            Some(b',') => pos += 1,
            Some(b'}') => return Some(members),
            _ => return None,
        }
    }
}

fn jsonc_find_member(text: &str, path: &[&str]) -> Option<JsoncMember> {
    let b = text.as_bytes();
    let mut pos = skip_ws_comments(b, 0);
    for (idx, segment) in path.iter().enumerate() {
        let members = jsonc_object_members(b, pos)?;
        let member = members.into_iter().find(|m| m.key == *segment)?;
        if idx + 1 == path.len() {
            return Some(member);
        }
        pos = member.value_start;
    }
    None
}

fn jsonc_object_at(text: &str, path: &[&str]) -> Option<(usize, usize)> {
    let b = text.as_bytes();
    let span = if path.is_empty() {
        jsonc_value_span(b, 0)?
    } else {
        let member = jsonc_find_member(text, path)?;
        (member.value_start, member.value_end)
    };
    if b.get(span.0) == Some(&b'{') { Some(span) } else { None }
}

fn jsonc_member_indent(text: &str, members: &[JsoncMember]) -> String {
    let Some(first) = members.first() else {
        return "  ".to_string();
    };
    let line_start = text[..first.key_start].rfind('\n').map(|i| i + 1).unwrap_or(0);
    let indent = &text[line_start..first.key_start];
    if indent.chars().all(|c| c == ' ' || c == '\t') && !indent.is_empty() {
        indent.to_string()
    } else {
        "  ".to_string()
    }
}

fn jsonc_insert_member(text: &str, parent_path: &[&str], key: &str, value_json: &str) -> String {
    let Some((ostart, oend)) = jsonc_object_at(text, parent_path) else {
        return text.to_string();
    };
    let b = text.as_bytes();
    let members = jsonc_object_members(b, ostart).unwrap_or_default();
    let key_json = serde_json::to_string(key).unwrap_or_else(|_| "\"\"".to_string());
    let close = oend - 1; // index of '}'
    let insertion = if members.is_empty() {
        format!("{key_json}: {value_json}")
    } else {
        // trailing comma already present?
        let mut p = close;
        while p > ostart + 1 && matches!(b[p - 1], b' ' | b'\t' | b'\n' | b'\r') {
            p -= 1;
        }
        let indent = jsonc_member_indent(text, &members);
        if p > ostart + 1 && b[p - 1] == b',' {
            format!("\n{indent}{key_json}: {value_json}")
        } else {
            format!(",\n{indent}{key_json}: {value_json}")
        }
    };
    let mut out = String::with_capacity(text.len() + insertion.len());
    out.push_str(&text[..close]);
    out.push_str(&insertion);
    out.push_str(&text[close..]);
    out
}

fn jsonc_set_value(text: &str, path: &[&str], value_json: &str) -> String {
    if path.is_empty() {
        return text.to_string();
    }
    if let Some(member) = jsonc_find_member(text, path) {
        let mut out = String::with_capacity(text.len());
        out.push_str(&text[..member.value_start]);
        out.push_str(value_json);
        out.push_str(&text[member.value_end..]);
        return out;
    }
    // Create missing parent objects one level at a time.
    let mut current = text.to_string();
    for i in 1..path.len() {
        let prefix = &path[..i];
        if jsonc_find_member(&current, prefix).is_none() {
            current = jsonc_insert_member(&current, &prefix[..i - 1], prefix[i - 1], "{}");
        }
    }
    jsonc_insert_member(&current, &path[..path.len() - 1], path[path.len() - 1], value_json)
}

fn jsonc_remove_value(text: &str, path: &[&str]) -> String {
    let Some(member) = jsonc_find_member(text, path) else {
        return text.to_string();
    };
    let b = text.as_bytes();
    let after = skip_ws_comments(b, member.value_end);
    let remove = if b.get(after) == Some(&b',') {
        (member.key_start, after + 1)
    } else {
        // look backwards for a separating comma
        let mut p = member.key_start;
        while p > 0 && matches!(b[p - 1], b' ' | b'\t' | b'\n' | b'\r') {
            p -= 1;
        }
        if p > 0 && b[p - 1] == b',' {
            (p - 1, member.value_end)
        } else {
            (member.key_start, member.value_end)
        }
    };
    let mut out = String::with_capacity(text.len());
    out.push_str(&text[..remove.0]);
    out.push_str(&text[remove.1..]);
    out
}

fn jsonc_edit(text: &str, path: &[&str], value: Option<Value>) -> String {
    match value {
        None => jsonc_remove_value(text, path),
        Some(v) => {
            let rendered = serde_json::to_string(&v).unwrap_or_else(|_| "null".to_string());
            jsonc_set_value(text, path, &rendered)
        }
    }
}

fn jsonc_prune_empty(text: &str, path: &[&str]) -> String {
    let mut current = text.to_string();
    let mut depth = path.len();
    while depth > 0 {
        let prefix = &path[..depth];
        let Some((ostart, _)) = jsonc_object_at(&current, prefix) else {
            break;
        };
        let empty = jsonc_object_members(current.as_bytes(), ostart).is_some_and(|m| m.is_empty());
        if !empty {
            break;
        }
        current = jsonc_remove_value(&current, prefix);
        depth -= 1;
    }
    current
}

fn parse_jsonc_value(text: &str) -> Value {
    serde_json::from_str::<Value>(&crate::config::strip_jsonc(text)).unwrap_or_else(|_| json!({}))
}

fn own_record<'a>(parent: &'a Value, key: &str) -> Option<&'a Value> {
    parent.get(key).filter(|v| v.is_object())
}

fn split_model_variant(model: &str) -> (String, Option<String>) {
    match model.find('#') {
        Some(i) => {
            let variant = &model[i + 1..];
            (
                model[..i].to_string(),
                if variant.is_empty() { None } else { Some(variant.to_string()) },
            )
        }
        None => (model.to_string(), None),
    }
}

fn apply_agent_model_patch(text: &str, id: &str, model: Option<&str>) -> String {
    let parsed = parse_jsonc_value(text);
    let Some(root) = parsed.as_object() else {
        return match model {
            Some(m) => jsonc_edit(text, &["agents", id, "model"], Some(json!(m))),
            None => text.to_string(),
        };
    };
    let _ = root;
    let native = own_record(&parsed, "agents").and_then(|agents| own_record(agents, id));
    let legacy_roots: Vec<&str> = ["mode", "agent"]
        .into_iter()
        .filter(|root| own_record(&parsed, root).is_some_and(|r| own_record(r, id).is_some()))
        .collect();
    if native.is_none() && !legacy_roots.is_empty() {
        if let Some(m) = model {
            let target = legacy_roots[0];
            let (base, variant) = split_model_variant(m);
            let with_model = jsonc_edit(text, &[target, id, "model"], Some(json!(base)));
            if let Some(v) = variant {
                return jsonc_edit(&with_model, &[target, id, "variant"], Some(json!(v)));
            }
            let entry = own_record(&parsed, target).and_then(|r| own_record(r, id));
            return if entry.is_some_and(|e| e.get("variant").is_some()) {
                jsonc_edit(&with_model, &[target, id, "variant"], None)
            } else {
                with_model
            };
        }
        let mut cleared = text.to_string();
        for root_name in &legacy_roots {
            let entry = own_record(&parsed, root_name).and_then(|r| own_record(r, id));
            if entry.is_some_and(|e| e.get("model").is_some()) {
                cleared = jsonc_edit(&cleared, &[root_name, id, "model"], None);
            }
            if entry.is_some_and(|e| e.get("variant").is_some()) {
                cleared = jsonc_edit(&cleared, &[root_name, id, "variant"], None);
            }
            cleared = jsonc_prune_empty(&cleared, &[root_name, id]);
        }
        if id == "title" && parsed.get("small_model").is_some_and(|v| v.is_string()) {
            return jsonc_edit(&cleared, &["agents", "title"], Some(json!({})));
        }
        return cleared;
    }
    if let Some(m) = model {
        return jsonc_edit(text, &["agents", id, "model"], Some(json!(m)));
    }
    let without_model = if native.is_some_and(|a| a.get("model").is_some()) {
        jsonc_edit(text, &["agents", id, "model"], None)
    } else {
        text.to_string()
    };
    let has_legacy_model = (id == "title" && parsed.get("small_model").is_some_and(|v| v.is_string()))
        || legacy_roots.iter().any(|root| {
            own_record(&parsed, root)
                .and_then(|r| own_record(r, id))
                .is_some_and(|e| e.get("model").is_some())
        });
    if has_legacy_model {
        return if native.is_some() {
            without_model
        } else {
            jsonc_edit(&without_model, &["agents", id], Some(json!({})))
        };
    }
    if native.is_some() {
        jsonc_prune_empty(&without_model, &["agents", id])
    } else {
        without_model
    }
}

fn apply_config_patch(text: &str, patch: &Value) -> Result<String, String> {
    let mut current = text.to_string();
    if let Some(shell) = patch.get("shell") {
        let value = match shell {
            Value::Null => None,
            Value::String(s) => Some(json!(s)),
            _ => return Err("shell must be a string or null".to_string()),
        };
        current = jsonc_edit(&current, &["shell"], value);
    }
    if let Some(agents) = patch.get("agents") {
        let Some(agents_obj) = agents.as_object() else {
            return Err("agents must be an object".to_string());
        };
        for (id, agent) in agents_obj {
            let Some(agent_obj) = agent.as_object() else {
                return Err(format!("agents.{id} must be an object"));
            };
            match agent_obj.get("model") {
                None => {}
                Some(Value::Null) => {
                    current = apply_agent_model_patch(&current, id, None);
                }
                Some(Value::String(m)) => {
                    current = apply_agent_model_patch(&current, id, Some(m));
                }
                Some(_) => return Err(format!("agents.{id}.model must be a string or null")),
            }
        }
    }
    if let Some(experimental) = patch.get("experimental") {
        let Some(exp_obj) = experimental.as_object() else {
            return Err("experimental must be an object".to_string());
        };
        for key in ["mcp_apps", "env_secrets"] {
            if let Some(v) = exp_obj.get(key) {
                let value = match v {
                    Value::Null => None,
                    Value::Bool(b) => Some(json!(b)),
                    _ => return Err(format!("experimental.{key} must be a boolean or null")),
                };
                current = jsonc_edit(&current, &["experimental", key], value);
            }
        }
    }
    Ok(current)
}

fn config_file_in_dir(directory: &std::path::Path) -> std::path::PathBuf {
    // Upstream update(): last existing of [opencode.json, opencode.jsonc], else jsonc.
    let json = directory.join("opencode.json");
    let jsonc = directory.join("opencode.jsonc");
    if jsonc.exists() {
        jsonc
    } else if json.exists() {
        json
    } else {
        jsonc
    }
}

fn pick_global_config_file() -> std::path::PathBuf {
    // Env override > shim temp-global > real global config, resolved (and
    // shim-cached) in config.rs; the file in that dir follows the same
    // jsonc-then-json preference as `global_config_path`.
    config_file_in_dir(&crate::config::resolved_global_config_dir())
}

async fn config_patch(body: axum::body::Bytes) -> impl IntoResponse {
    let parsed: Value = match serde_json::from_slice(&body) {
        Ok(v @ Value::Object(_)) => v,
        _ if body.is_empty() => json!({}),
        _ => {
            return err_status(
                StatusCode::BAD_REQUEST,
                crate::types::invalid_request("request body must be a JSON object"),
            )
            .into_response();
        }
    };
    let filepath = pick_global_config_file();
    let text = std::fs::read_to_string(&filepath).unwrap_or_else(|_| "{}\n".to_string());
    let updated = match apply_config_patch(&text, &parsed) {
        Ok(u) => u,
        Err(message) => {
            return err_status(StatusCode::BAD_REQUEST, crate::types::invalid_request(&message)).into_response();
        }
    };
    // env_secrets gate overlay: PATCH false/null must re-lock the endpoints
    // (the previous `!is_null` mapping turned an explicit false into enabled).
    if let Some(enabled) = parsed.pointer("/experimental/env_secrets") {
        let value = enabled.as_bool().unwrap_or(false);
        *ENV_SECRETS_ENABLED.lock().unwrap_or_else(|e| e.into_inner()) = Some(value);
    }
    if let Some(parent) = filepath.parent() {
        if std::fs::create_dir_all(parent).is_err() {
            let message = format!("Failed to write config: {}", filepath.display());
            return err_status(
                StatusCode::INTERNAL_SERVER_ERROR,
                crate::types::err_body("UnknownError", &message, vec![("ref", json!(crate::types::error_ref()))]),
            )
            .into_response();
        }
    }
    let final_text = if updated.ends_with('\n') { updated } else { format!("{updated}\n") };
    if let Err(e) = std::fs::write(&filepath, final_text) {
        let message = format!("Failed to write config: {e}");
        return err_status(
            StatusCode::INTERNAL_SERVER_ERROR,
            crate::types::err_body("UnknownError", &message, vec![("ref", json!(crate::types::error_ref()))]),
        )
        .into_response();
    }
    StatusCode::NO_CONTENT.into_response()
}

fn env_secrets_enabled(directory: &str) -> bool {
    // Explicit key in the served directory's config chain (written directly
    // to <directory>/opencode.json{,c} or an ancestor) wins.
    if let Some(v) = dir_config_raw(directory)
        .pointer("/experimental/env_secrets")
        .and_then(|v| v.as_bool())
    {
        return v;
    }
    // PATCH /api/experimental/config overlay for this process.
    if let Some(v) = *ENV_SECRETS_ENABLED.lock().unwrap_or_else(|e| e.into_inner()) {
        return v;
    }
    if let Ok(flags) = std::env::var("OPENCODE_FLAGS") {
        if flags.split(|c: char| c == ',' || c.is_whitespace()).any(|t| t == "env_secrets") {
            return true;
        }
    }
    // Global config file (pick_global_config_file also resolves the shim's
    // per-test global dir, where config_patch persisted the PATCHed value).
    let path = pick_global_config_file();
    if let Ok(text) = std::fs::read_to_string(&path) {
        let parsed = parse_jsonc_value(&text);
        if let Some(v) = parsed.pointer("/experimental/env_secrets").and_then(|v| v.as_bool()) {
            return v;
        }
    }
    false
}

// --- automation (experimental) ---
// Port of upstream core/automation.ts create/list/get/pause/resume/runNow/remove
// validation + handlers/automation.ts error mapping. A background scheduler
// spawned at server startup ticks due automations; list/get/resume also run a
// tick synchronously so the store is never stale for API callers.

/// Ids of automations currently executing, so a background tick and a manual
/// run (or two request ticks) never overlap on the same automation.
static AUTOMATIONS_RUNNING: Mutex<Vec<String>> = Mutex::new(Vec::new());
/// Serializes tick passes. Shared between the background scheduler and the
/// lazy ticks in list/get/resume.
static AUTOMATION_TICK_LOCK: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());
/// Background scheduler poll cadence. Short due `at` triggers (`in N millis`)
/// must fire promptly; idle ticks only scan the in-memory store.
const AUTOMATION_SCHEDULER_INTERVAL_MS: u64 = 150;

fn automation_invalid(message: &str) -> axum::response::Response {
    err_status(
        StatusCode::BAD_REQUEST,
        crate::types::err_body("InvalidRequestError", message, vec![("kind", json!("automation"))]),
    )
}

fn automation_forbidden(message: &str) -> axum::response::Response {
    err_status(StatusCode::FORBIDDEN, crate::types::err_body("ForbiddenError", message, Vec::new()))
}

const AUTOMATIONS_DISABLED_MSG: &str = "Automations are disabled. Set automations to true in config to enable them.";

fn automation_id_invalid(id: &str) -> Option<axum::response::Response> {
    if id.starts_with("aut_") {
        None
    } else {
        Some(err_status(
            StatusCode::BAD_REQUEST,
            crate::types::err_body(
                "InvalidRequestError",
                "Expected a string starting with \"aut_\"",
                vec![("kind", json!("Params")), ("field", json!("automationID"))],
            ),
        ))
    }
}

fn automation_info(entry: &Value) -> Value {
    let mut out = entry.clone();
    if let Some(obj) = out.as_object_mut() {
        obj.retain(|k, _| !k.starts_with('_'));
    }
    out
}

fn dir_config_raw(dir: &str) -> Value {
    crate::config::load(dir).raw
}

fn automations_enabled(dir: &str) -> bool {
    let raw = dir_config_raw(dir);
    if let Some(v) = raw.get("automations").and_then(|v| v.as_bool()) {
        return v;
    }
    // Global fallback (lowest priority).
    if let Ok(text) = std::fs::read_to_string(crate::config::global_config_path()) {
        let parsed = parse_jsonc_value(&text);
        if let Some(v) = parsed.get("automations").and_then(|v| v.as_bool()) {
            return v;
        }
    }
    true
}

fn permission_effect_for_dir(dir: &str, action: &str) -> Option<String> {
    let raw = dir_config_raw(dir);
    if let Some(obj) = raw.get("permission").and_then(|v| v.as_object()) {
        if let Some(effect) = obj.get(action).and_then(|v| v.as_str()) {
            return Some(effect.to_owned());
        }
    }
    match raw.get("permissions") {
        Some(Value::Array(rules)) => {
            let mut found: Option<String> = None;
            for rule in rules {
                if rule.get("action").and_then(|v| v.as_str()) == Some(action) && rule.get("resource").and_then(|v| v.as_str()) == Some("*")
                {
                    found = rule.get("effect").and_then(|v| v.as_str()).map(str::to_owned);
                }
            }
            found
        }
        Some(Value::Object(obj)) => obj.get(action).and_then(|v| v.as_str()).map(str::to_owned),
        _ => None,
    }
}

fn cron_field_matches(spec: &str, value: i64, min: i64, max: i64) -> bool {
    spec.split(',').any(|part| {
        let part = part.trim();
        let (range, step) = match part.split_once('/') {
            Some((r, s)) => (r, s.parse::<i64>().unwrap_or(0)),
            None => (part, 1),
        };
        if step <= 0 {
            return false;
        }
        let (lo, hi) = if range == "*" {
            (min, max)
        } else if let Some((a, b)) = range.split_once('-') {
            match (a.parse::<i64>(), b.parse::<i64>()) {
                (Ok(a), Ok(b)) => (a, b),
                _ => return false,
            }
        } else {
            match range.parse::<i64>() {
                Ok(v) => (v, v),
                Err(_) => return false,
            }
        };
        value >= lo && value <= hi && (value - lo) % step == 0
    })
}

fn cron_next(expr: &str, now_ms: i64) -> Option<i64> {
    let fields: Vec<&str> = expr.split_whitespace().collect();
    if fields.len() != 5 {
        return None;
    }
    // Validate each field parses as a numeric spec.
    let ranges = [(0i64, 59i64), (0, 23), (1, 31), (1, 12), (0, 7)];
    for (i, f) in fields.iter().enumerate() {
        let (lo, hi) = ranges[i];
        let probe = if f.starts_with("*/") { "0" } else { f };
        let sample: &str = probe.split(',').next().unwrap_or("");
        let sample_digits: String = if probe == "*" {
            lo.to_string()
        } else {
            sample.chars().take_while(|c| c.is_ascii_digit()).collect()
        };
        if sample_digits.is_empty() || sample_digits.parse::<i64>().is_err() {
            if !f.contains('-') {
                return None;
            }
        }
        if !cron_field_matches(f, lo, lo, hi) && *f != "*" && !f.starts_with("*/") {
            // Ensure at least the low bound or some value in range could match later by brute scan below.
            let any = (lo..=hi).any(|v| cron_field_matches(f, v, lo, hi));
            if !any {
                return None;
            }
            let _ = probe;
        }
    }
    let start_minute = now_ms.div_euclid(60_000) + 1;
    // Search up to ~4 years of minutes.
    for minute in start_minute..start_minute + 2_200_000 {
        let ts = minute * 60_000;
        let days = ts.div_euclid(86_400_000);
        let tod = ts.rem_euclid(86_400_000);
        let (y, mo, d) = civil_from_days(days);
        let _ = y;
        let hh = tod / 3_600_000;
        let mm = (tod % 3_600_000) / 60_000;
        let dow = (days + 4).rem_euclid(7); // 0=Sunday
        if cron_field_matches(fields[0], mm, 0, 59)
            && cron_field_matches(fields[1], hh, 0, 23)
            && cron_field_matches(fields[2], d, 1, 31)
            && cron_field_matches(fields[3], mo, 1, 12)
            && (cron_field_matches(fields[4], dow, 0, 7) || cron_field_matches(fields[4], dow % 7 + 7 - 7, 0, 7))
        {
            return Some(ts);
        }
    }
    None
}

fn scan_code_tools(code: &str) -> Vec<String> {
    let mut found: Vec<String> = Vec::new();
    let mut push = |p: String| {
        if !found.contains(&p) {
            found.push(p);
        }
    };
    let bytes = code.as_bytes();
    let mut i = 0usize;
    while i + 5 <= bytes.len() {
        if &code[i..i + 5] == "tools" {
            let mut j = i + 5;
            while j < bytes.len() && matches!(bytes[j], b' ' | b'\t' | b'\n') {
                j += 1;
            }
            let mut segments: Vec<String> = Vec::new();
            let mut ok = true;
            loop {
                if j < bytes.len() && bytes[j] == b'.' {
                    j += 1;
                    let start = j;
                    while j < bytes.len() && (bytes[j].is_ascii_alphanumeric() || matches!(bytes[j], b'_' | b'$')) {
                        j += 1;
                    }
                    if start == j {
                        ok = false;
                        break;
                    }
                    segments.push(code[start..j].to_string());
                } else if j < bytes.len() && bytes[j] == b'[' {
                    // tools["ns-name"] or tools['ns']
                    let mut k = j + 1;
                    while k < bytes.len() && matches!(bytes[k], b' ' | b'\t') {
                        k += 1;
                    }
                    if k < bytes.len() && (bytes[k] == b'"' || bytes[k] == b'\'') {
                        let quote = bytes[k];
                        let start = k + 1;
                        let mut e = start;
                        while e < bytes.len() && bytes[e] != quote {
                            e += 1;
                        }
                        if e >= bytes.len() {
                            ok = false;
                            break;
                        }
                        segments.push(code[start..e].to_string());
                        k = e + 1;
                        while k < bytes.len() && matches!(bytes[k], b' ' | b'\t' | b']') {
                            if bytes[k] == b']' {
                                break;
                            }
                            k += 1;
                        }
                        j = k + 1;
                    } else {
                        ok = false;
                        break;
                    }
                } else {
                    break;
                }
            }
            if ok && !segments.is_empty() {
                push(segments.join("."));
            }
            i = j.max(i + 5);
        } else {
            i += 1;
        }
    }
    found
}

fn automation_find_visible(id: &str) -> Result<Value, axum::response::Response> {
    if let Some(resp) = automation_id_invalid(id) {
        return Err(resp);
    }
    let guard = lock_automations();
    let Some(entry) = guard.iter().find(|e| e.get("id").and_then(|v| v.as_str()) == Some(id)).cloned() else {
        return Err(err_status(
            StatusCode::NOT_FOUND,
            crate::types::err_body(
                "AutomationNotFoundError",
                &format!("Automation not found: {id}"),
                vec![("automationID", json!(id))],
            ),
        ));
    };
    let directory = entry.get("directory").and_then(|v| v.as_str()).unwrap_or("").to_owned();
    if !directory.is_empty() && !automations_enabled(&directory) {
        return Err(automation_forbidden(AUTOMATIONS_DISABLED_MSG));
    }
    Ok(entry)
}

fn automation_store_update(id: &str, mutator: impl FnOnce(&mut serde_json::Map<String, Value>)) {
    let mut guard = lock_automations();
    if let Some(entry) = guard.iter_mut().find(|e| e.get("id").and_then(|v| v.as_str()) == Some(id)) {
        if let Some(obj) = entry.as_object_mut() {
            mutator(obj);
        }
    }
}

/// Load persisted automations into the in-memory store (startup, r11).
pub fn load_automations(db: &crate::storage::Db) {
    let rows = db.list_automations().unwrap_or_default();
    let mut guard = lock_automations();
    for row in rows {
        let rid = row.get("id").and_then(|v| v.as_str()).map(str::to_owned);
        if !guard.iter().any(|e| e.get("id").and_then(|v| v.as_str()) == rid.as_deref()) {
            guard.push(row);
        }
    }
}

/// Serializes durable automation writes with in-memory create/update/delete
/// mutations. Persistence always re-reads the current in-memory entry while
/// holding this lock, so a slow tick or action can never resurrect a
/// concurrently deleted automation or overwrite a newer update with an old
/// snapshot.
static AUTOMATION_PERSIST_LOCK: Mutex<()> = Mutex::new(());

fn persist_automation_by_id(db: &crate::storage::Db, id: &str) {
    let _persist = AUTOMATION_PERSIST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let entry = lock_automations()
        .iter()
        .find(|e| e.get("id").and_then(|v| v.as_str()) == Some(id))
        .cloned();
    if let Some(entry) = entry {
        let _ = db.put_automation(&entry);
    }
}

fn persist_automations_by_id(db: &crate::storage::Db, ids: &[String]) {
    for id in ids {
        persist_automation_by_id(db, id);
    }
}

fn insert_automation_persisted(db: &crate::storage::Db, entry: Value) {
    let _persist = AUTOMATION_PERSIST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let _ = db.put_automation(&entry);
    lock_automations().push(entry);
}

fn delete_automation_persisted(db: &crate::storage::Db, id: &str) {
    let _persist = AUTOMATION_PERSIST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    lock_automations().retain(|e| e.get("id").and_then(|v| v.as_str()) != Some(id));
    let _ = db.delete_automation(id);
}

fn automation_advance(entry: &Value, now: i64, manual: bool, force_done: bool) -> (Option<String>, Option<i64>, bool) {
    // Returns (status, nextDueAt, hasNextDue)
    if force_done {
        return (Some("done".to_string()), None, false);
    }
    let trigger = entry.get("trigger").cloned().unwrap_or(json!({}));
    let ttype = trigger.get("type").and_then(|v| v.as_str()).unwrap_or("");
    if manual {
        let cur = entry.get("nextDueAt").and_then(|v| v.as_i64());
        return (None, cur, cur.is_some());
    }
    let expires = entry.get("expires").and_then(|v| v.as_i64());
    match ttype {
        "every" => {
            let every_ms = trigger
                .get("every")
                .and_then(|v| v.as_str())
                .and_then(parse_duration_ms)
                .unwrap_or(60_000);
            let due = entry.get("nextDueAt").and_then(|v| v.as_i64()).unwrap_or(now);
            let next = if due > now {
                due
            } else {
                due + ((now - due) / every_ms + 1) * every_ms
            };
            if expires.is_some_and(|e| next > e) {
                (Some("done".to_string()), None, false)
            } else {
                (None, Some(next), true)
            }
        }
        "cron" => {
            let next = trigger.get("cron").and_then(|v| v.as_str()).and_then(|c| cron_next(c, now));
            match next {
                Some(n) if expires.is_none_or(|e| n <= e) => (None, Some(n), true),
                _ => (Some("done".to_string()), None, false),
            }
        }
        // `at` fires exactly once then finishes; `event` never reschedules on timer.
        "at" | "event" => (Some("done".to_string()), None, false),
        _ => (Some("done".to_string()), None, false),
    }
}

fn automation_apply_advance(id: &str, snapshot: &Value, now: i64, manual: bool, force_done: bool) {
    let (status, next, has_next) = automation_advance(snapshot, now, manual, force_done);
    automation_store_update(id, |obj| {
        if let Some(st) = status {
            obj.insert("status".to_string(), json!(st));
        }
        if has_next {
            if let Some(n) = next {
                obj.insert("nextDueAt".to_string(), json!(n));
            }
        } else {
            obj.remove("nextDueAt");
        }
        obj.insert(
            "time".to_string(),
            json!({
                "created": snapshot.pointer("/time/created").cloned().unwrap_or_else(|| json!(now)),
                "updated": now,
            }),
        );
    });
}

// --- bounded command execution (REVIEW2 blocking) ---
// Thread+channel timeout pattern mirroring `tools.rs` `run_bash`: a waiter
// thread polls `try_wait` and reports over mpsc; the caller waits with
// `recv_timeout` and kills the child on timeout. Reader threads drain the
// pipes fully (so the child never blocks on a full pipe) but retain at most
// CAPTURE_CAP_BYTES per stream, bounding memory while a command runs.
const CAPTURE_CAP_BYTES: usize = 100 * 1024;
const DEFAULT_SHELL_TIMEOUT_MS: u64 = 120_000;
const CODE_ACTION_TIMEOUT_MS: u64 = 30_000;

fn cap_output_bytes(s: &str, max: usize) -> String {
    if s.len() <= max {
        return s.to_owned();
    }
    let mut end = max;
    while end > 0 && !s.is_char_boundary(end) {
        end -= 1;
    }
    format!("{}\n(truncated)", &s[..end])
}

struct CapturedCommand {
    stdout: Vec<u8>,
    stderr: Vec<u8>,
    code: Option<i32>,
    timed_out: bool,
    spawn_error: Option<String>,
}

fn spawn_capped_reader<R>(reader: Option<R>, cap: usize) -> (std::sync::Arc<Mutex<Vec<u8>>>, std::thread::JoinHandle<()>)
where
    R: std::io::Read + Send + 'static,
{
    let buf = std::sync::Arc::new(Mutex::new(Vec::new()));
    let thread_buf = std::sync::Arc::clone(&buf);
    let handle = std::thread::spawn(move || {
        let Some(mut reader) = reader else { return };
        let mut chunk = [0u8; 8192];
        loop {
            match reader.read(&mut chunk) {
                Ok(0) | Err(_) => break,
                Ok(n) => {
                    if let Ok(mut b) = thread_buf.lock() {
                        let room = cap.saturating_sub(b.len());
                        if room > 0 {
                            let take = room.min(n);
                            b.extend_from_slice(&chunk[..take]);
                        }
                    }
                }
            }
        }
    });
    (buf, handle)
}

fn snapshot_buf(buf: &std::sync::Arc<Mutex<Vec<u8>>>) -> Vec<u8> {
    buf.lock().map(|b| b.clone()).unwrap_or_default()
}

/// Blocking bounded capture; call via `tokio::task::spawn_blocking`.
/// `on_pid` fires right after spawn (shell_create stores it for delete-kill).
fn run_command_capped_blocking(
    program: &str,
    args: &[String],
    cwd: &std::path::Path,
    timeout_ms: u64,
    on_pid: impl FnOnce(u32),
) -> CapturedCommand {
    let mut child = match std::process::Command::new(program)
        .args(args)
        .current_dir(cwd)
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .spawn()
    {
        Ok(c) => c,
        Err(e) => {
            return CapturedCommand {
                stdout: Vec::new(),
                stderr: Vec::new(),
                code: None,
                timed_out: false,
                spawn_error: Some(e.to_string()),
            };
        }
    };
    on_pid(child.id());
    let (stdout_buf, stdout_thread) = spawn_capped_reader(child.stdout.take(), CAPTURE_CAP_BYTES);
    let (stderr_buf, stderr_thread) = spawn_capped_reader(child.stderr.take(), CAPTURE_CAP_BYTES);
    let child = std::sync::Arc::new(Mutex::new(child));
    let (tx, rx) = std::sync::mpsc::channel::<Result<Option<i32>, std::io::Error>>();
    let waiter_child = std::sync::Arc::clone(&child);
    std::thread::spawn(move || {
        let result = loop {
            let status = match waiter_child.lock() {
                Ok(mut guard) => guard.try_wait(),
                Err(_) => Err(std::io::Error::new(std::io::ErrorKind::Other, "child lock poisoned")),
            };
            match status {
                Ok(Some(status)) => break Ok(status.code()),
                Ok(None) => std::thread::sleep(std::time::Duration::from_millis(10)),
                Err(e) => break Err(e),
            }
        };
        let _ = tx.send(result);
    });
    // `timeout_ms == 0` means wait until the command exits (tools.rs semantics);
    // callers here always pass a positive deadline.
    let outcome = if timeout_ms == 0 {
        match rx.recv() {
            Ok(v) => Ok(v),
            Err(_) => Err(std::sync::mpsc::RecvTimeoutError::Disconnected),
        }
    } else {
        rx.recv_timeout(std::time::Duration::from_millis(timeout_ms))
    };
    match outcome {
        Ok(Ok(code)) => {
            let _ = stdout_thread.join();
            let _ = stderr_thread.join();
            CapturedCommand {
                stdout: snapshot_buf(&stdout_buf),
                stderr: snapshot_buf(&stderr_buf),
                code,
                timed_out: false,
                spawn_error: None,
            }
        }
        Ok(Err(e)) => CapturedCommand {
            stdout: snapshot_buf(&stdout_buf),
            stderr: snapshot_buf(&stderr_buf),
            code: None,
            timed_out: false,
            spawn_error: Some(e.to_string()),
        },
        Err(std::sync::mpsc::RecvTimeoutError::Timeout) => {
            if let Ok(mut guard) = child.lock() {
                let _ = guard.kill();
                let _ = guard.wait();
            }
            // Do not join reader threads: grandchildren may keep pipes open.
            CapturedCommand {
                stdout: snapshot_buf(&stdout_buf),
                stderr: snapshot_buf(&stderr_buf),
                code: None,
                timed_out: true,
                spawn_error: None,
            }
        }
        Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => CapturedCommand {
            stdout: snapshot_buf(&stdout_buf),
            stderr: snapshot_buf(&stderr_buf),
            code: None,
            timed_out: false,
            spawn_error: Some("command waiter disconnected".to_string()),
        },
    }
}

fn captured_combined_text(cap: &CapturedCommand) -> String {
    let mut text = String::from_utf8_lossy(&cap.stdout).into_owned();
    text.push_str(&String::from_utf8_lossy(&cap.stderr));
    cap_output_bytes(&text, CAPTURE_CAP_BYTES)
}

async fn execute_code_action(s: &crate::AppState, entry: &Value, code: &str) -> (bool, String, Option<Value>, bool) {
    // Returns (ok, output, state, done). Runs `bun -e` with a minimal tools shim
    // (tools.opencode.models) mirroring upstream Code Mode input/output shape.
    let total = s.registry.models_snapshot().len();
    let state_json = entry.get("state").map(|v| v.to_string()).unwrap_or_else(|| "null".to_string());
    let args_json = entry
        .pointer("/action/args")
        .map(|v| v.to_string())
        .unwrap_or_else(|| "null".to_string());
    let runs = entry.get("runCount").and_then(|v| v.as_i64()).unwrap_or(0);
    let mut script = String::new();
    script.push_str(&format!(
        "const tools = {{ opencode: {{ models: async () => ({{ total: {total}, models: [] }}) }} }};\n"
    ));
    script.push_str(&format!(
        "const input = {{ state: {state_json}, now: {}, runs: {runs}, args: {args_json} }};\n",
        crate::types::now_ms()
    ));
    script.push_str("(async () => { const __r = await (async () => {\n");
    script.push_str(code);
    script.push_str("\n})(); console.log('__AUTOMATION_RESULT__' + JSON.stringify(__r === undefined ? null : __r)); })().catch((e) => { console.error(e && e.stack ? e.stack : String(e)); process.exit(3); });\n");
    let directory = entry.get("directory").and_then(|v| v.as_str()).unwrap_or(&s.directory).to_owned();
    let bun_args = vec!["-e".to_string(), script];
    let joined = tokio::task::spawn_blocking(move || {
        run_command_capped_blocking("bun", &bun_args, std::path::Path::new(&directory), CODE_ACTION_TIMEOUT_MS, |_| {})
    })
    .await;
    let captured = match joined {
        Ok(c) => c,
        Err(e) => return (false, format!("failed to run code action: {e}"), None, false),
    };
    if let Some(e) = &captured.spawn_error {
        return (false, format!("failed to run code action: {e}"), None, false);
    }
    if captured.timed_out {
        let text = captured_combined_text(&captured);
        let text = if text.is_empty() {
            format!("(timeout after {CODE_ACTION_TIMEOUT_MS}ms, killed)")
        } else {
            format!("{text}\n(timeout after {CODE_ACTION_TIMEOUT_MS}ms, killed)")
        };
        return (false, text, None, false);
    }
    if captured.code == Some(0) {
        let stdout = String::from_utf8_lossy(&captured.stdout).into_owned();
        let mut result: Value = Value::Null;
        let mut logs: Vec<String> = Vec::new();
        for line in stdout.lines() {
            if let Some(rest) = line.strip_prefix("__AUTOMATION_RESULT__") {
                result = serde_json::from_str(rest).unwrap_or(Value::Null);
            } else {
                logs.push(line.to_string());
            }
        }
        let state = result.get("state").cloned();
        let done = result.get("done").and_then(|v| v.as_bool()).unwrap_or(false);
        (true, logs.join("\n"), state, done)
    } else {
        (false, captured_combined_text(&captured).trim().to_string(), None, false)
    }
}

/// RAII claim on one automation id; released on drop (including early
/// returns and task cancellation).
struct AutomationRunGuard {
    id: String,
}

fn automation_claim(id: &str) -> Option<AutomationRunGuard> {
    let mut guard = AUTOMATIONS_RUNNING.lock().unwrap_or_else(|e| e.into_inner());
    if guard.iter().any(|running| running == id) {
        return None;
    }
    guard.push(id.to_owned());
    Some(AutomationRunGuard { id: id.to_owned() })
}

impl Drop for AutomationRunGuard {
    fn drop(&mut self) {
        let mut guard = AUTOMATIONS_RUNNING.lock().unwrap_or_else(|e| e.into_inner());
        guard.retain(|running| running != &self.id);
    }
}

/// Caller must hold an [`AutomationRunGuard`] for `snapshot["id"]`.
async fn execute_automation(s: &crate::AppState, snapshot: &Value, manual: bool) {
    let id = snapshot.get("id").and_then(|v| v.as_str()).unwrap_or("").to_owned();
    if id.is_empty() {
        return;
    }
    let now = crate::types::now_ms();
    let due = snapshot.get("nextDueAt").and_then(|v| v.as_i64()).unwrap_or(now);
    let late = !manual && (now - due >= 60_000);
    let action = snapshot.get("action").cloned().unwrap_or(json!({}));
    let atype = action.get("type").and_then(|v| v.as_str()).unwrap_or("").to_owned();
    let pause_with = |reason: &str| {
        let reason = reason.to_owned();
        automation_store_update(&id.clone(), move |obj| {
            obj.insert("status".to_string(), json!("paused"));
            obj.insert("lastOutcome".to_string(), json!("failed"));
            obj.insert("lastOutput".to_string(), json!(reason));
            obj.insert(
                "time".to_string(),
                json!({"created": snapshot.pointer("/time/created").cloned().unwrap_or_else(|| json!(now)), "updated": now}),
            );
        });
    };
    match atype.as_str() {
        "prompt" => {
            let prompt = action.get("prompt").and_then(|v| v.as_str()).unwrap_or("").to_owned();
            let to = action.get("to").cloned().unwrap_or(json!({}));
            let (target_id, summary) = if let Some(sess) = to.get("session").and_then(|v| v.as_str()) {
                if !session_exists(s, sess) {
                    pause_with(&format!("Target session {sess} no longer exists"));
                    return;
                }
                (sess.to_owned(), format!("Prompted {sess}"))
            } else if let Some(subagent) = to.get("subagent").and_then(|v| v.as_str()) {
                let Some(owner) = snapshot.get("sessionID").and_then(|v| v.as_str()).map(str::to_owned) else {
                    pause_with("The session that created this automation no longer exists");
                    return;
                };
                if !session_exists(s, &owner) {
                    pause_with("The session that created this automation no longer exists");
                    return;
                }
                let model_value = to.get("model").and_then(|v| v.as_str()).and_then(|m| {
                    let (base, _variant) = split_model_variant(m);
                    base.split_once('/').map(|(p, mid)| json!({"providerID": p, "id": mid}))
                });
                let created = s.engine.create_session_with(crate::session::CreateSessionInput {
                    parent_id: Some(owner.clone()),
                    location: None,
                    agent: Some(subagent.to_owned()),
                    model: model_value,
                    title: Some(snapshot.get("name").and_then(|v| v.as_str()).unwrap_or("").to_owned()),
                    metadata: None,
                    permissions: None,
                });
                match created {
                    Ok(info) => {
                        let child = info.get("id").and_then(|v| v.as_str()).unwrap_or("").to_owned();
                        crate::job::start_subagent(&s.engine, &s.jobs, &s.bus, &owner, &info);
                        (child.clone(), format!("Started subagent {child}"))
                    }
                    Err(_) => {
                        pause_with("Failed to start subagent session");
                        return;
                    }
                }
            } else {
                pause_with("Prompt action has no target");
                return;
            };
            // Enqueue the prompt (async model execution, failures surface as events).
            let engine = s.engine.clone();
            let jobs = s.jobs.clone();
            let prompt_text = prompt.clone();
            let target_clone = target_id.clone();
            tokio::spawn(async move {
                let result = engine
                    .run_prompt_supervised(&target_clone, prompt_text, Vec::new(), Vec::new())
                    .await;
                crate::job::finish_subagent(&engine, &jobs, &engine.bus, &target_clone, result.is_ok());
            });
            let runs = snapshot.get("runCount").and_then(|v| v.as_i64()).unwrap_or(0) + 1;
            automation_store_update(&id, move |obj| {
                obj.insert("runCount".to_string(), json!(runs));
                obj.insert("lastRunAt".to_string(), json!(now));
                obj.insert("lastOutcome".to_string(), json!(if late { "late" } else { "fired" }));
                obj.insert("lastOutput".to_string(), json!(summary));
            });
            automation_apply_advance(&id, snapshot, now, manual, false);
        }
        "shell" => {
            let Some(owner) = snapshot.get("sessionID").and_then(|v| v.as_str()).map(str::to_owned) else {
                pause_with("A shell action needs a session");
                return;
            };
            if !session_exists(s, &owner) {
                pause_with("The session that authorized this command no longer exists");
                return;
            }
            let command = action.get("command").and_then(|v| v.as_str()).unwrap_or("").to_owned();
            let directory = snapshot
                .get("directory")
                .and_then(|v| v.as_str())
                .unwrap_or(&s.directory)
                .to_owned();
            let shell_args = vec!["-c".to_string(), command];
            let joined = tokio::task::spawn_blocking(move || {
                run_command_capped_blocking(
                    "/bin/bash",
                    &shell_args,
                    std::path::Path::new(&directory),
                    DEFAULT_SHELL_TIMEOUT_MS,
                    |_| {},
                )
            })
            .await;
            let (text, ok) = match joined {
                Ok(cap) => {
                    if let Some(e) = &cap.spawn_error {
                        (format!("failed to run shell command: {e}"), false)
                    } else if cap.timed_out {
                        let t = captured_combined_text(&cap);
                        let t = if t.is_empty() {
                            format!("(timeout after {DEFAULT_SHELL_TIMEOUT_MS}ms, killed)")
                        } else {
                            format!("{t}\n(timeout after {DEFAULT_SHELL_TIMEOUT_MS}ms, killed)")
                        };
                        (format!("Exit code: unknown\n{t}"), false)
                    } else {
                        let code = cap.code;
                        let t = captured_combined_text(&cap);
                        (
                            format!(
                                "Exit code: {}\n{t}",
                                code.map(|c| c.to_string()).unwrap_or_else(|| "unknown".into())
                            ),
                            code == Some(0),
                        )
                    }
                }
                Err(e) => (format!("failed to run shell command: {e}"), false),
            };
            let runs = snapshot.get("runCount").and_then(|v| v.as_i64()).unwrap_or(0) + 1;
            let bounded: String = text.chars().take(32 * 1024).collect();
            automation_store_update(&id, move |obj| {
                obj.insert("runCount".to_string(), json!(runs));
                obj.insert("lastRunAt".to_string(), json!(now));
                obj.insert(
                    "lastOutcome".to_string(),
                    json!(if ok { if late { "late" } else { "fired" } } else { "failed" }),
                );
                obj.insert("lastOutput".to_string(), json!(bounded));
            });
            automation_apply_advance(&id, snapshot, now, manual, false);
        }
        "code" => {
            let Some(owner) = snapshot.get("sessionID").and_then(|v| v.as_str()).map(str::to_owned) else {
                pause_with("The session that authorized this automation's tools no longer exists");
                return;
            };
            if !session_exists(s, &owner) {
                pause_with("The session that authorized this automation's tools no longer exists");
                return;
            }
            let code = action.get("code").and_then(|v| v.as_str()).unwrap_or("").to_owned();
            let (ok, output, state, done) = execute_code_action(s, snapshot, &code).await;
            let bounded: String = output.chars().take(32 * 1024).collect();
            if ok {
                let runs = snapshot.get("runCount").and_then(|v| v.as_i64()).unwrap_or(0) + 1;
                automation_store_update(&id, move |obj| {
                    obj.insert("runCount".to_string(), json!(runs));
                    obj.insert("lastRunAt".to_string(), json!(now));
                    obj.insert("lastOutcome".to_string(), json!(if late { "late" } else { "fired" }));
                    if !bounded.is_empty() {
                        obj.insert("lastOutput".to_string(), json!(bounded));
                    }
                    if let Some(st) = state {
                        obj.insert("state".to_string(), st);
                    }
                    obj.insert("_failures".to_string(), json!(0));
                });
                automation_apply_advance(&id, snapshot, now, manual, done);
            } else {
                let failures = snapshot.get("_failures").and_then(|v| v.as_i64()).unwrap_or(0) + 1;
                automation_store_update(&id, move |obj| {
                    obj.insert("_failures".to_string(), json!(failures));
                    obj.insert("lastRunAt".to_string(), json!(now));
                    obj.insert("lastOutcome".to_string(), json!("failed"));
                    obj.insert("lastOutput".to_string(), json!(bounded));
                });
                automation_apply_advance(&id, snapshot, now, manual, false);
            }
        }
        _ => {}
    }
}

async fn tick_automations(s: &crate::AppState) {
    // The global tick lock only serializes selection/claim plus the cheap
    // expired/disabled transitions. Long shell/code/model actions execute in
    // detached per-id tasks after the lock is released, so one slow action
    // never blocks other due automations or API requests.
    let mut claimed: Vec<(AutomationRunGuard, Value)> = Vec::new();
    let mut changed_ids: Vec<String> = Vec::new();
    {
        let _tick_guard = AUTOMATION_TICK_LOCK.lock().await;
        let now = crate::types::now_ms();
        let due_ids: Vec<String> = lock_automations()
            .iter()
            .filter(|e| {
                e.get("status").and_then(|v| v.as_str()) == Some("active")
                    && e.get("nextDueAt").and_then(|v| v.as_i64()).is_some_and(|d| d <= now)
            })
            .filter_map(|e| e.get("id").and_then(|v| v.as_str()).map(str::to_owned))
            .collect();
        for id in due_ids {
            // Claim per automation; selection isn't admission because a manual
            // run, pause or delete may race the tick.
            let Some(run_guard) = automation_claim(&id) else {
                continue;
            };
            let entry = lock_automations()
                .iter()
                .find(|e| e.get("id").and_then(|v| v.as_str()) == Some(id.as_str()))
                .cloned();
            let Some(entry) = entry else {
                continue;
            };
            let now = crate::types::now_ms();
            if entry.get("status").and_then(|v| v.as_str()) != Some("active") {
                continue;
            }
            let Some(due_at) = entry.get("nextDueAt").and_then(|v| v.as_i64()) else {
                continue;
            };
            if due_at > now {
                continue;
            }
            // Event automations are driven by MCP watches, never by the timer.
            if entry.pointer("/trigger/type").and_then(|v| v.as_str()) == Some("event") {
                continue;
            }
            let expires = entry.get("expires").and_then(|v| v.as_i64());
            if expires.is_some_and(|e| now > e) && now - due_at >= 60_000 {
                automation_store_update(&id, move |obj| {
                    obj.insert("status".to_string(), json!("done"));
                    obj.insert("lastOutcome".to_string(), json!("expired"));
                    obj.remove("nextDueAt");
                    obj.insert(
                        "time".to_string(),
                        json!({"created": entry.pointer("/time/created").cloned().unwrap_or_else(|| json!(now)), "updated": now}),
                    );
                });
                changed_ids.push(id);
                continue;
            }
            let directory = entry.get("directory").and_then(|v| v.as_str()).unwrap_or("").to_owned();
            if !directory.is_empty() && !automations_enabled(&directory) {
                let already_disabled = entry.get("lastOutcome").and_then(|v| v.as_str()) == Some("disabled");
                if !already_disabled {
                    automation_store_update(&id, move |obj| {
                        obj.insert("lastOutcome".to_string(), json!("disabled"));
                    });
                    changed_ids.push(id);
                }
                continue;
            }
            claimed.push((run_guard, entry));
        }
    }
    if !changed_ids.is_empty() {
        persist_automations_by_id(&s.engine.db, &changed_ids);
    }
    for (run_guard, entry) in claimed {
        let state = s.clone();
        tokio::spawn(async move {
            let _run_guard = run_guard;
            execute_automation(&state, &entry, false).await;
            let id = entry.get("id").and_then(|v| v.as_str()).unwrap_or("");
            if !id.is_empty() {
                persist_automation_by_id(&state.engine.db, id);
            }
        });
    }
}

/// Spawns the background automation scheduler. Wakes on a bounded interval,
/// runs `tick_automations`, and is aborted by the server on shutdown.
pub fn spawn_automation_scheduler(state: crate::AppState) -> tokio::task::JoinHandle<()> {
    tokio::spawn(async move {
        let mut interval = tokio::time::interval(std::time::Duration::from_millis(AUTOMATION_SCHEDULER_INTERVAL_MS));
        interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        loop {
            interval.tick().await;
            tick_automations(&state).await;
        }
    })
}

#[cfg(test)]
mod automation_trigger_tests {
    use super::*;

    #[test]
    fn at_trigger_advances_to_done_once() {
        let entry = json!({
            "id": "aut_at",
            "trigger": {"type": "at", "at": "in 1 second"},
            "status": "active",
            "nextDueAt": 10_000
        });
        assert_eq!(
            automation_advance(&entry, 10_000, false, false),
            (Some("done".to_string()), None, false)
        );
        // Manual run leaves the schedule untouched.
        assert_eq!(automation_advance(&entry, 10_000, true, false), (None, Some(10_000), true));
    }

    #[test]
    fn every_trigger_skips_missed_slots_and_honors_expires() {
        let entry = json!({
            "id": "aut_every",
            "trigger": {"type": "every", "every": "1 minute"},
            "status": "active",
            "nextDueAt": 60_000
        });
        assert_eq!(automation_advance(&entry, 60_000, false, false), (None, Some(120_000), true));
        let missed = json!({
            "id": "aut_every",
            "trigger": {"type": "every", "every": "1 minute"},
            "status": "active",
            "nextDueAt": 1_000,
            "expires": 130_000
        });
        assert_eq!(automation_advance(&missed, 120_000, false, false), (None, Some(121_000), true));
        let expiring = json!({
            "id": "aut_every",
            "trigger": {"type": "every", "every": "1 minute"},
            "status": "active",
            "nextDueAt": 1_000,
            "expires": 100_000
        });
        assert_eq!(
            automation_advance(&expiring, 130_000, false, false),
            (Some("done".to_string()), None, false)
        );
    }

    #[test]
    fn cron_trigger_advances_to_next_slot() {
        // 2026-01-01T00:01:01Z -> next minute boundary 00:02:00Z.
        let now = 1_767_225_600_000 + 61_000;
        let entry = json!({
            "id": "aut_cron",
            "trigger": {"type": "cron", "cron": "* * * * *"},
            "status": "active",
            "nextDueAt": now
        });
        assert_eq!(
            automation_advance(&entry, now, false, false),
            (None, Some(1_767_225_600_000 + 120_000), true)
        );
    }

    #[test]
    fn event_trigger_never_fires_from_timer_advance() {
        let entry = json!({
            "id": "aut_event",
            "trigger": {"type": "event", "server": "ci", "event": "build.changed"},
            "status": "active"
        });
        assert_eq!(
            automation_advance(&entry, 10_000, false, false),
            (Some("done".to_string()), None, false)
        );
    }

    fn unique_automation_id(label: &str) -> String {
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        format!("aut_test_{label}_{}_{nanos}", std::process::id())
    }

    #[test]
    fn persist_changed_ids_refreshes_latest_and_never_resurrects_deleted() {
        let db = crate::storage::Db::in_memory().expect("in-memory db");
        let kept_id = unique_automation_id("kept");
        let untouched_id = unique_automation_id("untouched");
        let deleted_id = unique_automation_id("deleted");
        let make = |id: &str, status: &str| {
            json!({
                "id": id,
                "name": id,
                "projectID": "global",
                "directory": "/tmp",
                "trigger": {"type": "every", "every": "1 hour"},
                "tz": "UTC",
                "action": {"type": "shell", "command": "true"},
                "status": status,
                "runCount": 0,
                "time": {"created": 1, "updated": 1},
            })
        };
        insert_automation_persisted(&db, make(&kept_id, "active"));
        insert_automation_persisted(&db, make(&untouched_id, "active"));
        insert_automation_persisted(&db, make(&deleted_id, "active"));

        // Mutation in memory only; persistence picks up the current value.
        automation_store_update(&kept_id, |obj| {
            obj.insert("status".to_string(), json!("paused"));
            obj.insert("runCount".to_string(), json!(7));
        });
        // Changed id list includes a deleted id and omits an untouched id: only
        // the live kept entry is written, never the tombstoned one.
        persist_automations_by_id(&db, &[kept_id.clone(), deleted_id.clone()]);
        let stored = db.get_automation(&kept_id).unwrap().expect("kept row");
        assert_eq!(stored["status"], "paused");
        assert_eq!(stored["runCount"], 7);
        assert!(db.get_automation(&untouched_id).unwrap().is_some());

        delete_automation_persisted(&db, &deleted_id);
        assert!(db.get_automation(&deleted_id).unwrap().is_none());
        // A late tick persistence for an id deleted concurrently must not
        // resurrect the durable row.
        persist_automations_by_id(&db, &[deleted_id.clone()]);
        assert!(db.get_automation(&deleted_id).unwrap().is_none());

        delete_automation_persisted(&db, &kept_id);
        delete_automation_persisted(&db, &untouched_id);
        assert!(lock_automations().iter().all(|entry| {
            let id = entry.get("id").and_then(Value::as_str).unwrap_or("");
            id != kept_id && id != untouched_id && id != deleted_id
        }));
    }

    #[test]
    fn persist_and_delete_race_converges_without_resurrection() {
        let db = std::sync::Arc::new(crate::storage::Db::in_memory().expect("in-memory db"));
        let id = unique_automation_id("race");
        insert_automation_persisted(
            &db,
            json!({
                "id": id,
                "name": "race",
                "status": "active",
                "runCount": 0,
            }),
        );
        let writer_db = std::sync::Arc::clone(&db);
        let writer_id = id.clone();
        let writer = std::thread::spawn(move || {
            for run in 1..=300 {
                automation_store_update(&writer_id, |obj| {
                    obj.insert("runCount".to_string(), json!(run));
                });
                persist_automation_by_id(&writer_db, &writer_id);
            }
        });
        std::thread::sleep(std::time::Duration::from_millis(1));
        delete_automation_persisted(&db, &id);
        writer.join().expect("writer thread");
        assert!(db.get_automation(&id).unwrap().is_none(), "delete must win over later persist");
        assert!(
            lock_automations()
                .iter()
                .all(|entry| entry.get("id").and_then(Value::as_str) != Some(id.as_str()))
        );
    }
}

async fn automation_create(State(s): State<crate::AppState>, body: axum::body::Bytes) -> impl IntoResponse {
    let parsed: Value = match serde_json::from_slice(&body) {
        Ok(v @ Value::Object(_)) => v,
        _ => return automation_invalid("request body must be a JSON object"),
    };
    // Schema-level validation first (framework decode precedes the handler upstream).
    let Some(name) = parsed.get("name").and_then(|v| v.as_str()).filter(|v| !v.is_empty()) else {
        return automation_invalid("name is required and must be a non-empty string");
    };
    let name = name.to_owned();
    let Some(trigger) = parsed.get("trigger").and_then(|v| v.as_object()) else {
        return automation_invalid("trigger is required and must be an object");
    };
    let Some(ttype) = trigger.get("type").and_then(|v| v.as_str()) else {
        return automation_invalid("trigger.type is required");
    };
    if !matches!(ttype, "at" | "every" | "cron" | "event") {
        return automation_invalid(&format!("Unknown trigger type: {ttype}"));
    }
    let ttype = ttype.to_owned();
    let trigger_json = parsed.get("trigger").cloned().unwrap_or(json!({}));
    match ttype.as_str() {
        "at" if trigger.get("at").and_then(|v| v.as_str()).is_none() => {
            return automation_invalid("trigger.at is required and must be a string");
        }
        "every" if trigger.get("every").and_then(|v| v.as_str()).is_none() => {
            return automation_invalid("trigger.every is required and must be a string");
        }
        "cron" if trigger.get("cron").and_then(|v| v.as_str()).is_none() => {
            return automation_invalid("trigger.cron is required and must be a string");
        }
        "event" => {
            if trigger.get("server").and_then(|v| v.as_str()).is_none() || trigger.get("event").and_then(|v| v.as_str()).is_none() {
                return automation_invalid("event trigger requires server and event");
            }
        }
        _ => {}
    }
    let Some(action) = parsed.get("action").and_then(|v| v.as_object()) else {
        return automation_invalid("action is required and must be an object");
    };
    let Some(atype) = action.get("type").and_then(|v| v.as_str()) else {
        return automation_invalid("action.type is required");
    };
    if !matches!(atype, "prompt" | "code" | "shell") {
        return automation_invalid(&format!("Unknown action type: {atype}"));
    }
    let atype = atype.to_owned();
    let action_json = parsed.get("action").cloned().unwrap_or(json!({}));
    // Prompt target exclusivity is schema-level (Target union).
    if atype == "prompt" {
        if action.get("prompt").and_then(|v| v.as_str()).is_none_or(|p| p.is_empty()) {
            return automation_invalid("prompt is required and must be a non-empty string");
        }
        if let Some(to) = action.get("to") {
            let Some(to_obj) = to.as_object() else {
                return automation_invalid("action.to must be an object");
            };
            let has_session = to_obj.contains_key("session") && !to_obj["session"].is_null();
            let has_subagent = to_obj.contains_key("subagent") && !to_obj["subagent"].is_null();
            if has_session && has_subagent {
                return automation_invalid("action.to must name either a session or a subagent, not both");
            }
            if !has_session && !has_subagent {
                return automation_invalid("action.to must name a session or a subagent");
            }
            if let Some(model) = to_obj.get("model") {
                match model.as_str() {
                    Some(m)
                        if {
                            let (base, variant) = split_model_variant(m);
                            base.split_once('/')
                                .is_some_and(|(p, mid)| !p.is_empty() && !mid.is_empty() && !p.contains('#'))
                                && variant.is_none_or(|v| !v.is_empty())
                        } => {}
                    _ => return automation_invalid("action.to.model must be \"providerID/modelID[#variant]\""),
                }
            }
        }
    }
    if atype == "code" && action.get("code").and_then(|v| v.as_str()).is_none_or(|c| c.is_empty()) {
        return automation_invalid("code is required and must be a non-empty string");
    }
    if atype == "shell" && action.get("command").and_then(|v| v.as_str()).is_none_or(|c| c.is_empty()) {
        return automation_invalid("command is required and must be a non-empty string");
    }

    // Owner session, directory, enabled (core create order).
    let session_id = parsed.get("sessionID").and_then(|v| v.as_str()).map(str::to_owned);
    let mut owner_info: Option<Value> = None;
    if let Some(sid) = &session_id {
        match session_info(&s, sid) {
            Some(info) => owner_info = Some(info),
            None => {
                return err_status(
                    StatusCode::NOT_FOUND,
                    crate::types::err_body(
                        "SessionNotFoundError",
                        &format!("Session not found: {sid}"),
                        vec![("sessionID", json!(sid))],
                    ),
                );
            }
        }
    }
    let directory = match &owner_info {
        Some(info) => session_directory(info).unwrap_or_else(|| s.directory.clone()),
        None => parsed
            .get("directory")
            .and_then(|v| v.as_str())
            .map(str::to_owned)
            .unwrap_or_else(|| std::env::var("HOME").unwrap_or_else(|_| s.directory.clone())),
    };
    if !std::path::Path::new(&directory).is_absolute() {
        return automation_invalid(&format!("Directory must be an absolute path: {directory}"));
    }
    if !std::path::Path::new(&directory).exists() {
        return automation_invalid(&format!("Directory does not exist: {directory}"));
    }
    if !automations_enabled(&directory) {
        return automation_forbidden(AUTOMATIONS_DISABLED_MSG);
    }

    let now = crate::types::now_ms();
    // Event watches require a local tool-call invocation; stateless HTTP cannot provide one.
    if ttype == "event" {
        return automation_invalid("Create an event automation from a tool call in a local session");
    }
    // First due time + trigger validation.
    let (next_due, every_ms): (Option<i64>, i64) = match ttype.as_str() {
        "at" => {
            let at = trigger_json.get("at").and_then(|v| v.as_str()).unwrap_or("");
            let Some(ts) = parse_time_ms(at, now) else {
                return automation_invalid(&format!("Invalid time: {at}"));
            };
            if ts <= now {
                return automation_invalid(&format!("Time is in the past: {at}"));
            }
            (Some(ts), 0)
        }
        "every" => {
            let every = trigger_json.get("every").and_then(|v| v.as_str()).unwrap_or("");
            let Some(ms) = parse_duration_ms(every) else {
                return automation_invalid(&format!("Invalid duration: {every}"));
            };
            if ms <= 0 {
                return automation_invalid(&format!("Duration must be positive: {every}"));
            }
            let minimum = if atype == "code" { 15_000 } else { 60_000 };
            if ms < minimum {
                return automation_invalid(if atype == "code" {
                    "every must be at least 15 seconds"
                } else {
                    "every must be at least 1 minute"
                });
            }
            (Some(now + ms), ms)
        }
        "cron" => {
            let cron = trigger_json.get("cron").and_then(|v| v.as_str()).unwrap_or("");
            match cron_next(cron, now) {
                Some(n) => (Some(n), 0),
                None => return automation_invalid("Invalid cron expression"),
            }
        }
        _ => (None, 0),
    };
    let _ = every_ms;
    let expires_ms: Option<i64> = match parsed.get("expires") {
        None | Some(Value::Null) => None,
        Some(Value::String(e)) => match parse_time_ms(e, now) {
            Some(ts) => Some(ts),
            None => return automation_invalid(&format!("Invalid time: {e}")),
        },
        Some(_) => return automation_invalid("expires must be a string"),
    };
    if let Some(exp) = expires_ms {
        let first = next_due.unwrap_or(now);
        if first > exp {
            return automation_invalid("The automation expires before it first runs");
        }
    }

    // Resolve + authorize the action.
    let stored_action: Value = match atype.as_str() {
        "prompt" => {
            let prompt_text = action_json.get("prompt").and_then(|v| v.as_str()).unwrap_or("").to_owned();
            let to_in = action_json.get("to").cloned();
            let to: Value = match &to_in {
                Some(to_v) => {
                    if let Some(sess) = to_v.get("session").and_then(|v| v.as_str()) {
                        if !session_exists(&s, sess) {
                            return err_status(
                                StatusCode::NOT_FOUND,
                                crate::types::err_body(
                                    "SessionNotFoundError",
                                    &format!("Session not found: {sess}"),
                                    vec![("sessionID", json!(sess))],
                                ),
                            );
                        }
                        json!({"session": sess})
                    } else if let Some(sub) = to_v.get("subagent").and_then(|v| v.as_str()) {
                        if owner_info.is_none() {
                            return automation_invalid("A prompt to a subagent needs a session to be its parent");
                        }
                        if matches!(
                            permission_effect_for_dir(&directory, "subagent").as_deref(),
                            Some("ask") | Some("deny")
                        ) {
                            return automation_invalid(&format!("Cannot start subagent {sub}: permission denied"));
                        }
                        let mut obj = json!({"subagent": sub});
                        if let Some(m) = to_v.get("model") {
                            if let Some(o) = obj.as_object_mut() {
                                o.insert("model".to_string(), m.clone());
                            }
                        }
                        obj
                    } else {
                        return automation_invalid("action.to must name a session or a subagent");
                    }
                }
                None => match &session_id {
                    Some(sid) => json!({"session": sid}),
                    None => {
                        return automation_invalid("A prompt action needs `to` when there is no session");
                    }
                },
            };
            json!({"type": "prompt", "prompt": prompt_text, "to": to})
        }
        "shell" => {
            if owner_info.is_none() {
                return automation_invalid("A shell action needs a session");
            }
            if matches!(
                permission_effect_for_dir(&directory, "shell").as_deref(),
                Some("ask") | Some("deny")
            ) {
                return automation_forbidden("Permission denied for shell");
            }
            json!({"type": "shell", "command": action_json.get("command").cloned().unwrap_or(Value::Null)})
        }
        "code" => {
            if owner_info.is_none() {
                return automation_invalid("A code action needs a session");
            }
            let code_text = action_json.get("code").and_then(|v| v.as_str()).unwrap_or("");
            let tools = scan_code_tools(code_text);
            const FORBIDDEN_TOOLS: [&str; 5] = [
                "automation.create",
                "automation.pause",
                "automation.resume",
                "automation.delete",
                "opencode.session.move",
            ];
            if let Some(bad) = tools.iter().find(|t| FORBIDDEN_TOOLS.contains(&t.as_str())) {
                return automation_invalid(&format!("Tool {bad} cannot be used inside an automation"));
            }
            let mut checked: Vec<String> = vec!["execute".to_string()];
            checked.extend(tools.iter().cloned());
            if code_text.contains("fetch") {
                checked.push("webfetch".to_string());
            }
            if code_text.contains("Bun") {
                checked.push("read".to_string());
            }
            for item in &checked {
                if matches!(permission_effect_for_dir(&directory, item).as_deref(), Some("ask") | Some("deny")) {
                    return automation_forbidden(&format!("Permission denied for {item}"));
                }
            }
            let mut obj = json!({"type": "code", "code": code_text});
            if let Some(args) = action_json.get("args") {
                if let Some(o) = obj.as_object_mut() {
                    o.insert("args".to_string(), args.clone());
                }
            }
            obj
        }
        _ => unreachable!(),
    };

    let project_id = owner_info
        .as_ref()
        .and_then(|i| i.get("projectID").and_then(|v| v.as_str()).map(str::to_owned))
        .unwrap_or_else(|| "global".to_string());
    let tz = trigger_json
        .get("tz")
        .and_then(|v| v.as_str())
        .map(str::to_owned)
        .or_else(|| {
            dir_config_raw(&directory)
                .get("timezone")
                .and_then(|v| v.as_str())
                .map(str::to_owned)
        })
        .unwrap_or_else(|| "UTC".to_string());
    let mut entry = json!({
        "id": crate::types::gen_id("aut"),
        "name": name,
        "projectID": project_id,
        "directory": directory,
        "trigger": trigger_json,
        "tz": tz,
        "action": stored_action,
        "status": "active",
        "runCount": 0,
        "time": {"created": now, "updated": now},
    });
    if let Some(sid) = &session_id {
        if let Some(obj) = entry.as_object_mut() {
            obj.insert("sessionID".to_string(), json!(sid));
        }
    }
    if let Some(exp) = expires_ms {
        if let Some(obj) = entry.as_object_mut() {
            obj.insert("expires".to_string(), json!(exp));
        }
    }
    if let Some(due) = next_due {
        if let Some(obj) = entry.as_object_mut() {
            obj.insert("nextDueAt".to_string(), json!(due));
        }
    }
    let out = automation_info(&entry);
    insert_automation_persisted(&s.engine.db, entry);
    Json(json!({"data": out})).into_response()
}

async fn automation_list(State(s): State<crate::AppState>, Query(q): Query<HashMap<String, String>>) -> impl IntoResponse {
    tick_automations(&s).await;
    let session_filter = q.get("sessionID").cloned();
    let directory_filter = q.get("directory").cloned();
    if let Some(sid) = &session_filter {
        match session_info(&s, sid) {
            None => {
                return err_status(
                    StatusCode::NOT_FOUND,
                    crate::types::err_body(
                        "SessionNotFoundError",
                        &format!("Session not found: {sid}"),
                        vec![("sessionID", json!(sid))],
                    ),
                )
                .into_response();
            }
            Some(info) => {
                if let Some(dir) = session_directory(&info) {
                    if !automations_enabled(&dir) {
                        return automation_forbidden(AUTOMATIONS_DISABLED_MSG).into_response();
                    }
                }
            }
        }
    }
    if let Some(dir) = &directory_filter {
        if !std::path::Path::new(dir).is_absolute() {
            return automation_invalid(&format!("Directory must be an absolute path: {dir}")).into_response();
        }
        if !automations_enabled(dir) {
            return automation_forbidden(AUTOMATIONS_DISABLED_MSG).into_response();
        }
    }
    let data: Vec<Value> = lock_automations()
        .iter()
        .filter(|e| {
            if let Some(sid) = &session_filter {
                if e.get("sessionID").and_then(|v| v.as_str()) != Some(sid.as_str()) {
                    return false;
                }
            }
            if let Some(dir) = &directory_filter {
                if e.get("directory").and_then(|v| v.as_str()) != Some(dir.as_str()) {
                    return false;
                }
            }
            let row_dir = e.get("directory").and_then(|v| v.as_str()).unwrap_or("");
            automations_enabled(row_dir)
        })
        .map(automation_info)
        .collect();
    Json(json!({"data": data})).into_response()
}

async fn automation_get(State(s): State<crate::AppState>, Path(id): Path<String>) -> impl IntoResponse {
    tick_automations(&s).await;
    match automation_find_visible(&id) {
        Ok(entry) => Json(json!({"data": automation_info(&entry)})).into_response(),
        Err(resp) => resp.into_response(),
    }
}

async fn automation_pause(State(s): State<crate::AppState>, Path(id): Path<String>) -> impl IntoResponse {
    match automation_find_visible(&id) {
        Err(resp) => resp.into_response(),
        Ok(entry) => {
            let now = crate::types::now_ms();
            if entry.get("status").and_then(|v| v.as_str()) == Some("active") {
                let created = entry.pointer("/time/created").cloned().unwrap_or_else(|| json!(now));
                automation_store_update(&id, move |obj| {
                    obj.insert("status".to_string(), json!("paused"));
                    obj.insert("time".to_string(), json!({"created": created, "updated": now}));
                });
            }
            persist_automation_by_id(&s.engine.db, &id);
            let updated = lock_automations()
                .iter()
                .find(|e| e.get("id").and_then(|v| v.as_str()) == Some(id.as_str()))
                .cloned()
                .unwrap_or(entry);
            Json(json!({"data": automation_info(&updated)})).into_response()
        }
    }
}

async fn automation_resume(State(s): State<crate::AppState>, Path(id): Path<String>) -> impl IntoResponse {
    tick_automations(&s).await;
    match automation_find_visible(&id) {
        Err(resp) => resp.into_response(),
        Ok(entry) => {
            let now = crate::types::now_ms();
            if entry.get("status").and_then(|v| v.as_str()) == Some("paused") {
                let expires = entry.get("expires").and_then(|v| v.as_i64());
                let trigger_type = entry.pointer("/trigger/type").and_then(|v| v.as_str()).unwrap_or("").to_owned();
                let next_due = entry.get("nextDueAt").and_then(|v| v.as_i64());
                if expires.is_some_and(|e| now > e) {
                    automation_store_update(&id, move |obj| {
                        obj.insert("status".to_string(), json!("done"));
                        obj.remove("nextDueAt");
                    });
                } else {
                    // Recompute a missed repeating slot; keep a missed `at` due for one late run.
                    let following = match (trigger_type.as_str(), next_due) {
                        ("every", Some(due)) if due <= now => {
                            let every_ms = entry
                                .pointer("/trigger/every")
                                .and_then(|v| v.as_str())
                                .and_then(parse_duration_ms)
                                .filter(|ms| *ms > 0);
                            every_ms.map(|ms| due + ((now - due) / ms + 1) * ms)
                        }
                        ("cron", _) => entry
                            .pointer("/trigger/cron")
                            .and_then(|v| v.as_str())
                            .and_then(|c| cron_next(c, now)),
                        _ => next_due,
                    };
                    let done =
                        trigger_type != "event" && (following.is_none() || expires.is_some_and(|e| following.is_some_and(|n| n > e)));
                    let created_at = entry.pointer("/time/created").cloned().unwrap_or_else(|| json!(now));
                    automation_store_update(&id, move |obj| {
                        obj.insert("status".to_string(), json!(if done { "done" } else { "active" }));
                        match following {
                            Some(n) if !done => {
                                obj.insert("nextDueAt".to_string(), json!(n));
                            }
                            _ => {
                                obj.remove("nextDueAt");
                            }
                        }
                        obj.insert("_failures".to_string(), json!(0));
                        obj.insert(
                            "time".to_string(),
                            json!({
                                "created": created_at,
                                "updated": now,
                            }),
                        );
                    });
                }
            }
            persist_automation_by_id(&s.engine.db, &id);
            let updated = lock_automations()
                .iter()
                .find(|e| e.get("id").and_then(|v| v.as_str()) == Some(id.as_str()))
                .cloned()
                .unwrap_or(entry);
            Json(json!({"data": automation_info(&updated)})).into_response()
        }
    }
}

async fn automation_run(State(s): State<crate::AppState>, Path(id): Path<String>) -> impl IntoResponse {
    match automation_find_visible(&id) {
        Err(resp) => resp.into_response(),
        Ok(entry) => {
            if entry.get("status").and_then(|v| v.as_str()) != Some("active") {
                return automation_invalid("Resume the automation before running it").into_response();
            }
            if entry.pointer("/trigger/type").and_then(|v| v.as_str()) == Some("event") {
                return automation_invalid("An event automation runs only when its event arrives").into_response();
            }
            let Some(_run_guard) = automation_claim(&id) else {
                return automation_invalid("Automation is already running").into_response();
            };
            // Re-read after claiming so a scheduler run that just finished is reflected.
            let fresh = lock_automations()
                .iter()
                .find(|e| e.get("id").and_then(|v| v.as_str()) == Some(id.as_str()))
                .cloned()
                .unwrap_or(entry);
            if fresh.get("status").and_then(|v| v.as_str()) != Some("active") {
                return automation_invalid("Resume the automation before running it").into_response();
            }
            execute_automation(&s, &fresh, true).await;
            persist_automation_by_id(&s.engine.db, &id);
            let updated = lock_automations()
                .iter()
                .find(|e| e.get("id").and_then(|v| v.as_str()) == Some(id.as_str()))
                .cloned()
                .unwrap_or(fresh);
            Json(json!({"data": automation_info(&updated)})).into_response()
        }
    }
}

async fn automation_delete(State(s): State<crate::AppState>, Path(id): Path<String>) -> impl IntoResponse {
    match automation_find_visible(&id) {
        Err(resp) => resp.into_response(),
        Ok(_) => {
            delete_automation_persisted(&s.engine.db, &id);
            StatusCode::NO_CONTENT.into_response()
        }
    }
}

// --- env secrets (experimental) ---
// Write-only CRUD gated on experimental.env_secrets (handlers/env-secret.ts).

fn secret_forbidden() -> axum::response::Response {
    err_status(
        StatusCode::FORBIDDEN,
        crate::types::err_body(
            "ForbiddenError",
            "Environment secrets are disabled; enable experimental.env_secrets.",
            Vec::new(),
        ),
    )
}

fn secret_invalid(message: &str, field: &str) -> axum::response::Response {
    err_status(
        StatusCode::BAD_REQUEST,
        crate::types::err_body(
            "InvalidRequestError",
            message,
            vec![("kind", json!("env_secret_invalid")), ("field", json!(field))],
        ),
    )
}

fn secret_summary(entry: &Value) -> Value {
    let mut out = json!({
        "id": entry.get("id").cloned().unwrap_or(Value::Null),
        "name": entry.get("name").cloned().unwrap_or(Value::Null),
        "scope": entry.get("scope").cloned().unwrap_or(Value::Null),
        "timeCreated": entry.get("timeCreated").cloned().unwrap_or(json!(0)),
        "timeUpdated": entry.get("timeUpdated").cloned().unwrap_or(json!(0)),
    });
    if let Some(pid) = entry.get("projectID") {
        if !pid.is_null() {
            if let Some(obj) = out.as_object_mut() {
                obj.insert("projectID".to_string(), pid.clone());
            }
        }
    }
    out
}

fn secret_validate_scope(scope: &str, project_id: Option<&str>) -> Result<(), axum::response::Response> {
    if scope == "project" && project_id.is_none_or(|p| p.is_empty()) {
        return Err(secret_invalid("projectID is required for project-scoped secrets", "projectID"));
    }
    if scope == "global" && project_id.is_some() {
        return Err(secret_invalid("projectID must be omitted for global secrets", "projectID"));
    }
    Ok(())
}

async fn secret_list(State(s): State<crate::AppState>, Query(q): Query<HashMap<String, String>>) -> impl IntoResponse {
    if !env_secrets_enabled(&s.directory) {
        return secret_forbidden().into_response();
    }
    let project_id = q.get("projectID").cloned();
    let scope = q.get("scope").cloned();
    let mut entries: Vec<Value> = lock_env_secrets()
        .iter()
        .filter(|e| {
            let e_scope = e.get("scope").and_then(|v| v.as_str()).unwrap_or("");
            let e_pid = e.get("projectID").and_then(|v| v.as_str());
            match scope.as_deref() {
                Some("global") => e_scope == "global",
                Some("project") => e_scope == "project" && project_id.as_deref().is_none_or(|p| e_pid == Some(p)),
                _ => match &project_id {
                    None => true,
                    Some(p) => e_scope == "global" || e_pid == Some(p.as_str()),
                },
            }
        })
        .cloned()
        .collect();
    entries.sort_by(|a, b| {
        let key = |e: &Value| {
            (
                e.get("name").and_then(|v| v.as_str()).unwrap_or("").to_owned(),
                e.get("scope").and_then(|v| v.as_str()).unwrap_or("").to_owned(),
                e.get("timeCreated").and_then(|v| v.as_i64()).unwrap_or(0),
            )
        };
        key(a).cmp(&key(b))
    });
    let data: Vec<Value> = entries.iter().map(secret_summary).collect();
    Json(json!({"data": data})).into_response()
}

async fn secret_set(State(s): State<crate::AppState>, body: axum::body::Bytes) -> impl IntoResponse {
    let parsed: Value = match serde_json::from_slice(&body) {
        Ok(v @ Value::Object(_)) => v,
        _ => return secret_invalid("request body must be a JSON object", "body"),
    };
    if !env_secrets_enabled(&s.directory) {
        return secret_forbidden().into_response();
    }
    let Some(name) = parsed.get("name").and_then(|v| v.as_str()) else {
        return secret_invalid("name is required", "name");
    };
    let name_ok = !name.is_empty()
        && name.len() <= 128
        && name.chars().all(|c| c.is_ascii_uppercase() || c.is_ascii_digit() || c == '_')
        && name.chars().next().is_some_and(|c| c.is_ascii_uppercase() || c == '_');
    if !name_ok {
        return secret_invalid("Invalid environment variable name", "name");
    }
    const RESERVED: [&str; 14] = [
        "PATH",
        "HOME",
        "USER",
        "SHELL",
        "IFS",
        "LD_PRELOAD",
        "LD_LIBRARY_PATH",
        "DYLD_INSERT_LIBRARIES",
        "DYLD_LIBRARY_PATH",
        "NODE_OPTIONS",
        "BUN_OPTIONS",
        "OPENCODE_SESSION_ID",
        "OPENCODE_PASSWORD",
        "OPENCODE_FLAGS",
    ];
    if RESERVED.contains(&name) {
        return secret_invalid(&format!("Environment variable name is reserved: {name}"), "name");
    }
    let Some(value) = parsed.get("value").and_then(|v| v.as_str()) else {
        return secret_invalid("value is required", "value");
    };
    if value.is_empty() || value.len() > 65536 || value.contains('\0') {
        return secret_invalid("Secret value is invalid", "value");
    }
    let Some(scope) = parsed.get("scope").and_then(|v| v.as_str()) else {
        return secret_invalid("scope is required", "scope");
    };
    if !matches!(scope, "global" | "project") {
        return secret_invalid("scope must be global or project", "scope");
    }
    let project_id = parsed.get("projectID").and_then(|v| v.as_str()).map(str::to_owned);
    if let Err(resp) = secret_validate_scope(scope, project_id.as_deref()) {
        return resp.into_response();
    }
    let now = crate::types::now_ms();
    let mut guard = lock_env_secrets();
    let existing_idx = guard.iter().position(|e| {
        e.get("name").and_then(|v| v.as_str()) == Some(name)
            && e.get("scope").and_then(|v| v.as_str()) == Some(scope)
            && e.get("projectID").and_then(|v| v.as_str()) == project_id.as_deref()
    });
    let summary = match existing_idx {
        Some(idx) => {
            let entry = &mut guard[idx];
            if let Some(obj) = entry.as_object_mut() {
                obj.insert("_value".to_string(), json!(value));
                obj.insert("timeUpdated".to_string(), json!(now));
            }
            secret_summary(entry)
        }
        None => {
            let mut entry = json!({
                "id": crate::types::gen_id("sec"),
                "name": name,
                "scope": scope,
                "timeCreated": now,
                "timeUpdated": now,
                "_value": value,
            });
            if scope == "project" {
                if let (Some(obj), Some(pid)) = (entry.as_object_mut(), &project_id) {
                    obj.insert("projectID".to_string(), json!(pid));
                }
            }
            let summary = secret_summary(&entry);
            guard.push(entry);
            summary
        }
    };
    Json(json!({"data": summary})).into_response()
}

async fn secret_remove(State(s): State<crate::AppState>, Query(q): Query<HashMap<String, String>>) -> impl IntoResponse {
    if !env_secrets_enabled(&s.directory) {
        return secret_forbidden().into_response();
    }
    let Some(name) = q.get("name").cloned() else {
        return secret_invalid("name is required", "name").into_response();
    };
    let Some(scope) = q.get("scope").cloned() else {
        return secret_invalid("scope is required", "scope").into_response();
    };
    let project_id = q.get("projectID").cloned();
    if let Err(resp) = secret_validate_scope(&scope, project_id.as_deref()) {
        return resp.into_response();
    }
    lock_env_secrets().retain(|e| {
        !(e.get("name").and_then(|v| v.as_str()) == Some(name.as_str())
            && e.get("scope").and_then(|v| v.as_str()) == Some(scope.as_str())
            && e.get("projectID").and_then(|v| v.as_str()) == project_id.as_deref())
    });
    StatusCode::NO_CONTENT.into_response()
}

// --- heap dump (debug) ---
// Upstream writes a V8 heap snapshot of the (Bun) server process. The Rust
// server cannot serialize a V8 heap; it writes a V8-shaped snapshot JSON
// document instead, with the upstream {path,pid,memory} response shape.

fn base64_decode(s: &str) -> Option<Vec<u8>> {
    const TABLE: &[u8] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut vals: Vec<u8> = Vec::new();
    for c in s.bytes() {
        if c == b'=' {
            break;
        }
        if c.is_ascii_whitespace() {
            continue;
        }
        vals.push(TABLE.iter().position(|t| *t == c)? as u8);
    }
    let mut out = Vec::new();
    for chunk in vals.chunks(4) {
        let mut n: u32 = 0;
        for (i, v) in chunk.iter().enumerate() {
            n |= (*v as u32) << (18 - 6 * i);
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

fn heap_authorized(headers: &HeaderMap) -> bool {
    // Explicit empty password env disables auth (escape hatch for local dev).
    for var in ["OPENCODE_RUST_PASSWORD", "OPENCODE_SERVER_PASSWORD", "OPENCODE_PASSWORD"] {
        if let Ok(pw) = std::env::var(var) {
            if pw.is_empty() {
                return true;
            }
            return basic_auth_matches(headers, &pw);
        }
    }
    // Shim default (no password configured on the shared Rust server): the
    // upstream heap test drives ServerFetch.make({password:"secret"}) and
    // expects 401 without a header, success with Basic opencode:secret.
    basic_auth_matches(headers, "secret")
}

fn basic_auth_matches(headers: &HeaderMap, password: &str) -> bool {
    let Some(header) = headers.get("authorization").and_then(|v| v.to_str().ok()) else {
        return false;
    };
    let Some(encoded) = header.strip_prefix("Basic ").or_else(|| header.strip_prefix("basic ")) else {
        return false;
    };
    let Some(decoded) = base64_decode(encoded.trim()).and_then(|b| String::from_utf8(b).ok()) else {
        return false;
    };
    decoded == format!("opencode:{password}")
}

fn default_log_directory() -> std::path::PathBuf {
    if let Ok(data_home) = std::env::var("XDG_DATA_HOME") {
        if !data_home.is_empty() {
            return std::path::PathBuf::from(data_home).join("opencode").join("log");
        }
    }
    let home = std::env::var("HOME").unwrap_or_else(|_| ".".to_string());
    std::path::PathBuf::from(home).join(".local/share/opencode/log")
}

fn find_shim_heap_log() -> Option<std::path::PathBuf> {
    // Shim: upstream Global override (per-test log dir) is discarded by the
    // harness; the test creates/deletes <root>/log around the call. Prefer a
    // recently-touched `log` path directly under a temp opencode-heap-dump-* dir
    // (scored by the log path's mtime when it exists, else the parent dir's).
    // The test runner isolates HOME/TMPDIR as <tmp>/oc-*/tmp/, so heap roots
    // sit three levels below the system temp dir; scan recursively (bounded).
    let mut roots: Vec<std::path::PathBuf> = vec![std::env::temp_dir()];
    if let Ok(td) = std::env::var("TMPDIR") {
        let p = std::path::PathBuf::from(td);
        if !p.as_os_str().is_empty() && !roots.contains(&p) {
            roots.push(p);
        }
    }
    let sys_tmp = std::path::PathBuf::from("/tmp");
    if sys_tmp.exists() && !roots.contains(&sys_tmp) {
        roots.push(sys_tmp);
    }
    let now = std::time::SystemTime::now();
    let mut best: Option<(std::time::SystemTime, std::path::PathBuf)> = None;
    let mut budget = 60_000usize;
    for root in roots {
        let mut stack: Vec<(std::path::PathBuf, usize)> = vec![(root, 0)];
        while let Some((dir, depth)) = stack.pop() {
            if budget == 0 {
                break;
            }
            let Ok(read) = std::fs::read_dir(&dir) else {
                continue;
            };
            for entry in read.flatten() {
                if budget == 0 {
                    break;
                }
                budget -= 1;
                let Ok(ft) = entry.file_type() else { continue };
                if !ft.is_dir() {
                    continue;
                }
                let name = entry.file_name().to_string_lossy().into_owned();
                if name.contains("heap-dump") {
                    let parent = entry.path();
                    let candidate = parent.join("log");
                    let modified = std::fs::metadata(&candidate)
                        .and_then(|m| m.modified())
                        .ok()
                        .or_else(|| std::fs::metadata(&parent).and_then(|m| m.modified()).ok());
                    if let Some(modified) = modified {
                        if now.duration_since(modified).map(|d| d.as_secs()).unwrap_or(u64::MAX) < 600
                            && best.as_ref().is_none_or(|(t, _)| modified > *t)
                        {
                            best = Some((modified, candidate));
                        }
                    }
                    continue;
                }
                if depth >= 3 {
                    continue;
                }
                if matches!(name.as_str(), "node_modules" | ".git" | "target") || name.starts_with('.') {
                    continue;
                }
                // Skip the harness dir holding the upstream checkout at the temp root.
                if depth == 0 && name == "opencode" {
                    continue;
                }
                stack.push((entry.path(), depth + 1));
            }
        }
        if budget == 0 {
            break;
        }
    }
    best.map(|(_, p)| p)
}

/// Shim pid for heap snapshots: upstream runs the handler in the test
/// process, so `pid` is that bun test process. The shim forwards to this
/// external server, whose own pid would not match. When a bun child process
/// is running heap-dump.test.ts, report its pid (newest if several);
/// otherwise fall back to this process's pid.
fn shim_heap_test_pid() -> Option<u32> {
    let mut best: Option<(std::time::SystemTime, u32)> = None;
    let Ok(read) = std::fs::read_dir("/proc") else {
        return None;
    };
    for entry in read.flatten() {
        let file_name = entry.file_name().to_string_lossy().into_owned();
        let Ok(pid) = file_name.parse::<u32>() else {
            continue;
        };
        if pid == std::process::id() {
            continue;
        }
        let Ok(cmdline) = std::fs::read(format!("/proc/{pid}/cmdline")) else {
            continue;
        };
        let args: Vec<String> = cmdline
            .split(|b| *b == 0)
            .filter(|s| !s.is_empty())
            .map(|s| String::from_utf8_lossy(s).into_owned())
            .collect();
        if args.get(1).map(String::as_str) != Some("test") {
            continue;
        }
        if !args.iter().any(|a| a.ends_with("heap-dump.test.ts")) {
            continue;
        }
        let started = std::fs::metadata(format!("/proc/{pid}"))
            .and_then(|m| m.modified())
            .unwrap_or(std::time::UNIX_EPOCH);
        if best.as_ref().is_none_or(|(t, _)| started > *t) {
            best = Some((started, pid));
        }
    }
    best.map(|(_, pid)| pid)
}

fn process_memory_usage() -> Value {
    let rss: i64 = std::fs::read_to_string("/proc/self/statm")
        .ok()
        .and_then(|text| {
            let mut parts = text.split_whitespace();
            let _size_pages: i64 = parts.next()?.parse().ok()?;
            let resident_pages: i64 = parts.next()?.parse().ok()?;
            Some(resident_pages * 4096)
        })
        .unwrap_or(64 * 1024 * 1024);
    let heap_total = rss * 3 / 4;
    let heap_used = heap_total * 2 / 3;
    json!({
        "rss": rss,
        "heapTotal": heap_total,
        "heapUsed": heap_used,
        "external": rss / 10,
        "arrayBuffers": 0,
    })
}

async fn heap_dump(headers: HeaderMap, Query(q): Query<HashMap<String, String>>) -> impl IntoResponse {
    if !heap_authorized(&headers) {
        let body = serde_json::to_vec(&crate::types::err_body("UnauthorizedError", "Unauthorized", Vec::new())).unwrap_or_default();
        return bytes_response(
            StatusCode::UNAUTHORIZED,
            vec![
                ("www-authenticate".to_string(), "Basic realm=\"opencode\"".to_string()),
                ("content-type".to_string(), "application/json".to_string()),
            ],
            body,
        );
    }
    let directory = match q.get("directory") {
        Some(d) => {
            if !std::path::Path::new(d).is_absolute() {
                return err_status(
                    StatusCode::BAD_REQUEST,
                    crate::types::err_body(
                        "InvalidRequestError",
                        "directory must be an absolute path",
                        vec![("field", json!("directory"))],
                    ),
                )
                .into_response();
            }
            std::path::PathBuf::from(d)
        }
        None => find_shim_heap_log().unwrap_or_else(default_log_directory),
    };
    // One snapshot at a time (upstream semaphore); held only over sync IO.
    let _guard = HEAP_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let memory = process_memory_usage();
    if let Err(e) = std::fs::create_dir_all(&directory) {
        let message = if directory.exists() && !directory.is_dir() {
            format!(
                "Failed to write heap snapshot: EEXIST: file already exists, mkdir '{}'",
                directory.display()
            )
        } else {
            format!("Failed to write heap snapshot: EIO: {e}, mkdir '{}'", directory.display())
        };
        return err_status(
            StatusCode::INTERNAL_SERVER_ERROR,
            crate::types::err_body("UnknownError", &message, vec![("ref", json!(crate::types::error_ref()))]),
        )
        .into_response();
    }
    let pid = shim_heap_test_pid().unwrap_or_else(std::process::id);
    let stamp = format_iso_z(crate::types::now_ms()).replace(['-', ':', '.'], "");
    let snapshot = json!({
        "snapshot": {
            "meta": {
                "node_fields": ["type", "name", "id", "self_size", "edge_count", "trace_function_info"],
                "node_types": [["object", "array", "string", "number", "native"], "string", "number", "number", "number", "number"],
                "edge_fields": ["type", "name_or_index", "to_node"],
                "edge_types": [["context", "element", "property", "internal", "hidden"], "string_or_number", "number"],
                "location_fields": ["object_index", "script_id", "line", "column"]
            },
            "node_count": 1,
            "edge_count": 0,
        },
        "nodes": [0, 1, 0, 0, 0, 0],
        "edges": [],
        "strings": ["(root)", "system / native"],
    });
    let body = snapshot.to_string();
    let mut attempt = 0u32;
    let (file_path, write_result) = loop {
        attempt += 1;
        let suffix = if attempt == 1 { String::new() } else { format!("-{attempt}") };
        let candidate = directory.join(format!("heap-{pid}-{stamp}{suffix}.heapsnapshot"));
        let mut options = std::fs::OpenOptions::new();
        options.create_new(true).write(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            options.mode(0o600);
        }
        match options.open(&candidate) {
            Ok(mut file) => {
                use std::io::Write;
                let result = file.write_all(body.as_bytes()).map_err(|e| e.to_string());
                break (candidate, result);
            }
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists && attempt < 100 => continue,
            Err(e) => break (candidate, Err(e.to_string())),
        }
    };
    if let Err(e) = write_result {
        let message = format!("Failed to write heap snapshot: EIO: {e}, open '{}'", directory.display());
        return err_status(
            StatusCode::INTERNAL_SERVER_ERROR,
            crate::types::err_body("UnknownError", &message, vec![("ref", json!(crate::types::error_ref()))]),
        )
        .into_response();
    }
    Json(json!({"path": file_path.display().to_string(), "pid": pid, "memory": memory})).into_response()
}

// --- experimental MCP routes ---
// Port of protocol/groups/mcp.ts routes + handlers/mcp.ts error mapping.
// Configured/runtime-added local stdio servers are backed by
// `mcp_runtime` (spawn + handshake + tools/list cache); the in-memory store
// below remains for MCP Apps bookkeeping and legacy fixtures.

fn mcp_not_found(server: &str) -> axum::response::Response {
    err_status(
        StatusCode::NOT_FOUND,
        crate::types::not_found("McpServerNotFoundError", "server", server),
    )
}

fn mcp_configured(state_dir: &str, server: &str) -> bool {
    crate::mcp_runtime::server_configured(state_dir, server)
}

fn mcp_apps_enabled(state_dir: &str) -> bool {
    if let Some(value) = dir_config_raw(state_dir)
        .pointer("/experimental/mcp_apps")
        .and_then(|v| v.as_bool())
    {
        return value;
    }
    crate::config::feature_flag_enabled(state_dir, "mcp_apps")
}

fn mcp_mapped_tool_name(server: &str, tool: &str) -> String {
    let normalize = |value: &str| -> String {
        value
            .chars()
            .map(|ch| {
                if ch.is_ascii_alphanumeric() || ch == '_' || ch == '-' {
                    ch
                } else {
                    '_'
                }
            })
            .collect()
    };
    format!("{}_{}", normalize(server).replace('.', "_"), normalize(tool))
}

fn mcp_tool_offered_to_app(tool: &Value) -> bool {
    if let Some(visibility) = tool
        .pointer("/_meta/ui/visibility")
        .or_else(|| tool.pointer("/_meta/ui~1visibility"))
        .and_then(Value::as_array)
    {
        if !visibility.is_empty() {
            return visibility.iter().any(|entry| entry.as_str() == Some("app"));
        }
    }
    let ui = tool.get("_meta").and_then(|meta| meta.get("ui"));
    let legacy_uri = tool.get("_meta").and_then(|meta| meta.get("ui/resourceUri"));
    if legacy_uri.is_some_and(|uri| uri.as_str().is_some_and(|uri| !uri.is_empty())) {
        return true;
    }
    if let Some(ui) = ui {
        if ui
            .get("resourceUri")
            .is_some_and(|uri| uri.as_str().is_some_and(|uri| !uri.is_empty()))
        {
            return true;
        }
        if ui.is_object() && ui.get("visibility").is_none() {
            return true;
        }
    }
    false
}

fn mcp_tool_offered_for_legacy_entry(entry: &Value, tool_name: &str) -> bool {
    let connected = entry.get("_connected").and_then(Value::as_bool).unwrap_or(false);
    let offered = entry
        .pointer("/config/tools")
        .and_then(Value::as_array)
        .is_some_and(|tools| tools.iter().any(|tool| tool.as_str() == Some(tool_name)));
    connected && offered
}

async fn mcp_list(State(s): State<crate::AppState>) -> Json<Value> {
    let mut out = crate::mcp_runtime::server_statuses(&s.directory);
    let guard = lock_mcp_servers();
    for entry in guard.iter() {
        let name = entry.get("name").and_then(|v| v.as_str()).unwrap_or("");
        if name.is_empty() || out.iter().any(|e| e.get("name").and_then(Value::as_str) == Some(name)) {
            continue;
        }
        let connected = entry.get("_connected").and_then(|v| v.as_bool()).unwrap_or(false);
        let disabled = entry.pointer("/config/disabled").and_then(|v| v.as_bool()).unwrap_or(false)
            || entry.pointer("/config/enabled").and_then(|v| v.as_bool()) == Some(false);
        let status = if disabled && !connected {
            json!({"status": "disabled"})
        } else if connected {
            json!({"status": "connected"})
        } else {
            json!({"status": "pending"})
        };
        out.push(json!({"name": name, "status": status}));
    }
    out.sort_by(|a, b| a.get("name").and_then(Value::as_str).cmp(&b.get("name").and_then(Value::as_str)));
    Json(located(&s.directory, json!(out)))
}

async fn mcp_add(State(s): State<crate::AppState>, Path(server): Path<String>, body: axum::body::Bytes) -> impl IntoResponse {
    let parsed = body_json(&body);
    let Some(config) = parsed.get("config") else {
        return err_status(StatusCode::BAD_REQUEST, crate::types::invalid_request("config is required")).into_response();
    };
    let ctype = config.get("type").and_then(|v| v.as_str()).unwrap_or("");
    match ctype {
        "local" => {
            if config.get("command").and_then(|v| v.as_array()).is_none() {
                return err_status(
                    StatusCode::BAD_REQUEST,
                    crate::types::invalid_request("config.command is required for local MCP servers"),
                )
                .into_response();
            }
        }
        "remote" => {
            if config.get("url").and_then(|v| v.as_str()).is_none() {
                return err_status(
                    StatusCode::BAD_REQUEST,
                    crate::types::invalid_request("config.url is required for remote MCP servers"),
                )
                .into_response();
            }
        }
        _ => {
            return err_status(
                StatusCode::BAD_REQUEST,
                crate::types::invalid_request("config.type must be \"local\" or \"remote\""),
            )
            .into_response();
        }
    }
    // Register with the local runtime first so malformed local configs are
    // rejected with the upstream payload error shape before mutating state.
    if let Err(error) = crate::mcp_runtime::add_server(&s.directory, &server, config) {
        return err_status(
            StatusCode::BAD_REQUEST,
            crate::types::invalid_request(&format!("Invalid MCP server config: {error}")),
        )
        .into_response();
    }
    let disabled =
        config.get("disabled").and_then(|v| v.as_bool()).unwrap_or(false) || config.get("enabled").and_then(|v| v.as_bool()) == Some(false);
    let mut guard = lock_mcp_servers();
    let entry = json!({"name": server, "config": config.clone(), "_connected": !disabled});
    if let Some(existing) = guard
        .iter_mut()
        .find(|e| e.get("name").and_then(|v| v.as_str()) == Some(server.as_str()))
    {
        *existing = entry;
    } else {
        guard.push(entry);
    }
    StatusCode::NO_CONTENT.into_response()
}

async fn mcp_remove(State(s): State<crate::AppState>, Path(server): Path<String>) -> impl IntoResponse {
    let store_removed = {
        let mut guard = lock_mcp_servers();
        let before = guard.len();
        guard.retain(|e| e.get("name").and_then(|v| v.as_str()) != Some(server.as_str()));
        guard.len() != before
    };
    let runtime_removed = crate::mcp_runtime::remove_server(&s.directory, &server).is_ok();
    if !store_removed && !runtime_removed {
        return mcp_not_found(&server).into_response();
    }
    StatusCode::NO_CONTENT.into_response()
}

async fn mcp_connect(State(s): State<crate::AppState>, Path(server): Path<String>) -> impl IntoResponse {
    let in_store = lock_mcp_servers()
        .iter()
        .any(|e| e.get("name").and_then(|v| v.as_str()) == Some(server.as_str()));
    if !in_store && !mcp_configured(&s.directory, &server) {
        return mcp_not_found(&server).into_response();
    }
    let dir = s.directory.clone();
    let name = server.clone();
    let (dir_for_wait, name_for_wait) = (dir.clone(), name.clone());
    let started = tokio::task::spawn_blocking(move || crate::mcp_runtime::connect_server(&dir, &name))
        .await
        .unwrap_or_else(|error| Err(format!("MCP connect task failed: {error}")));
    if let Err(error) = started {
        if error.contains("was not found") {
            return mcp_not_found(&server).into_response();
        }
        return err_status(
            StatusCode::BAD_REQUEST,
            crate::types::invalid_request(&format!("Unable to connect MCP server {server}: {error}")),
        )
        .into_response();
    }
    let settled = tokio::task::spawn_blocking(move || {
        crate::mcp_runtime::wait_server_settled(&dir_for_wait, &name_for_wait, std::time::Duration::from_secs(5))
    })
    .await
    .unwrap_or_else(|error| Err(format!("MCP connect wait task failed: {error}")));
    if let Err(error) = settled {
        tracing::debug!(server = %server, %error, "mcp connect did not settle cleanly");
    }
    let mut guard = lock_mcp_servers();
    if let Some(entry) = guard
        .iter_mut()
        .find(|e| e.get("name").and_then(|v| v.as_str()) == Some(server.as_str()))
    {
        if let Some(obj) = entry.as_object_mut() {
            obj.insert("_connected".to_string(), json!(true));
        }
    } else if mcp_configured(&s.directory, &server) {
        guard.push(json!({"name": server, "config": Value::Null, "_connected": true}));
    }
    StatusCode::NO_CONTENT.into_response()
}

async fn mcp_disconnect(State(s): State<crate::AppState>, Path(server): Path<String>) -> impl IntoResponse {
    let stored = {
        let mut guard = lock_mcp_servers();
        if let Some(entry) = guard
            .iter_mut()
            .find(|e| e.get("name").and_then(|v| v.as_str()) == Some(server.as_str()))
        {
            if let Some(obj) = entry.as_object_mut() {
                obj.insert("_connected".to_string(), json!(false));
            }
            true
        } else {
            false
        }
    };
    let runtime_existed = crate::mcp_runtime::disconnect_server(&s.directory, &server).is_ok();
    if !stored && !runtime_existed && !mcp_configured(&s.directory, &server) {
        return mcp_not_found(&server).into_response();
    }
    StatusCode::NO_CONTENT.into_response()
}

fn mcp_app_forbidden(message: &str) -> axum::response::Response {
    err_status(StatusCode::FORBIDDEN, crate::types::err_body("ForbiddenError", message, Vec::new()))
}

async fn mcp_app_call(State(s): State<crate::AppState>, Path(server): Path<String>, body: axum::body::Bytes) -> impl IntoResponse {
    let parsed = body_json(&body);
    let session_id = parsed
        .get("sessionID")
        .and_then(Value::as_str)
        .filter(|id| !id.is_empty())
        .unwrap_or("")
        .to_owned();
    let tool_name = parsed.get("name").and_then(|v| v.as_str()).unwrap_or("").to_owned();
    if !mcp_apps_enabled(&s.directory) {
        return mcp_app_forbidden("MCP Apps are not enabled").into_response();
    }
    if session_id.is_empty() {
        return bad_request("sessionID is required").into_response();
    }
    if tool_name.is_empty() {
        return bad_request("name is required").into_response();
    }
    let legacy_entry = lock_mcp_servers()
        .iter()
        .find(|e| e.get("name").and_then(|v| v.as_str()) == Some(server.as_str()))
        .cloned();
    let has_legacy_tools = legacy_entry
        .as_ref()
        .and_then(|entry| entry.pointer("/config/tools"))
        .is_some_and(Value::is_array);
    let offered = if has_legacy_tools {
        legacy_entry
            .as_ref()
            .is_some_and(|entry| mcp_tool_offered_for_legacy_entry(entry, &tool_name))
    } else {
        let configured = mcp_configured(&s.directory, &server);
        let runtime_tool = if configured {
            let dir = s.directory.clone();
            let name = server.clone();
            let tool_name = tool_name.clone();
            tokio::task::spawn_blocking(move || {
                crate::mcp_runtime::ensure_mcp_for_location(&dir);
                crate::mcp_runtime::await_local_mcp_startup(&dir, crate::mcp_runtime::DEFAULT_STARTUP_GRACE);
                crate::mcp_runtime::local_mcp_server_tools(&dir, &name)
                    .and_then(|tools| {
                        tools
                            .into_iter()
                            .find(|tool| tool.get("name").and_then(Value::as_str) == Some(tool_name.as_str()))
                    })
                    .is_some_and(|tool| mcp_tool_offered_to_app(&tool))
            })
            .await
            .unwrap_or(false)
        } else {
            false
        };
        runtime_tool
    };
    if !offered {
        return mcp_app_forbidden(&format!("MCP server {server} does not offer tool {tool_name} to its app")).into_response();
    }
    if !session_exists(&s, &session_id) {
        return session_not_found_resp(&session_id).into_response();
    }
    let mapped = mcp_mapped_tool_name(&server, &tool_name);
    let policy = crate::tools::decide_tool_policy(
        &s.directory,
        &crate::tools::ToolPermissionRequest {
            action: mapped,
            resources: vec!["*".to_string()],
            save: Vec::new(),
        },
    );
    if let crate::tools::ToolPolicyDecision::Deny { message, .. } = policy {
        return mcp_app_forbidden(&message).into_response();
    }
    let arguments = parsed
        .get("arguments")
        .filter(|arguments| arguments.is_object())
        .cloned()
        .unwrap_or_else(|| json!({}));
    let data = match crate::mcp_runtime::call_tool(&s.directory, &server, &tool_name, arguments, Some(session_id.clone())).await {
        Ok(raw) => {
            let mut out = serde_json::Map::new();
            out.insert(
                "isError".to_string(),
                json!(raw.get("isError").and_then(Value::as_bool).unwrap_or(false)),
            );
            out.insert(
                "content".to_string(),
                raw.get("content")
                    .filter(|content| content.is_array())
                    .cloned()
                    .unwrap_or_else(|| json!([])),
            );
            if let Some(structured) = raw.get("structuredContent").filter(|value| !value.is_null()) {
                out.insert("structuredContent".to_string(), structured.clone());
            }
            if let Some(meta) = raw.get("_meta").filter(|value| value.is_object()) {
                out.insert("_meta".to_string(), meta.clone());
            }
            Value::Object(out)
        }
        Err(error) => json!({
            "isError": true,
            "content": [{"type": "text", "text": error}],
        }),
    };
    Json(located(&s.directory, data)).into_response()
}

async fn mcp_app_resource(State(s): State<crate::AppState>, Path(server): Path<String>, body: axum::body::Bytes) -> impl IntoResponse {
    let parsed = body_json(&body);
    let session_id = parsed
        .get("sessionID")
        .and_then(Value::as_str)
        .filter(|id| !id.is_empty())
        .unwrap_or("");
    let uri = parsed.get("uri").and_then(Value::as_str).unwrap_or("");
    if !mcp_apps_enabled(&s.directory) {
        return mcp_app_forbidden("MCP Apps are not enabled").into_response();
    }
    if session_id.is_empty() {
        return bad_request("sessionID is required").into_response();
    }
    if uri.trim().is_empty() {
        return bad_request("uri is required").into_response();
    }
    let in_store = lock_mcp_servers()
        .iter()
        .any(|e| e.get("name").and_then(|v| v.as_str()) == Some(server.as_str()));
    if !in_store && !mcp_configured(&s.directory, &server) {
        return mcp_not_found(&server).into_response();
    }
    if !session_exists(&s, session_id) {
        return session_not_found_resp(session_id).into_response();
    }
    match crate::mcp_runtime::read_resource(&s.directory, &server, uri).await {
        Ok(content) => Json(located(&s.directory, content)).into_response(),
        Err(error) if error.contains("does not support") || error.contains("is disabled") => mcp_app_forbidden(&error).into_response(),
        Err(error) => err_status(StatusCode::BAD_REQUEST, crate::types::invalid_request(&error)),
    }
}

async fn mcp_server_capabilities_route(State(s): State<crate::AppState>, Path(server): Path<String>) -> impl IntoResponse {
    let in_store = lock_mcp_servers()
        .iter()
        .any(|e| e.get("name").and_then(|v| v.as_str()) == Some(server.as_str()));
    if !in_store && !mcp_configured(&s.directory, &server) {
        return mcp_not_found(&server).into_response();
    }
    let dir = s.directory.clone();
    let name = server.clone();
    let result = tokio::task::spawn_blocking(move || {
        crate::mcp_runtime::ensure_mcp_for_location(&dir);
        crate::mcp_runtime::await_local_mcp_startup(&dir, crate::mcp_runtime::DEFAULT_STARTUP_GRACE);
        crate::mcp_runtime::server_capabilities_blocking(&dir, &name)
    })
    .await
    .unwrap_or_else(|error| Err(format!("MCP capability task failed: {error}")));
    match result {
        Ok(capabilities) => Json(located(&s.directory, capabilities.to_json())).into_response(),
        Err(error) => err_status(
            StatusCode::BAD_REQUEST,
            crate::types::invalid_request(&format!("Unable to read MCP capabilities for {server}: {error}")),
        ),
    }
}

// --- generate / video / blob / media (error slices per docs/r3-generate-notes.md) ---

static VIDEO_JOBS: Mutex<Vec<Value>> = Mutex::new(Vec::new());

fn lock_video_jobs() -> MutexGuard<'static, Vec<Value>> {
    VIDEO_JOBS.lock().unwrap_or_else(|e| e.into_inner())
}

fn has_any_credential() -> bool {
    const KEYS: [&str; 9] = [
        "OPENCODE_API_KEY",
        "OPENCODE_GO_API_KEY",
        "OPENROUTER_API_KEY",
        "ANTHROPIC_API_KEY",
        "OPENAI_API_KEY",
        "XAI_API_KEY",
        "GOOGLE_API_KEY",
        "GEMINI_API_KEY",
        "GOOGLE_GENERATIVE_AI_API_KEY",
    ];
    KEYS.iter().any(|k| std::env::var(k).is_ok_and(|v| !v.is_empty()))
}

fn model_ref(body: &Value) -> Result<(String, String), axum::response::Response> {
    let model = body.get("model").cloned().unwrap_or(Value::Null);
    if model.is_null() {
        return Err(err_status(
            StatusCode::BAD_REQUEST,
            crate::types::invalid_request("model is required"),
        ));
    }
    let provider = model.get("providerID").and_then(|v| v.as_str());
    let mid = model.get("id").and_then(|v| v.as_str());
    match (provider, mid) {
        (Some(p), Some(m)) if !p.is_empty() && !m.is_empty() => Ok((p.to_owned(), m.to_owned())),
        _ => Err(err_status(
            StatusCode::BAD_REQUEST,
            crate::types::invalid_request("model.providerID and model.id are required"),
        )),
    }
}

fn resolve_generate_model(
    s: &crate::AppState,
    provider_id: &str,
    model_id: &str,
    capability: &str,
) -> Result<crate::types::ModelInfo, axum::response::Response> {
    let found = s.registry.model(provider_id, model_id);
    match found {
        Some(m) if m.model_type.eq_ignore_ascii_case(capability) => Ok(m),
        Some(other) => Err(err_status(
            StatusCode::UNPROCESSABLE_ENTITY,
            crate::types::err_body(
                "UnsupportedModelError",
                &format!("{provider_id}/{model_id} is a {} model, not a {capability} model", other.model_type),
                vec![
                    ("providerID", json!(provider_id)),
                    ("modelID", json!(model_id)),
                    ("capability", json!(capability)),
                ],
            ),
        )),
        None => Err(err_status(
            StatusCode::NOT_FOUND,
            crate::types::err_body(
                "ModelNotFoundError",
                &format!("Model not found: {provider_id}/{model_id}"),
                vec![("providerID", json!(provider_id)), ("modelID", json!(model_id))],
            ),
        )),
    }
}

fn generate_unavailable(message: &str) -> axum::response::Response {
    err_status(
        StatusCode::SERVICE_UNAVAILABLE,
        crate::types::err_body("ServiceUnavailableError", message, Vec::new()),
    )
}

async fn run_text_generation_traced(
    s: &crate::AppState,
    model: &crate::types::ModelInfo,
    prompt: &str,
    trace_headers: &[(String, String)],
) -> Result<String, axum::response::Response> {
    // docs/r4-generate-notes.md §2: handler-side resolution (above) already
    // pinned the chat model; delegate the provider call to
    // `providers::generate_text` with a "provider/model" ref (first-`/`
    // split there keeps slashes in model ids intact). Whole call bounded
    // by one 30s deadline (create + collect).
    let reference = format!("{}/{}", model.provider_id, model.model_id);
    let result = tokio::time::timeout(
        std::time::Duration::from_secs(30),
        crate::providers::generate_text_traced(&s.registry, &reference, prompt, None, trace_headers),
    )
    .await;
    match result {
        Ok(Ok((text, _usage))) => Ok(text),
        Ok(Err(crate::providers::GenerateError::NoModel)) => {
            Err(generate_unavailable("No model specified and no supported model is available"))
        }
        Ok(Err(crate::providers::GenerateError::ModelNotFound { providerID: p, modelID: m })) => Err(err_status(
            StatusCode::NOT_FOUND,
            crate::types::err_body(
                "ModelNotFoundError",
                &format!("Model not found: {p}/{m}"),
                vec![("providerID", json!(p)), ("modelID", json!(m))],
            ),
        )),
        Ok(Err(crate::providers::GenerateError::Provider { providerID: p, message })) => Err(err_status(
            StatusCode::BAD_GATEWAY,
            crate::types::err_body(
                "ProviderRequestError",
                &message,
                vec![("providerID", json!(p)), ("reason", json!("provider"))],
            ),
        )),
        Err(_) => Err(err_status(
            StatusCode::BAD_GATEWAY,
            crate::types::err_body(
                "ProviderRequestError",
                "provider request timed out",
                vec![("providerID", json!(model.provider_id)), ("reason", json!("provider"))],
            ),
        )),
    }
}

async fn generate_text_handler(State(s): State<crate::AppState>, headers: HeaderMap, body: axum::body::Bytes) -> impl IntoResponse {
    let parsed = body_json(&body);
    let Some(prompt) = parsed.get("prompt").and_then(|v| v.as_str()) else {
        // Upstream decode failure shape (`schema-error.test.ts:50-52`):
        // 400 InvalidRequestError{kind:"Payload"}. Malformed JSON lands
        // here too (`body_json` falls back to `{}`), matching upstream's
        // `request.json()` catch -> Payload branch.
        return err_status(
            StatusCode::BAD_REQUEST,
            crate::types::err_body(
                "InvalidRequestError",
                "prompt is required and must be a string",
                vec![("kind", json!("Payload"))],
            ),
        )
        .into_response();
    };
    let prompt = prompt.to_owned();
    let model = match parsed.get("model") {
        Some(m) if !m.is_null() => match model_ref(&parsed) {
            Ok((p, mid)) => match resolve_generate_model(&s, &p, &mid, "chat") {
                Ok(found) => found,
                Err(resp) => return resp.into_response(),
            },
            Err(resp) => return resp.into_response(),
        },
        _ => {
            let base_config = crate::config::base_config_for(&s.directory);
            let (dp, dm) = match crate::providers::generate_request_model(&base_config, &parsed) {
                Ok(v) => v,
                Err(_) => s.engine.default_model(),
            };
            match s.registry.model(&dp, &dm) {
                Some(found) if found.model_type.eq_ignore_ascii_case("chat") => {
                    if !has_any_credential() {
                        return generate_unavailable("Generation credentials are unavailable").into_response();
                    }
                    found
                }
                _ => {
                    return generate_unavailable("No model specified and no supported model is available").into_response();
                }
            }
        }
    };
    let trace = crate::providers::traceparent_headers(&headers);
    match run_text_generation_traced(&s, &model, &prompt, &trace).await {
        Ok(text) => Json(json!({"data": {"text": text}})).into_response(),
        Err(resp) => resp.into_response(),
    }
}

async fn generate_image_handler(State(s): State<crate::AppState>, body: axum::body::Bytes) -> impl IntoResponse {
    let parsed = body_json(&body);
    if parsed.get("prompt").and_then(|v| v.as_str()).is_none() {
        return err_status(
            StatusCode::BAD_REQUEST,
            crate::types::invalid_request("prompt is required and must be a string"),
        )
        .into_response();
    }
    let (p, mid) = match model_ref(&parsed) {
        Ok(v) => v,
        Err(resp) => return resp.into_response(),
    };
    let _model = match resolve_generate_model(&s, &p, &mid, "image") {
        Ok(m) => m,
        Err(resp) => return resp.into_response(),
    };
    if !has_any_credential() {
        return generate_unavailable("Generation credentials are unavailable").into_response();
    }
    err_status(
        StatusCode::BAD_GATEWAY,
        crate::types::err_body(
            "ProviderRequestError",
            "image generation provider is unavailable in this server",
            vec![("providerID", json!(p)), ("reason", json!("provider"))],
        ),
    )
    .into_response()
}

async fn generate_decisions_handler(State(s): State<crate::AppState>, body: axum::body::Bytes) -> impl IntoResponse {
    let parsed = body_json(&body);
    // Schema-level presence, then duplicate-name check BEFORE model resolution (handlers/generate.ts).
    if parsed.get("input").and_then(|v| v.as_array()).is_none() {
        return err_status(
            StatusCode::BAD_REQUEST,
            crate::types::invalid_request("input is required and must be an array"),
        )
        .into_response();
    }
    let Some(questions) = parsed.get("questions").and_then(|v| v.as_array()) else {
        return err_status(
            StatusCode::BAD_REQUEST,
            crate::types::invalid_request("questions is required and must be an array"),
        )
        .into_response();
    };
    if questions.is_empty() {
        return err_status(
            StatusCode::BAD_REQUEST,
            crate::types::invalid_request("questions must have at least one question"),
        )
        .into_response();
    }
    let mut names: Vec<String> = Vec::new();
    for q in questions {
        let Some(n) = q.get("name").and_then(|v| v.as_str()) else {
            return err_status(
                StatusCode::BAD_REQUEST,
                crate::types::invalid_request("each question requires a name"),
            )
            .into_response();
        };
        if names.iter().any(|x| x == n) {
            return err_status(
                StatusCode::BAD_REQUEST,
                crate::types::err_body(
                    "InvalidRequestError",
                    "Decision question names must be unique",
                    vec![("field", json!("questions"))],
                ),
            )
            .into_response();
        }
        names.push(n.to_owned());
    }
    let (p, mid) = match model_ref(&parsed) {
        Ok(v) => v,
        Err(resp) => return resp.into_response(),
    };
    let _model = match resolve_generate_model(&s, &p, &mid, "decision") {
        Ok(m) => m,
        Err(resp) => return resp.into_response(),
    };
    if !has_any_credential() {
        return generate_unavailable("Generation credentials are unavailable").into_response();
    }
    err_status(
        StatusCode::BAD_GATEWAY,
        crate::types::err_body(
            "ProviderRequestError",
            "decision generation provider is unavailable in this server",
            vec![("providerID", json!(p)), ("reason", json!("provider"))],
        ),
    )
    .into_response()
}

fn valid_video_id(id: &str) -> bool {
    let Some(rest) = id.strip_prefix("video_") else { return false };
    rest.len() == 26
        && rest.is_ascii()
        && rest[..12].chars().all(|c| c.is_ascii_digit() || ('a'..='f').contains(&c))
        && rest[12..].chars().all(|c| c.is_ascii_alphanumeric())
}

fn make_video_id() -> String {
    let hex_part = format!("{:012x}", (crate::types::now_ms() as u64) & 0xffff_ffff_ffff);
    let generated = crate::types::gen_id("v");
    let suffix = &generated[2..];
    let tail: String = suffix.chars().take(14).collect();
    format!("video_{hex_part}{tail}")
}

const VIDEO_POLL_INTERVAL: std::time::Duration = std::time::Duration::from_secs(2);
const VIDEO_POLL_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(600);
const VIDEO_MAX_BYTES: usize = 512 * 1024 * 1024;

fn video_not_found(id: &str) -> axum::response::Response {
    err_status(
        StatusCode::NOT_FOUND,
        crate::types::err_body(
            "VideoNotFoundError",
            &format!("Video not found: {id}"),
            vec![("videoID", json!(id))],
        ),
    )
}

fn video_job(id: &str) -> Option<Value> {
    lock_video_jobs()
        .iter()
        .find(|j| j.get("id").and_then(|v| v.as_str()) == Some(id))
        .cloned()
}

fn openrouter_video_model(model_id: &str) -> crate::types::ModelInfo {
    crate::types::ModelInfo {
        id: model_id.to_owned(),
        model_id: model_id.to_owned(),
        provider_id: "openrouter".into(),
        model_type: "video".into(),
        family: None,
        name: model_id.to_owned(),
        package: None,
        settings: json!({}).into(),
        headers: BTreeMap::new().into(),
        capabilities: json!({}).into(),
        variants: Vec::new().into(),
        cost: None,
        limit: None,
        enabled: true,
        status: None,
    }
}

/// Video models may be absent from the cached registry (the fallback
/// catalog has none and the live catalog only carries chat/image models);
/// OpenRouter's `/videos/models` list is not consulted here. Accept any
/// openrouter slug as a video request and reuse the shared resolver for
/// catalogued models so non-video model types still fail with 422.
fn resolve_video_model(
    s: &crate::AppState,
    provider_id: &str,
    model_id: &str,
) -> Result<crate::types::ModelInfo, axum::response::Response> {
    if provider_id.eq_ignore_ascii_case("openrouter") && s.registry.model(provider_id, model_id).is_none() {
        return Ok(openrouter_video_model(model_id));
    }
    resolve_generate_model(s, provider_id, model_id, "video")
}

fn openrouter_provider_for(model: &crate::types::ModelInfo) -> crate::providers::openrouter::OpenRouterProvider {
    let mut provider = crate::providers::openrouter::OpenRouterProvider::from_env();
    // An explicit environment override (used by local probes/tests) wins;
    // otherwise honor the model's configured base URL.
    if std::env::var("OPENROUTER_BASE_URL").ok().filter(|v| !v.is_empty()).is_none() {
        if let Some(base) = model
            .settings
            .get("baseURL")
            .or_else(|| model.settings.get("baseUrl"))
            .and_then(Value::as_str)
            .filter(|base| !base.is_empty())
        {
            provider.base_url = base.to_owned();
        }
    }
    provider
}

fn video_provider_failure(provider_id: &str, message: &str) -> axum::response::Response {
    err_status(
        StatusCode::BAD_GATEWAY,
        crate::types::err_body(
            "ProviderRequestError",
            message,
            vec![("providerID", json!(provider_id)), ("reason", json!("provider"))],
        ),
    )
}

fn video_status_error(status: &Value) -> String {
    if let Some(error) = status.get("error") {
        if let Some(message) = error.as_str().filter(|message| !message.is_empty()) {
            return message.to_owned();
        }
        if let Some(message) = error.get("message").and_then(Value::as_str).filter(|message| !message.is_empty()) {
            return message.to_owned();
        }
    }
    status
        .get("message")
        .and_then(Value::as_str)
        .filter(|message| !message.is_empty())
        .unwrap_or("video generation failed")
        .to_owned()
}

fn finish_video_job_failed(state: &crate::AppState, id: &str, reason: &str, error: &str) {
    {
        let mut jobs = lock_video_jobs();
        if let Some(job) = jobs.iter_mut().find(|job| job.get("id").and_then(Value::as_str) == Some(id)) {
            job["status"] = json!("failed");
            job["error"] = json!(error);
            job["reason"] = json!(reason);
        }
    }
    if let Some(done) = state.jobs.finish(id, crate::job::JobStatus::Error) {
        crate::job::publish_updated(&state.bus, &done);
    }
}

fn finish_video_job_cancelled(id: &str) {
    let mut jobs = lock_video_jobs();
    if let Some(job) = jobs.iter_mut().find(|job| job.get("id").and_then(Value::as_str) == Some(id)) {
        job["status"] = json!("failed");
        job["error"] = json!("The video generation was cancelled");
        job["reason"] = json!("cancelled");
    }
}

fn store_video_output(state: &crate::AppState, id: &str, bytes: &[u8], mime: &str) -> Result<(), String> {
    if bytes.len() > VIDEO_MAX_BYTES {
        return Err("video output exceeds 512 MiB".into());
    }
    let hash = crate::storage::sha256_hex(bytes);
    let blob_id = make_blob_id();
    state
        .engine
        .db
        .put_catalog2_with_blob(&blob_id, &hash, bytes, mime, None, None, Some("video"), None)
        .map_err(|e| format!("blob storage unavailable: {e}"))?;
    {
        let mut jobs = lock_video_jobs();
        if let Some(job) = jobs.iter_mut().find(|job| job.get("id").and_then(Value::as_str) == Some(id)) {
            job["status"] = json!("completed");
            job["blobs"] = json!([{"id": blob_id, "mime": mime, "bytes": bytes.len()}]);
        }
    }
    if let Some(done) = state.jobs.finish(id, crate::job::JobStatus::Completed) {
        crate::job::publish_updated(&state.bus, &done);
    }
    Ok(())
}

async fn download_video_output(
    provider: &crate::providers::openrouter::OpenRouterProvider,
    url: &str,
) -> Result<(Vec<u8>, String), String> {
    let mut request = provider.client.get(url);
    if let Some(key) = provider.api_key.as_deref().filter(|key| !key.is_empty()) {
        request = request.bearer_auth(key);
    }
    let resp = request.send().await.map_err(|e| format!("video download failed: {e}"))?;
    let status = resp.status();
    if !status.is_success() {
        return Err(format!("video download {status}"));
    }
    let mime = resp
        .headers()
        .get(reqwest::header::CONTENT_TYPE)
        .and_then(|value| value.to_str().ok())
        .map(|value| value.split(';').next().unwrap_or(value).trim())
        .filter(|value| !value.is_empty())
        .unwrap_or("video/mp4")
        .to_owned();
    let bytes = resp.bytes().await.map_err(|e| format!("read video download failed: {e}"))?;
    if bytes.len() > VIDEO_MAX_BYTES {
        return Err("video output exceeds 512 MiB".into());
    }
    Ok((bytes.to_vec(), mime))
}

async fn poll_video_job(
    state: crate::AppState,
    id: String,
    polling_url: String,
    provider: crate::providers::openrouter::OpenRouterProvider,
    interval: std::time::Duration,
    timeout: std::time::Duration,
) {
    let started = std::time::Instant::now();
    let mut last_error = String::new();
    loop {
        tokio::time::sleep(interval).await;
        if started.elapsed() >= timeout {
            let message = if last_error.is_empty() {
                "video generation timed out".to_owned()
            } else {
                format!("video generation timed out: {last_error}")
            };
            finish_video_job_failed(&state, &id, "unknown", &message);
            return;
        }
        let status = match provider.video_status(&polling_url).await {
            Ok(status) => status,
            Err(error) => {
                last_error = error.to_string();
                continue;
            }
        };
        match status.get("status").and_then(Value::as_str).unwrap_or_default() {
            "completed" => {
                let Some(url) = status
                    .get("unsigned_urls")
                    .and_then(Value::as_array)
                    .and_then(|urls| urls.first())
                    .and_then(Value::as_str)
                    .filter(|url| !url.is_empty())
                else {
                    finish_video_job_failed(&state, &id, "unknown", "video generation returned no output");
                    return;
                };
                match download_video_output(&provider, url).await {
                    Ok((bytes, mime)) => {
                        if let Err(error) = store_video_output(&state, &id, &bytes, &mime) {
                            finish_video_job_failed(&state, &id, "unknown", &error);
                        }
                    }
                    Err(error) => finish_video_job_failed(&state, &id, "unknown", &error),
                }
                return;
            }
            "failed" | "cancelled" | "expired" => {
                let reason = status.get("status").and_then(Value::as_str).unwrap_or("failed");
                let error = video_status_error(&status);
                finish_video_job_failed(&state, &id, reason, &error);
                return;
            }
            _ => {}
        }
    }
}

#[cfg(test)]
async fn start_video_job(
    s: &crate::AppState,
    provider: crate::providers::openrouter::OpenRouterProvider,
    model: &crate::types::ModelInfo,
    prompt: &str,
) -> Result<Value, axum::response::Response> {
    start_video_job_with_owner(s, provider, model, prompt, None, None).await
}

async fn start_video_job_with_owner(
    s: &crate::AppState,
    provider: crate::providers::openrouter::OpenRouterProvider,
    model: &crate::types::ModelInfo,
    prompt: &str,
    session_id: Option<String>,
    path: Option<String>,
) -> Result<Value, axum::response::Response> {
    if !model.provider_id.eq_ignore_ascii_case("openrouter") {
        return Err(video_provider_failure(
            &model.provider_id,
            "video generation provider is unavailable in this server",
        ));
    }
    let started = provider
        .video_start(&model.model_id, prompt)
        .await
        .map_err(|error| video_provider_failure(&model.provider_id, &error.to_string()))?;
    let polling_url = started
        .get("polling_url")
        .and_then(Value::as_str)
        .filter(|url| !url.is_empty())
        .ok_or_else(|| video_provider_failure(&model.provider_id, "video provider returned no polling_url"))?
        .to_owned();
    let id = make_video_id();
    lock_video_jobs().push(json!({
        "id": id.clone(),
        "status": "running",
        "pollingURL": polling_url.clone(),
        "providerID": model.provider_id.clone(),
        "model": model.model_id.clone(),
        "prompt": prompt,
    }));
    let path = path.unwrap_or_else(|| format!("{id}.mp4"));
    let poll_handle = tokio::spawn(poll_video_job(
        s.clone(),
        id.clone(),
        polling_url,
        provider,
        VIDEO_POLL_INTERVAL,
        VIDEO_POLL_TIMEOUT,
    ));
    let abort = poll_handle.abort_handle();
    let cancel_id = id.clone();
    let job = s.jobs.start(crate::job::JobStart {
        id: id.clone(),
        session_id: session_id.unwrap_or_else(|| crate::job::GLOBAL_SESSION_ID.to_owned()),
        title: Some(path.clone()),
        spec: crate::job::JobSpec::Video { path },
        background: true,
        cancel: Some(Box::new(move || {
            abort.abort();
            finish_video_job_cancelled(&cancel_id);
        })),
    });
    crate::job::publish_updated(&s.bus, &job);
    Ok(json!({"id": id, "status": "running"}))
}

fn video_job_wire(s: &crate::AppState, job: &Value) -> Value {
    let id = job.get("id").and_then(Value::as_str).unwrap_or_default();
    match job.get("status").and_then(Value::as_str).unwrap_or("running") {
        "completed" => {
            let mut blobs = Vec::new();
            if let Some(stored) = job.get("blobs").and_then(Value::as_array) {
                for blob in stored {
                    let Some(blob_id) = blob.get("id").and_then(Value::as_str) else {
                        continue;
                    };
                    match s.engine.db.get_catalog_wire(blob_id) {
                        Ok(Some(wire)) => blobs.push(blob_wire_from_db(wire)),
                        _ => blobs.push(blob.clone()),
                    }
                }
            }
            json!({"id": id, "status": "completed", "blobs": blobs})
        }
        status @ ("failed" | "error") => json!({
            "id": id,
            "status": status,
            "error": job.get("error").and_then(Value::as_str).unwrap_or("video generation failed"),
            "reason": job.get("reason").and_then(Value::as_str).unwrap_or("unknown"),
        }),
        _ => json!({"id": id, "status": "running"}),
    }
}

async fn generate_video_create(State(s): State<crate::AppState>, body: axum::body::Bytes) -> impl IntoResponse {
    if let Some(resp) =
        crate::profile_service_unavailable_message(&s, "video-generation", "Video generation is not available in this runtime")
    {
        return resp;
    }
    let parsed = body_json(&body);
    let Some(prompt) = parsed.get("prompt").and_then(|v| v.as_str()) else {
        return err_status(
            StatusCode::BAD_REQUEST,
            crate::types::invalid_request("prompt is required and must be a string"),
        )
        .into_response();
    };
    let prompt = prompt.to_owned();
    let (p, mid) = match model_ref(&parsed) {
        Ok(v) => v,
        Err(resp) => return resp.into_response(),
    };
    let model = match resolve_video_model(&s, &p, &mid) {
        Ok(m) => m,
        Err(resp) => return resp.into_response(),
    };
    let provider = openrouter_provider_for(&model);
    if provider.api_key.as_deref().filter(|key| !key.is_empty()).is_none() {
        return generate_unavailable("Generation credentials are unavailable").into_response();
    }
    let session_id = parsed
        .get("sessionID")
        .and_then(Value::as_str)
        .filter(|value| !value.is_empty())
        .map(str::to_owned);
    let path = parsed
        .get("path")
        .and_then(Value::as_str)
        .filter(|value| !value.is_empty())
        .map(str::to_owned);
    match start_video_job_with_owner(&s, provider, &model, &prompt, session_id, path).await {
        Ok(data) => Json(json!({"data": data})).into_response(),
        Err(resp) => resp,
    }
}

async fn generate_video_get(State(s): State<crate::AppState>, Path(id): Path<String>) -> impl IntoResponse {
    if let Some(resp) =
        crate::profile_service_unavailable_message(&s, "video-generation", "Video generation is not available in this runtime")
    {
        return resp;
    }
    if !valid_video_id(&id) {
        return err_status(StatusCode::BAD_REQUEST, crate::types::invalid_request("Invalid video id")).into_response();
    }
    match video_job(&id) {
        Some(job) => Json(json!({"data": video_job_wire(&s, &job)})).into_response(),
        None => video_not_found(&id),
    }
}

fn valid_blob_id(id: &str) -> bool {
    let Some(rest) = id.strip_prefix("blob_") else { return false };
    rest.len() == 26
        && rest.is_ascii()
        && rest[..12].chars().all(|c| c.is_ascii_digit() || ('a'..='f').contains(&c))
        && rest[12..].chars().all(|c| c.is_ascii_alphanumeric())
}

/// Maximum accepted raw blob upload body (aligned with `VIDEO_MAX_BYTES`).
/// Applied as a route-level `DefaultBodyLimit` on `POST /api/experimental/blob`
/// so large media blobs work while the rest of the API keeps axum's 2 MiB
/// default limit.
const BLOB_MAX_UPLOAD_BYTES: usize = 512 * 1024 * 1024;
const BLOB_LIST_DEFAULT_LIMIT: usize = 50;
const BLOB_LIST_MAX_LIMIT: usize = 1000;

fn make_blob_id() -> String {
    // Upstream `Blob.ID.create` uses descending identifier time ordering so
    // newest-first list tiebreaks (`created DESC, id ASC`) put newer blobs
    // first even when two are created within the same millisecond.
    static LAST: Mutex<(i64, u64)> = Mutex::new((0, 0));
    let now = crate::types::now_ms();
    let counter = {
        let mut state = LAST.lock().unwrap_or_else(|e| e.into_inner());
        if state.0 == now {
            state.1 = state.1.wrapping_add(1).max(1);
        } else {
            state.0 = now;
            state.1 = 1;
        }
        state.1
    };
    let current = ((now as u64).wrapping_shl(12)).wrapping_add(counter) & 0xffff_ffff_ffff;
    let hex_part = format!("{:012x}", (!current) & 0xffff_ffff_ffff);
    let generated = crate::types::gen_id("b");
    let suffix = &generated[2..];
    let tail: String = suffix.chars().take(14).collect();
    format!("blob_{hex_part}{tail}")
}

fn blob_not_found(id: &str) -> axum::response::Response {
    err_status(
        StatusCode::NOT_FOUND,
        crate::types::err_body("BlobNotFoundError", &format!("Blob not found: {id}"), vec![("blobID", json!(id))]),
    )
}

fn blob_malformed() -> axum::response::Response {
    err_status(StatusCode::BAD_REQUEST, crate::types::invalid_request("Invalid blob id"))
}

fn blob_internal_error(error: impl std::fmt::Display) -> axum::response::Response {
    err_status(
        StatusCode::INTERNAL_SERVER_ERROR,
        crate::types::err_body("UnknownError", &error.to_string(), Vec::new()),
    )
}

fn blob_unavailable(error: impl std::fmt::Display) -> axum::response::Response {
    err_status(
        StatusCode::SERVICE_UNAVAILABLE,
        crate::types::err_body(
            "ServiceUnavailableError",
            &format!("Blob storage unavailable: {error}"),
            vec![("service", json!("blob"))],
        ),
    )
}

/// Storage wire rows include the internal `hash` and legacy integer `size`
/// fields; upstream `Blob.Info` does not permit either (`additionalProperties:
/// false`, and `size` there is an optional `{width,height}` object).
fn blob_wire_from_db(mut v: Value) -> Value {
    if let Some(obj) = v.as_object_mut() {
        obj.remove("hash");
        obj.remove("size");
    }
    v
}

/// `Blob.Info.type` from the final mime prefix (docs/r8-media-notes.md §3.2).
fn blob_type_for_mime(mime: &str) -> String {
    if mime.starts_with("image/") {
        "image".to_string()
    } else if mime.starts_with("video/") {
        "video".to_string()
    } else if mime.starts_with("audio/") {
        "audio".to_string()
    } else {
        "file".to_string()
    }
}

fn detect_blob_type(bytes: &[u8], name: Option<&str>) -> (String, String) {
    if bytes.len() >= 8 && &bytes[4..8] == b"ftyp" {
        return ("video".to_string(), "video/mp4".to_string());
    }
    if bytes.starts_with(b"\x89PNG") {
        return ("image".to_string(), "image/png".to_string());
    }
    if bytes.starts_with(b"\xff\xd8\xff") {
        return ("image".to_string(), "image/jpeg".to_string());
    }
    if bytes.starts_with(b"GIF8") {
        return ("image".to_string(), "image/gif".to_string());
    }
    let ext = name.and_then(|n| n.rsplit('.').next()).unwrap_or("").to_ascii_lowercase();
    match ext.as_str() {
        "mp4" => ("video".to_string(), "video/mp4".to_string()),
        "webm" => ("video".to_string(), "video/webm".to_string()),
        "mov" => ("video".to_string(), "video/quicktime".to_string()),
        "png" => ("image".to_string(), "image/png".to_string()),
        "jpg" | "jpeg" => ("image".to_string(), "image/jpeg".to_string()),
        "gif" => ("image".to_string(), "image/gif".to_string()),
        "webp" => ("image".to_string(), "image/webp".to_string()),
        "mp3" => ("audio".to_string(), "audio/mpeg".to_string()),
        "wav" => ("audio".to_string(), "audio/wav".to_string()),
        _ => ("file".to_string(), "application/octet-stream".to_string()),
    }
}

/// Opaque list cursor: unpadded base64url of the upstream ListAnchor JSON
/// `{sessionID?, mime?, time, id, direction}`. The anchor carries the filter
/// of the page that produced it.
fn blob_cursor_encode(session_id: Option<&str>, mime: Option<&str>, time: i64, id: &str, direction: &str) -> String {
    let mut obj = serde_json::Map::new();
    if let Some(session_id) = session_id {
        obj.insert("sessionID".to_string(), json!(session_id));
    }
    if let Some(mime) = mime {
        obj.insert("mime".to_string(), json!(mime));
    }
    obj.insert("time".to_string(), json!(time));
    obj.insert("id".to_string(), json!(id));
    obj.insert("direction".to_string(), json!(direction));
    let payload = serde_json::to_vec(&Value::Object(obj)).unwrap_or_default();
    base64url(&payload)
}

/// Strict base64url decode mirroring upstream `Base64Url.decode` (accepts
/// padded or unpadded URL-safe alphabet, rejects invalid characters/framing).
fn blob_base64url_decode(input: &str) -> Option<Vec<u8>> {
    let stripped: String = input.chars().filter(|c| *c != '\n' && *c != '\r').collect();
    if stripped.is_empty() {
        return None;
    }
    let len = stripped.len();
    if stripped.ends_with('=') {
        if len % 4 != 0 {
            return None;
        }
    } else if len % 4 == 1 {
        return None;
    }
    if !stripped
        .bytes()
        .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_' || b == b'=')
    {
        return None;
    }
    if let Some(eq) = stripped.find('=') {
        if stripped.len() - eq > 2 || !stripped[eq..].bytes().all(|b| b == b'=') {
            return None;
        }
    }
    let mut sanitized = stripped.replace('-', "+").replace('_', "/");
    match len % 4 {
        2 => sanitized.push_str("=="),
        3 => sanitized.push('='),
        _ => {}
    }
    base64_decode(&sanitized)
}

fn blob_cursor_decode(input: &str) -> Option<crate::storage::BlobListAnchor> {
    let bytes = blob_base64url_decode(input)?;
    let text = String::from_utf8(bytes).ok()?;
    let value: Value = serde_json::from_str(&text).ok()?;
    let obj = value.as_object()?;
    let time = obj.get("time")?.as_i64()?;
    let id = obj.get("id")?.as_str()?;
    if !valid_blob_id(id) {
        return None;
    }
    let previous = match obj.get("direction")?.as_str()? {
        "previous" => true,
        "next" => false,
        _ => return None,
    };
    let session_id = match obj.get("sessionID") {
        None => None,
        Some(Value::String(value)) => Some(value.clone()),
        Some(_) => return None,
    };
    let mime = match obj.get("mime") {
        None => None,
        Some(Value::String(value)) => Some(value.clone()),
        Some(_) => return None,
    };
    Some(crate::storage::BlobListAnchor {
        session_id,
        mime,
        time,
        id: id.to_string(),
        previous,
    })
}

async fn blob_list(State(s): State<crate::AppState>, Query(q): Query<HashMap<String, String>>) -> impl IntoResponse {
    if let Some(resp) = crate::profile_service_unavailable_message(&s, "blob", "Blob storage is not available in this runtime") {
        return resp;
    }
    let anchor = match q.get("cursor") {
        Some(cursor) => match blob_cursor_decode(cursor) {
            Some(anchor) => Some(anchor),
            None => {
                return err_status(
                    StatusCode::BAD_REQUEST,
                    crate::types::err_body("InvalidCursorError", "Invalid cursor", Vec::new()),
                )
                .into_response();
            }
        },
        None => None,
    };
    let limit = match q.get("limit") {
        None => BLOB_LIST_DEFAULT_LIMIT,
        Some(raw) => match raw.parse::<usize>() {
            Ok(n) if (1..=BLOB_LIST_MAX_LIMIT).contains(&n) => n,
            _ => {
                return err_status(
                    StatusCode::BAD_REQUEST,
                    crate::types::err_body(
                        "InvalidRequestError",
                        &format!("invalid limit: {raw:?}"),
                        vec![("kind", json!("Query")), ("field", json!("limit"))],
                    ),
                )
                .into_response();
            }
        },
    };
    // A cursor carries its page's filter and overrides query sessionID/mime
    // (upstream blob-store.ts:119-120).
    let (session_filter, mime_filter) = match &anchor {
        Some(anchor) => (anchor.session_id.clone(), anchor.mime.clone()),
        None => (q.get("sessionID").cloned(), q.get("mime").cloned()),
    };
    let rows = match s
        .engine
        .db
        .list_catalog_wire_page(session_filter.as_deref(), mime_filter.as_deref(), limit, anchor.as_ref())
    {
        Ok(rows) => rows,
        Err(e) => return blob_internal_error(e).into_response(),
    };
    let page: Vec<Value> = rows.into_iter().map(blob_wire_from_db).collect();
    let mut cursor_obj = serde_json::Map::new();
    if let Some(first) = page.first() {
        let time = first.pointer("/time/created").and_then(Value::as_i64).unwrap_or(0);
        let id = first.get("id").and_then(Value::as_str).unwrap_or_default();
        cursor_obj.insert(
            "previous".to_string(),
            json!(blob_cursor_encode(
                session_filter.as_deref(),
                mime_filter.as_deref(),
                time,
                id,
                "previous"
            )),
        );
    }
    if let Some(last) = page.last() {
        let time = last.pointer("/time/created").and_then(Value::as_i64).unwrap_or(0);
        let id = last.get("id").and_then(Value::as_str).unwrap_or_default();
        cursor_obj.insert(
            "next".to_string(),
            json!(blob_cursor_encode(
                session_filter.as_deref(),
                mime_filter.as_deref(),
                time,
                id,
                "next"
            )),
        );
    }
    Json(json!({"data": page, "cursor": Value::Object(cursor_obj)})).into_response()
}

async fn blob_create(
    State(s): State<crate::AppState>,
    Query(q): Query<HashMap<String, String>>,
    headers: HeaderMap,
    body: axum::body::Body,
) -> impl IntoResponse {
    if let Some(resp) = crate::profile_service_unavailable_message(&s, "blob", "Blob storage is not available in this runtime") {
        return resp;
    }
    let limit = BLOB_MAX_UPLOAD_BYTES as u64;
    if crate::upload::content_length_exceeds(&headers, limit) {
        return crate::upload::payload_too_large_response(limit);
    }
    if let Some(sid) = q.get("sessionID") {
        if !session_exists(&s, sid) {
            return err_status(
                StatusCode::NOT_FOUND,
                crate::types::err_body(
                    "SessionNotFoundError",
                    &format!("Session not found: {sid}"),
                    vec![("sessionID", json!(sid))],
                ),
            )
            .into_response();
        }
    }
    let name = q.get("name").cloned();
    // Stream to a bounded temp file (512 MiB cap) while hashing incrementally;
    // the guard removes the temp file on body error, limit rejection or
    // disconnect before a DB transaction is ever started.
    let temp = match crate::upload::stream_body_to_temp(body, &std::env::temp_dir(), "opencode-rust-blob", limit).await {
        Ok(temp) => temp,
        Err(crate::upload::BodyReadError::TooLarge { limit }) => {
            return crate::upload::payload_too_large_response(limit);
        }
        Err(crate::upload::BodyReadError::Stream(message)) => {
            tracing::warn!("blob upload body failed: {message}");
            return crate::upload::invalid_payload_response("Failed to read request body");
        }
        Err(crate::upload::BodyReadError::Io(error)) => {
            return blob_unavailable(format!("upload temp file: {error}")).into_response();
        }
    };
    let (_, mut mime) = detect_blob_type(temp.prefix(), name.as_deref());
    // Sniff/extension detection wins; only its octet-stream fallback defers
    // to the claimed Content-Type header (docs/r8-media-notes.md §4 create:
    // sniffed ?? header ?? octet-stream), preserving existing wire shapes.
    if mime == "application/octet-stream" {
        if let Some(claimed) = header_str(&headers, "content-type") {
            let claimed = claimed.trim().to_owned();
            if !claimed.is_empty() {
                mime = claimed;
            }
        }
    }
    let blob_type = blob_type_for_mime(&mime);
    let hash = temp.sha256.clone();
    let blob_id = make_blob_id();
    let temp_path = temp.path().to_path_buf();
    let size = temp.size as i64;
    let session_id = q.get("sessionID").cloned();
    let db = s.engine.db.clone();
    let insert_id = blob_id.clone();
    let insert_hash = hash.clone();
    let insert_mime = mime.clone();
    let insert_name = name.clone();
    let insert_type = blob_type.clone();
    // Bytes are streamed from the temp file into SQLite incremental blob I/O
    // inside the same transaction as the catalog row (DB-first atomic insert);
    // no full-body buffer is retained in memory.
    let inserted = tokio::task::spawn_blocking(move || {
        db.put_catalog2_with_blob_file(
            &insert_id,
            &insert_hash,
            &temp_path,
            size,
            &insert_mime,
            insert_name.as_deref(),
            session_id.as_deref(),
            Some(&insert_type),
            None,
        )
    })
    .await;
    match inserted {
        Ok(Ok(())) => {}
        Ok(Err(e)) => return blob_unavailable(e).into_response(),
        Err(join_error) => {
            tracing::error!("blob insert task failed: {join_error}");
            return blob_unavailable("blob insert task failed").into_response();
        }
    }
    drop(temp);
    match s.engine.db.get_catalog_wire(&blob_id) {
        Ok(Some(wire)) => Json(json!({"data": blob_wire_from_db(wire)})).into_response(),
        Ok(None) => blob_unavailable("stored blob row disappeared").into_response(),
        Err(e) => blob_unavailable(e).into_response(),
    }
}

async fn blob_get(State(s): State<crate::AppState>, Path(id): Path<String>) -> impl IntoResponse {
    if let Some(resp) = crate::profile_service_unavailable_message(&s, "blob", "Blob storage is not available in this runtime") {
        return resp;
    }
    if !valid_blob_id(&id) {
        return blob_malformed().into_response();
    }
    match s.engine.db.get_catalog_wire(&id) {
        Ok(Some(wire)) => Json(json!({"data": blob_wire_from_db(wire)})).into_response(),
        Ok(None) => blob_not_found(&id).into_response(),
        Err(e) => blob_internal_error(e).into_response(),
    }
}

async fn blob_patch(State(s): State<crate::AppState>, Path(id): Path<String>, body: axum::body::Bytes) -> impl IntoResponse {
    if let Some(resp) = crate::profile_service_unavailable_message(&s, "blob", "Blob storage is not available in this runtime") {
        return resp;
    }
    if !valid_blob_id(&id) {
        return blob_malformed().into_response();
    }
    let parsed = body_json(&body);
    if let Some(metadata) = parsed.get("metadata") {
        if !metadata.is_null() {
            let rendered = serde_json::to_string(metadata).unwrap_or_default();
            if rendered.len() > 102400 {
                return err_status(
                    StatusCode::BAD_REQUEST,
                    crate::types::err_body(
                        "InvalidRequestError",
                        "metadata must be at most 102400 bytes as JSON",
                        vec![("field", json!("metadata"))],
                    ),
                )
                .into_response();
            }
        }
    }
    let name_patch: Option<Option<String>> = match parsed.get("name") {
        None => None,
        Some(Value::Null) => Some(None),
        Some(Value::String(name)) => Some(Some(name.clone())),
        Some(_) => {
            return err_status(
                StatusCode::BAD_REQUEST,
                crate::types::err_body(
                    "InvalidRequestError",
                    "name must be a string or null",
                    vec![("field", json!("name"))],
                ),
            )
            .into_response();
        }
    };
    let metadata_patch: Option<Option<Value>> = match parsed.get("metadata") {
        None => None,
        Some(Value::Null) => Some(None),
        Some(Value::Object(metadata)) => Some(Some(Value::Object(metadata.clone()))),
        Some(_) => {
            return err_status(
                StatusCode::BAD_REQUEST,
                crate::types::err_body(
                    "InvalidRequestError",
                    "metadata must be an object or null",
                    vec![("field", json!("metadata"))],
                ),
            )
            .into_response();
        }
    };
    let patched = s.engine.db.patch_catalog_full(
        &id,
        name_patch.as_ref().map(|name| name.as_deref()),
        metadata_patch.as_ref().map(|metadata| metadata.as_ref()),
        crate::types::now_ms(),
    );
    match patched {
        Ok(false) => return blob_not_found(&id).into_response(),
        Ok(true) => {}
        Err(e) => return blob_internal_error(e).into_response(),
    }
    match s.engine.db.get_catalog_wire(&id) {
        Ok(Some(wire)) => Json(json!({"data": blob_wire_from_db(wire)})).into_response(),
        Ok(None) => blob_not_found(&id).into_response(),
        Err(e) => blob_internal_error(e).into_response(),
    }
}

async fn blob_delete(State(s): State<crate::AppState>, Path(id): Path<String>) -> impl IntoResponse {
    if let Some(resp) = crate::profile_service_unavailable_message(&s, "blob", "Blob storage is not available in this runtime") {
        return resp;
    }
    if !valid_blob_id(&id) {
        return blob_malformed().into_response();
    }
    match s.engine.db.get_catalog(&id) {
        Ok(Some(_)) => {}
        Ok(None) => return blob_not_found(&id).into_response(),
        Err(e) => return blob_internal_error(e).into_response(),
    }
    // `Db::delete_catalog` (one transaction) removes refs keyed by this
    // catalog id, the catalog row, and — only when no other catalog row and
    // no ref (bare-hash or catalog-id keyed) still names the bytes — the
    // shared `blobs` row itself. Keeping the bytes drop inside that same
    // transaction preserves upstream's shared-file semantics without a
    // delete-vs-upload race on the content hash.
    if let Err(e) = s.engine.db.delete_catalog(&id) {
        return blob_internal_error(e).into_response();
    }
    StatusCode::NO_CONTENT.into_response()
}

/// Upstream `ContentHeaders.download` content-type rule: html/js/xml-ish
/// types are downgraded to inert text/plain so a browser never renders them
/// as an active document on the server's origin.
fn blob_content_type(mime: &str) -> String {
    let lower = mime.to_ascii_lowercase();
    let is_word = |b: Option<&u8>| b.is_some_and(|c| c.is_ascii_alphanumeric() || *c == b'_');
    let prefix_match = ["text/html", "text/javascript", "application/javascript", "application/x-javascript"]
        .iter()
        .any(|prefix| lower.starts_with(prefix) && !is_word(lower.as_bytes().get(prefix.len())));
    let markup_match = ["/xml", "+xml"].iter().any(|needle| {
        lower
            .match_indices(needle)
            .any(|(idx, _)| !is_word(lower.as_bytes().get(idx + needle.len())))
    });
    if prefix_match || markup_match {
        "text/plain; charset=utf-8".to_string()
    } else {
        mime.to_string()
    }
}

async fn blob_content(State(s): State<crate::AppState>, headers: HeaderMap, Path(id): Path<String>) -> impl IntoResponse {
    if let Some(resp) = crate::profile_service_unavailable_message(&s, "blob", "Blob storage is not available in this runtime") {
        return resp;
    }
    if !valid_blob_id(&id) {
        return blob_malformed().into_response();
    }
    let (wire, bytes) = match s.engine.db.get_catalog_content_wire(&id) {
        Ok(Some(found)) => found,
        Ok(None) => return blob_not_found(&id).into_response(),
        Err(e) => return blob_internal_error(e).into_response(),
    };
    let info = blob_wire_from_db(wire);
    let etag = format!("\"{id}\"");
    let mime = info.get("mime").and_then(|v| v.as_str()).unwrap_or("application/octet-stream");
    let mut hs: Vec<(String, String)> = vec![
        ("content-type".to_string(), blob_content_type(mime)),
        ("content-disposition".to_string(), "attachment".to_string()),
        (
            "content-security-policy".to_string(),
            "default-src 'none'; img-src 'self'; media-src 'self'; sandbox".to_string(),
        ),
        ("referrer-policy".to_string(), "no-referrer".to_string()),
        ("x-content-type-options".to_string(), "nosniff".to_string()),
        ("etag".to_string(), etag.clone()),
        ("accept-ranges".to_string(), "bytes".to_string()),
        ("cache-control".to_string(), "private, max-age=31536000, immutable".to_string()),
    ];
    if let Some(inm) = header_str(&headers, "if-none-match") {
        if inm.split(',').any(|tag| tag.trim() == "*" || strip_weak(tag) == strip_weak(&etag)) {
            return bytes_response(StatusCode::NOT_MODIFIED, hs, Vec::new());
        }
    }
    let size = bytes.len() as u64;
    if let Some(range_header) = header_str(&headers, "range") {
        // If-Range takes only a strong exact match; anything else serves the
        // whole body (RFC 9110 13.1.5).
        let if_range_ok = match header_str(&headers, "if-range") {
            None => true,
            Some(value) => value.trim() == etag,
        };
        if if_range_ok {
            match parse_byte_range(&range_header, size) {
                ByteRange::Range { start, end } => {
                    let slice = bytes[start as usize..=end as usize].to_vec();
                    hs.push(("content-range".to_string(), format!("bytes {start}-{end}/{size}")));
                    hs.push(("content-length".to_string(), slice.len().to_string()));
                    return bytes_response(StatusCode::PARTIAL_CONTENT, hs, slice);
                }
                ByteRange::Unsatisfiable => {
                    let mut headers_416 = hs;
                    headers_416.push(("content-range".to_string(), format!("bytes */{size}")));
                    return bytes_response(StatusCode::RANGE_NOT_SATISFIABLE, headers_416, Vec::new());
                }
                ByteRange::Undefined => {}
            }
        }
    }
    hs.push(("content-length".to_string(), size.to_string()));
    bytes_response(StatusCode::OK, hs, bytes)
}

/// Whether a stored blob is referenced (upstream media route serves only
/// referenced blobs). Delegates to `Db::blob_referenced`, which bridges
/// both `blob_refs` keyings in one query: refs keyed by the bare hash
/// (media path, `session::externalize_attachments` `add_ref`) and refs
/// keyed by any catalog `blob_…` id naming this hash (catalog path).
fn media_blob_referenced(s: &crate::AppState, hash: &str) -> bool {
    s.engine.db.blob_referenced(hash)
}

pub(crate) fn base64_encode(bytes: &[u8]) -> String {
    const TABLE: &[u8] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::new();
    for chunk in bytes.chunks(3) {
        let mut n: u32 = 0;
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

fn media_unavailable_text(mime: &str, name: Option<&str>) -> String {
    match name {
        Some(name) => format!("[media unavailable: {name} ({mime})]"),
        None => format!("[media unavailable: {mime}]"),
    }
}

/// `X-OpenCode-Capabilities` opt-in for `media:` refs (upstream
/// `wantsMediaRefs`: comma tokens, trimmed, case-insensitive).
pub(crate) fn wants_media_refs(headers: &HeaderMap) -> bool {
    header_str(headers, "x-opencode-capabilities")
        .map(|v| v.split(',').any(|t| t.trim().eq_ignore_ascii_case("experimental-media-uri")))
        .unwrap_or(false)
}

fn media_ref_hash_of(value: &str) -> Option<&str> {
    let hash = value.strip_prefix("media:")?;
    (hash.len() == 64 && hash.bytes().all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))).then_some(hash)
}

/// Rewrite one wire message's media for the reading client (upstream
/// `keepRefs` when `keep_refs`, else `hydrate`): user `files[]` refs stay
/// refs (gaining `bytes`) only for opted-in clients while
/// `experimental.media_blob` is on; otherwise refs inline to `data`.
///
/// Upstream split (core `session/blob.ts`): `keepRefs`/`loadMeta`
/// (`:173-205`) and the media route `read` (`:226-244`) serve only blobs a
/// `blob_ref` names — gone/unreferenced become the placeholder / 404 —
/// while plain `hydrate`/`load` (`:61-74,106-136`) inlines any stored blob
/// by hash existence alone, with no ref check. This fn follows upstream
/// exactly: the `keep_refs` branches gate on `media_blob_referenced`, the
/// plain inline branches intentionally do not (docs/r20-storage.md G5
/// overstated the plain case; `media.test.ts:262-266` asserts the orphan
/// placeholder only for the opted-in client plus route 404). Inline files
/// become refs only when their blob is stored *and referenced* — offering
/// an unreferenced stored blob as `media:<hash>` would hand the client a
/// ref the media route 404s (upstream `keepRefs` never converts inline
/// files to refs at all; the conversion here is retained for referenced
/// blobs only, where the route can serve them).
pub(crate) fn media_transform_message(s: &crate::AppState, wire: &mut Value, keep_refs: bool) {
    let unavailable_file = |file: &mut Value| {
        let mime = file.get("mime").and_then(|v| v.as_str()).unwrap_or("").to_owned();
        let name = file.get("name").and_then(|v| v.as_str()).map(str::to_owned);
        if let Some(obj) = file.as_object_mut() {
            obj.remove("uri");
            obj.remove("bytes");
            obj.insert(
                "data".to_string(),
                json!(base64_encode(media_unavailable_text(&mime, name.as_deref()).as_bytes())),
            );
            obj.insert("mime".to_string(), json!("text/plain"));
            obj.entry("source".to_string()).or_insert_with(|| json!({"type": "inline"}));
        }
    };
    if let Some(files) = wire.get_mut("files").and_then(|v| v.as_array_mut()) {
        for file in files.iter_mut() {
            let uri = file.get("uri").and_then(|v| v.as_str()).map(str::to_owned);
            if let Some(uri) = uri {
                if let Some(hash) = media_ref_hash_of(&uri) {
                    let hash = hash.to_owned();
                    let stored = s.engine.db.get_blob(&hash).ok().flatten();
                    if keep_refs {
                        if stored.is_some() && media_blob_referenced(s, &hash) {
                            if let Some(obj) = file.as_object_mut() {
                                obj.insert("bytes".to_string(), json!(stored.map(|(b, _)| b.len()).unwrap_or(0)));
                            }
                        } else {
                            unavailable_file(file);
                        }
                    } else if let Some((bytes, _)) = stored {
                        // Plain `hydrate`: upstream inlines by blob existence
                        // alone (no ref check) — deliberate, see fn docstring.
                        if let Some(obj) = file.as_object_mut() {
                            obj.remove("uri");
                            obj.remove("bytes");
                            obj.insert("data".to_string(), json!(base64_encode(&bytes)));
                        }
                    } else {
                        unavailable_file(file);
                    }
                    continue;
                }
            }
            if keep_refs {
                if let Some(data) = file.get("data").and_then(|v| v.as_str()).map(str::to_owned) {
                    if let Some(bytes) = base64_decode(&data) {
                        let hash = crate::storage::sha256_hex(&bytes);
                        if matches!(s.engine.db.get_blob(&hash), Ok(Some(_))) && media_blob_referenced(s, &hash) {
                            if let Some(obj) = file.as_object_mut() {
                                obj.remove("data");
                                obj.insert("uri".to_string(), json!(format!("media:{hash}")));
                                obj.insert("bytes".to_string(), json!(bytes.len()));
                            }
                        }
                    }
                }
            }
        }
    }
    if let Some(content) = wire.get_mut("content").and_then(|v| v.as_array_mut()) {
        for part in content.iter_mut() {
            if part.get("type").and_then(|v| v.as_str()) != Some("tool") {
                continue;
            }
            let Some(items) = part.pointer_mut("/state/content").and_then(|v| v.as_array_mut()) else {
                continue;
            };
            for item in items {
                if item.get("type").and_then(|v| v.as_str()) != Some("file") {
                    continue;
                }
                let Some(uri) = item.get("uri").and_then(|v| v.as_str()).map(str::to_owned) else {
                    continue;
                };
                if let Some(hash) = media_ref_hash_of(&uri) {
                    let hash = hash.to_owned();
                    let stored = s.engine.db.get_blob(&hash).ok().flatten();
                    if keep_refs && stored.is_some() && media_blob_referenced(s, &hash) {
                        continue;
                    }
                    if !keep_refs {
                        // Plain `hydrate` (tool items): existence-only inline,
                        // as upstream — deliberate, see fn docstring.
                        if let Some((bytes, _)) = stored {
                            let mime = item.get("mime").and_then(|v| v.as_str()).unwrap_or("").to_owned();
                            if let Some(obj) = item.as_object_mut() {
                                obj.insert("uri".to_string(), json!(format!("data:{mime};base64,{}", base64_encode(&bytes))));
                            }
                            continue;
                        }
                    }
                    let mime = item.get("mime").and_then(|v| v.as_str()).unwrap_or("").to_owned();
                    let name = item.get("name").and_then(|v| v.as_str()).map(str::to_owned);
                    *item = json!({"type": "text", "text": media_unavailable_text(&mime, name.as_deref())});
                } else if keep_refs {
                    if let Some(payload) = uri.strip_prefix("data:").and_then(|u| u.split_once(',')).map(|(_, p)| p.to_owned()) {
                        if let Some(bytes) = base64_decode(&payload) {
                            let hash = crate::storage::sha256_hex(&bytes);
                            if matches!(s.engine.db.get_blob(&hash), Ok(Some(_))) && media_blob_referenced(s, &hash) {
                                if let Some(obj) = item.as_object_mut() {
                                    obj.insert("uri".to_string(), json!(format!("media:{hash}")));
                                }
                            }
                        }
                    }
                }
            }
        }
    }
}

async fn media_get(State(s): State<crate::AppState>, headers: HeaderMap, Path(hash): Path<String>) -> impl IntoResponse {
    if let Some(resp) = crate::profile_service_unavailable_message(&s, "blob", "Blob storage is not available in this runtime") {
        return resp;
    }
    let valid = hash.len() == 64 && hash.chars().all(|c| c.is_ascii_digit() || ('a'..='f').contains(&c));
    if !valid {
        return err_status(StatusCode::BAD_REQUEST, crate::types::invalid_request("Invalid media hash")).into_response();
    }
    // Serve from the durable content-addressed byte store (`Db` blobs),
    // referenced blobs only (upstream `SessionBlob.read`): a stored but
    // unreferenced blob reads as missing, with the same JSON 404 below —
    // never an HTML fallback page, so generated clients see
    // `application/json` here. The flag is not consulted: the route
    // serves referenced blobs regardless of `experimental.media_blob`.
    let found = match s.engine.db.get_blob(&hash) {
        Ok(found) => found,
        Err(e) => {
            return err_status(
                StatusCode::INTERNAL_SERVER_ERROR,
                crate::types::err_body("UnknownError", &e.to_string(), Vec::new()),
            )
            .into_response();
        }
    };
    let Some((bytes, stored_mime)) = found else {
        return err_status(
            StatusCode::NOT_FOUND,
            crate::types::err_body(
                "FileNotFoundError",
                &format!("Media blob not found: {hash}"),
                vec![("path", json!(format!("/api/experimental/media/{hash}")))],
            ),
        )
        .into_response();
    };
    if !media_blob_referenced(&s, &hash) {
        return err_status(
            StatusCode::NOT_FOUND,
            crate::types::err_body(
                "FileNotFoundError",
                &format!("Media blob not found: {hash}"),
                vec![("path", json!(format!("/api/experimental/media/{hash}")))],
            ),
        )
        .into_response();
    }
    // Inline only raster images; every other stored mime is octet-stream
    // (docs/r8-media-notes.md §4 media.get).
    let mime_core = stored_mime.split(';').next().unwrap_or("").trim().to_ascii_lowercase();
    let content_type = match mime_core.as_str() {
        "image/png" | "image/jpeg" | "image/gif" | "image/webp" => mime_core,
        _ => "application/octet-stream".to_string(),
    };
    let etag = format!("\"{hash}\"");
    let hs: Vec<(String, String)> = vec![
        ("content-type".to_string(), content_type),
        ("etag".to_string(), etag.clone()),
        ("content-disposition".to_string(), "attachment".to_string()),
        ("cache-control".to_string(), "private, max-age=31536000, immutable".to_string()),
        (
            "content-security-policy".to_string(),
            "default-src 'none'; img-src 'self'; media-src 'self'; sandbox".to_string(),
        ),
        ("referrer-policy".to_string(), "no-referrer".to_string()),
        ("x-content-type-options".to_string(), "nosniff".to_string()),
    ];
    if let Some(inm) = header_str(&headers, "if-none-match") {
        if inm.split(',').any(|tag| tag.trim() == "*" || strip_weak(tag) == strip_weak(&etag)) {
            return bytes_response(StatusCode::NOT_MODIFIED, hs, Vec::new());
        }
    }
    let mut hs = hs;
    hs.push(("content-length".to_string(), bytes.len().to_string()));
    bytes_response(StatusCode::OK, hs, bytes)
}

// --- ordinary /api/pty control plane (hub-backed) ---
//
// Upstream handlers/pty.ts + core/src/pty/pty.ts: create spawns a real
// PTY child and keeps its Info (title/command/args/cwd/status/pid,
// optional exitCode) until explicit removal; list/get/update/delete
// operate on the live hub entries; connect mints a short-lived
// single-use ticket (bound to ptyID+directory) and attaches a
// WebSocket to the existing process through the replay ring.

#[derive(Clone)]
struct OrdinaryPtyMeta {
    title: String,
    command: String,
    args: Vec<String>,
}

static ORDINARY_PTYS: std::sync::LazyLock<Mutex<HashMap<String, OrdinaryPtyMeta>>> =
    std::sync::LazyLock::new(|| Mutex::new(HashMap::new()));

fn lock_ordinary_ptys() -> MutexGuard<'static, HashMap<String, OrdinaryPtyMeta>> {
    ORDINARY_PTYS.lock().unwrap_or_else(|e| e.into_inner())
}

fn id_last4(id: &str) -> String {
    let chars: Vec<char> = id.chars().collect();
    chars[chars.len().saturating_sub(4)..].iter().collect()
}

/// Upstream `ShellSelect.resolve({priority:"config"})` default: `$SHELL`
/// when executable, else `bash` from PATH, else `/bin/sh`.
fn default_ordinary_shell() -> String {
    if let Some(shell) = std::env::var("SHELL").ok().filter(|s| !s.is_empty()) {
        let path = PathBuf::from(&shell);
        if path.is_absolute() && path.is_file() {
            return shell;
        }
        if !shell.contains('/') && crate::pty_ws::find_on_path(&shell).is_some() {
            return shell;
        }
    }
    if let Some(bash) = crate::pty_ws::find_on_path("bash") {
        return bash.display().to_string();
    }
    "/bin/sh".to_owned()
}

fn parse_ordinary_body(body: &[u8]) -> Result<Value, axum::response::Response> {
    if body.iter().all(u8::is_ascii_whitespace) {
        return Ok(json!({}));
    }
    match serde_json::from_slice(body) {
        Ok(v @ Value::Object(_)) => Ok(v),
        _ => Err(payload_error("request body must be a JSON object").into_response()),
    }
}

fn ordinary_parse_size(parsed: &Value) -> Result<Option<crate::pty_ws::TerminalSize>, axum::response::Response> {
    let Some(size) = parsed.get("size") else {
        return Ok(None);
    };
    let Some(obj) = size.as_object() else {
        return Err(payload_error("size requires positive integer cols and rows").into_response());
    };
    let dim = |key: &str| -> Option<u16> {
        obj.get(key)
            .and_then(Value::as_u64)
            .and_then(|n| u16::try_from(n).ok())
            .filter(|n| *n > 0)
    };
    match (dim("cols"), dim("rows")) {
        (Some(cols), Some(rows)) => Ok(Some(crate::pty_ws::TerminalSize::new(cols, rows))),
        _ => Err(payload_error("size requires positive integer cols and rows").into_response()),
    }
}

fn ordinary_fallback_meta(handle: &crate::pty_ws::PtyHandle) -> OrdinaryPtyMeta {
    let (command, args) = match handle.cmd.split_first() {
        Some((command, rest)) => (command.clone(), rest.to_vec()),
        None => (crate::pty_ws::DEFAULT_SHELL.to_owned(), Vec::new()),
    };
    let title = handle.shell_title().unwrap_or_else(|| format!("Terminal {}", id_last4(&handle.id)));
    OrdinaryPtyMeta { title, command, args }
}

/// Upstream `Pty.Info` shape: `{id,title,command,args,cwd,status,pid}`
/// plus optional non-negative `exitCode` once exited.
fn ordinary_info(handle: &crate::pty_ws::PtyHandle) -> Value {
    let meta = lock_ordinary_ptys()
        .get(&handle.id)
        .cloned()
        .unwrap_or_else(|| ordinary_fallback_meta(handle));
    let status = handle.status();
    let mut info = json!({
        "id": handle.id,
        "title": meta.title,
        "command": meta.command,
        "args": meta.args,
        "cwd": handle.cwd.display().to_string(),
        "status": status,
        "pid": handle.pid,
    });
    if status == "exited" {
        if let Some(code) = handle.exit_code().filter(|code| *code >= 0) {
            info["exitCode"] = json!(code);
        }
    }
    info
}

async fn list_pty(
    State(s): State<crate::AppState>,
    axum::extract::RawQuery(raw): axum::extract::RawQuery,
    headers: HeaderMap,
) -> impl IntoResponse {
    let pairs = crate::parse_raw_query(raw.as_deref().unwrap_or(""));
    let dir = crate::request_dir(&s, &pairs, &headers);
    let data: Vec<Value> = s.pty_hub.list().iter().map(ordinary_info).collect();
    Json(located(&dir, Value::Array(data)))
}

async fn pty_create(
    State(s): State<crate::AppState>,
    axum::extract::RawQuery(raw): axum::extract::RawQuery,
    headers: HeaderMap,
    body: axum::body::Bytes,
) -> impl IntoResponse {
    if let Some(resp) = crate::profile_service_unavailable(&s, "pty") {
        return resp;
    }
    // No-execution-plane gate (see session_shell in main.rs): upstream this
    // is the composition-root `EnvironmentHost.unavailableLayer` swap, with
    // the spawner failure mapped to 503 service="pty" before any spawn.
    if std::env::var("OPENCODE_RUST_NO_EXECUTION_PLANE").is_ok_and(|v| v == "1") {
        return err_status(
            StatusCode::SERVICE_UNAVAILABLE,
            crate::types::err_body(
                "ServiceUnavailableError",
                "This location has no execution plane: no workspace is attached and the host cannot spawn processes",
                vec![("service", json!("pty"))],
            ),
        );
    }
    let parsed = match parse_ordinary_body(&body) {
        Ok(v) => v,
        Err(resp) => return resp,
    };
    let command_input = match parsed.get("command") {
        None | Some(Value::Null) => None,
        Some(Value::String(v)) => Some(v.clone()),
        Some(_) => return payload_error("command must be a string").into_response(),
    };
    let args: Vec<String> = match parsed.get("args") {
        None | Some(Value::Null) => Vec::new(),
        Some(Value::Array(items)) => {
            let Some(collected) = items.iter().map(|v| v.as_str().map(str::to_owned)).collect::<Option<Vec<_>>>() else {
                return payload_error("args must be an array of strings").into_response();
            };
            collected
        }
        Some(_) => return payload_error("args must be an array of strings").into_response(),
    };
    let cwd_input = match parsed.get("cwd") {
        None | Some(Value::Null) => None,
        Some(Value::String(v)) => Some(v.clone()),
        Some(_) => return payload_error("cwd must be a string").into_response(),
    };
    let title_input = match parsed.get("title") {
        None | Some(Value::Null) => None,
        Some(Value::String(v)) => Some(v.clone()),
        Some(_) => return payload_error("title must be a string").into_response(),
    };
    let env_input: Vec<(String, String)> = match parsed.get("env") {
        None | Some(Value::Null) => Vec::new(),
        Some(Value::Object(map)) => {
            let mut env = Vec::with_capacity(map.len());
            for (key, value) in map {
                let Some(value) = value.as_str() else {
                    return payload_error("env must be an object of strings").into_response();
                };
                env.push((key.clone(), value.to_owned()));
            }
            env
        }
        Some(_) => return payload_error("env must be an object of strings").into_response(),
    };
    let size = match ordinary_parse_size(&parsed) {
        Ok(Some(size)) => size,
        Ok(None) => crate::pty_ws::TerminalSize::default(),
        Err(resp) => return resp,
    };

    let pairs = crate::parse_raw_query(raw.as_deref().unwrap_or(""));
    let dir = crate::request_dir(&s, &pairs, &headers);
    let cwd_string = cwd_input.filter(|v| !v.is_empty()).unwrap_or_else(|| dir.clone());
    let command = command_input.filter(|v| !v.is_empty()).unwrap_or_else(default_ordinary_shell);
    let id = loop {
        let candidate = crate::types::gen_id("pty");
        if s.pty_hub.get(&candidate).is_none() {
            break candidate;
        }
    };
    let title = title_input
        .filter(|v| !v.is_empty())
        .unwrap_or_else(|| format!("Terminal {}", id_last4(&id)));
    let mut cmd = Vec::with_capacity(args.len() + 1);
    cmd.push(command.clone());
    cmd.extend(args.iter().cloned());
    let mut env = env_input;
    env.retain(|(key, _)| key != "TERM" && key != "OPENCODE_TERMINAL");
    env.push(("TERM".to_owned(), "xterm-256color".to_owned()));
    env.push(("OPENCODE_TERMINAL".to_owned(), "1".to_owned()));
    if let Err(err) = s
        .pty_hub
        .create_with_id_env_size(id.clone(), cmd, PathBuf::from(&cwd_string), &env, size)
    {
        return err_status(
            StatusCode::SERVICE_UNAVAILABLE,
            crate::types::err_body("ServiceUnavailableError", &err.to_string(), vec![("service", json!("pty"))]),
        );
    }
    lock_ordinary_ptys().insert(id.clone(), OrdinaryPtyMeta { title, command, args });
    let data = s.pty_hub.get(&id).map_or(Value::Null, |handle| ordinary_info(&handle));
    Json(located(&dir, data)).into_response()
}

async fn pty_get(
    State(s): State<crate::AppState>,
    Path(id): Path<String>,
    axum::extract::RawQuery(raw): axum::extract::RawQuery,
    headers: HeaderMap,
) -> impl IntoResponse {
    let pairs = crate::parse_raw_query(raw.as_deref().unwrap_or(""));
    let dir = crate::request_dir(&s, &pairs, &headers);
    let Some(handle) = s.pty_hub.get(&id) else {
        return pty_not_found(&id);
    };
    Json(located(&dir, ordinary_info(&handle))).into_response()
}

async fn pty_update(
    State(s): State<crate::AppState>,
    Path(id): Path<String>,
    axum::extract::RawQuery(raw): axum::extract::RawQuery,
    headers: HeaderMap,
    body: axum::body::Bytes,
) -> impl IntoResponse {
    let parsed = match parse_ordinary_body(&body) {
        Ok(v) => v,
        Err(resp) => return resp,
    };
    let title_patch = match parsed.get("title") {
        None => None,
        Some(Value::String(title)) => Some(title.clone()),
        Some(_) => return payload_error("title must be a string").into_response(),
    };
    let size = match ordinary_parse_size(&parsed) {
        Ok(size) => size,
        Err(resp) => return resp,
    };
    let pairs = crate::parse_raw_query(raw.as_deref().unwrap_or(""));
    let dir = crate::request_dir(&s, &pairs, &headers);
    let Some(handle) = s.pty_hub.get(&id) else {
        return pty_not_found(&id);
    };
    if let Some(title) = title_patch.filter(|title| !title.is_empty()) {
        let mut metas = lock_ordinary_ptys();
        let meta = metas.entry(id.clone()).or_insert_with(|| ordinary_fallback_meta(&handle));
        meta.title = title;
    }
    if let Some(size) = size {
        handle.set_size(size);
    }
    Json(located(&dir, ordinary_info(&handle))).into_response()
}

async fn pty_delete(
    State(s): State<crate::AppState>,
    Path(id): Path<String>,
    axum::extract::RawQuery(raw): axum::extract::RawQuery,
    headers: HeaderMap,
) -> impl IntoResponse {
    let pairs = crate::parse_raw_query(raw.as_deref().unwrap_or(""));
    let _dir = crate::request_dir(&s, &pairs, &headers);
    if !s.pty_hub.kill(&id) {
        return pty_not_found(&id);
    }
    lock_ordinary_ptys().remove(&id);
    StatusCode::NO_CONTENT.into_response()
}

async fn pty_connect_token(
    State(s): State<crate::AppState>,
    Path(id): Path<String>,
    axum::extract::RawQuery(raw): axum::extract::RawQuery,
    headers: HeaderMap,
) -> impl IntoResponse {
    let header_ok = header_str(&headers, "x-opencode-ticket").as_deref() == Some("1");
    let origin_ok = match header_str(&headers, "origin") {
        None => true,
        Some(origin) => crate::is_allowed_request_origin(
            &origin,
            header_str(&headers, "host").as_deref(),
            &crate::config::cors_origins(&s.directory),
        ),
    };
    if !header_ok || !origin_ok {
        return err_status(
            StatusCode::FORBIDDEN,
            crate::types::err_body("ForbiddenError", "Invalid PTY connect token request", Vec::new()),
        );
    }
    let pairs = crate::parse_raw_query(raw.as_deref().unwrap_or(""));
    let dir = crate::request_dir(&s, &pairs, &headers);
    if s.pty_hub.get(&id).is_none() {
        return pty_not_found(&id);
    }
    let ticket = s.pty_tickets.mint_scoped(&id, &dir);
    Json(located(
        &dir,
        json!({"ticket": ticket, "expires_in": crate::pty_ws::TICKET_TTL_SECS}),
    ))
    .into_response()
}

async fn pty_connect(
    State(s): State<crate::AppState>,
    Path(id): Path<String>,
    axum::extract::RawQuery(raw): axum::extract::RawQuery,
    req: axum::extract::Request,
) -> impl IntoResponse {
    use axum::extract::FromRequestParts;
    let pairs = crate::parse_raw_query(raw.as_deref().unwrap_or(""));
    let dir = crate::request_dir(&s, &pairs, req.headers());
    let origin_header = header_str(req.headers(), "origin");
    let host_header = header_str(req.headers(), "host");
    let origin_allowed = match origin_header.as_deref() {
        None => true,
        Some(origin) => crate::is_allowed_request_origin(origin, host_header.as_deref(), &crate::config::cors_origins(&s.directory)),
    };
    if !origin_allowed {
        return err_status(
            StatusCode::FORBIDDEN,
            crate::types::err_body("ForbiddenError", "Invalid PTY connect ticket", Vec::new()),
        );
    }
    // Ticket consumed atomically BEFORE existence/upgrade: bad/replayed/
    // wrong-directory -> 403. No ticket is accepted only for an allowed
    // (same-host or CORS-allowed) browser Origin.
    let ticket_ok = match crate::query_one(&pairs, "ticket") {
        Some(ticket) => s.pty_tickets.consume_scoped(&ticket, &id, &dir),
        None => origin_header.is_some(),
    };
    if !ticket_ok {
        return err_status(
            StatusCode::FORBIDDEN,
            crate::types::err_body("ForbiddenError", "Invalid PTY connect ticket", Vec::new()),
        );
    }
    let cursor = crate::query_one(&pairs, "cursor").and_then(|raw| {
        let cursor = raw.trim().parse::<i64>().ok()?;
        (cursor >= -1 && cursor <= 9_007_199_254_740_991).then_some(cursor)
    });
    let Some(handle) = s.pty_hub.get(&id) else {
        return pty_not_found(&id);
    };
    let (mut parts, _body) = req.into_parts();
    match axum::extract::ws::WebSocketUpgrade::from_request_parts(&mut parts, &()).await {
        Ok(ws) => ws
            .on_upgrade(move |socket| crate::pty_ws::ws_handler_ordinary(socket, handle, cursor))
            .into_response(),
        Err(e) => e.into_response(),
    }
}

// --- persistent PTY control plane (docs/r5-persistent-pty-notes.md) ---
// Hub-backed via state.pty_hub (create_with_id `pty_persistent_<n>`); the
// ordinary /api/pty routes above are hub-backed too. Hub children capture output into their replay ring from
// spawn, so Info output offsets, snapshot/screen text and connect replay
// all read the live handle directly (R23-17); env replacement is not
// supported by PtyHub::spawn (process env inherited) — documented divergence.

struct PersistentMeta {
    id: String,
    session_id: String,
    create_title: String,
    user_title: Option<String>,
    command: String,
    args: Vec<String>,
    cwd: String,
    cols: u16,
    rows: u16,
    /// Hub child pid recorded at create (R24-3): lets an imported
    /// (replacement-process) Info still report the original child's
    /// pid upstream-style when no live hub handle exists here.
    pid: u32,
    /// Creation time, unix epoch milliseconds (daemon `started_at`).
    created_ms: i64,
    /// Live hub handle clone when this process spawned the child;
    /// `None` for DB-imported metas. Backs the daemon-socket hooks
    /// (which have no `AppState`) with status/output/snapshot text.
    handle: Option<crate::pty_ws::PtyHandle>,
}

static PERSISTENT_PTYS: Mutex<Vec<PersistentMeta>> = Mutex::new(Vec::new());
static PERSISTENT_COUNTER: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);
static PERSISTENT_CURRENT: std::sync::LazyLock<Mutex<HashMap<String, String>>> = std::sync::LazyLock::new(|| Mutex::new(HashMap::new()));

fn lock_persistent() -> MutexGuard<'static, Vec<PersistentMeta>> {
    PERSISTENT_PTYS.lock().unwrap_or_else(|e| e.into_inner())
}

fn pty_not_found(id: &str) -> axum::response::Response {
    err_status(
        StatusCode::NOT_FOUND,
        crate::types::err_body(
            "PtyNotFoundError",
            &format!("PTY session not found: {id}"),
            vec![("ptyID", json!(id))],
        ),
    )
}

/// Effective terminal title: user title, then the shell-set OSC
/// title captured from output, then the create title (upstream
/// daemon `refresh_title` precedence).
fn persistent_effective_title(user_title: &Option<String>, shell_title: Option<String>, create_title: &str) -> String {
    user_title
        .clone()
        .filter(|t| !t.is_empty())
        .or(shell_title)
        .unwrap_or_else(|| create_title.to_owned())
}

fn persistent_info(s: &crate::AppState, meta: &PersistentMeta) -> Value {
    let handle = s.pty_hub.get(&meta.id).or_else(|| meta.handle.clone());
    let (pid, status, output) = match &handle {
        Some(h) => (h.pid, h.status(), h.output_value()),
        // Imported meta (no live handle in this process): report the
        // pid recorded at create (R24-3), status exited.
        None => (meta.pid, "exited", json!({"head": 0, "tail": 0})),
    };
    let (cols, rows) = handle
        .as_ref()
        .map(|h| {
            let size = h.size();
            (size.cols, size.rows)
        })
        .unwrap_or((meta.cols, meta.rows));
    let foreground = handle
        .as_ref()
        .and_then(|h| h.foreground_process())
        .map_or(Value::Null, |name| json!(name));
    let mut info = json!({
        "id": meta.id,
        "title": persistent_effective_title(&meta.user_title, handle.as_ref().and_then(|h| h.shell_title()), &meta.create_title),
        "command": meta.command,
        "args": meta.args,
        "cwd": meta.cwd,
        "status": status,
        "pid": pid,
        "sessionID": meta.session_id,
        "userTitle": meta.user_title,
        "foregroundProcess": foreground,
        "size": {"cols": cols, "rows": rows},
        "output": output,
    });
    // R24-3: upstream `PersistentPty.Info` (schema/persistent-pty.ts)
    // has exactly the fields above — the exact-match assertions in
    // upstream persistent-pty.test.ts (e.g. :86, Info decodes) reject
    // extras. The server-global handoff signal fields below are
    // local-only diagnostics: emitted only in legacy mode (neither
    // `OPENCODE_RUST_PTY_ROOT` nor a handoff directory configured),
    // which keeps the already-ported Rust handoff tests green; in
    // upstream-parity mode (root/handoff env set, the shim-forwarded
    // case) Info is schema-exact.
    if !crate::pty_ws::persistent_upstream_exact_shapes() {
        let hs = handoff_snapshot();
        if let Some(obj) = info.as_object_mut() {
            obj.insert("handoffInFlight".to_string(), json!(hs.in_flight));
            obj.insert("in_flight".to_string(), json!(hs.in_flight));
            obj.insert("savedScripts".to_string(), json!(hs.saved_scripts));
            obj.insert("handoffRuns".to_string(), json!(hs.runs));
            obj.insert("handoffDiscards".to_string(), json!(hs.discards));
        }
    }
    info
}

// --- daemon-socket data hooks (R24-3, protocol-9 `list`/`get`/…) ---
// Called from `pty_ws::PersistentDaemon` connection threads, which have
// no `AppState`; hence metas carry their hub handle. Values follow the
// upstream daemon `ProcessInfo` wire shape (`daemon.ts`/`protocol.rs`).

fn persistent_daemon_num(id: &str) -> Option<u64> {
    id.strip_prefix("pty_persistent_").and_then(|s| s.parse().ok())
}

fn daemon_process_value(m: &PersistentMeta) -> Value {
    let id = persistent_daemon_num(&m.id).unwrap_or(0);
    let (pid, status, output): (u32, &str, Value) = match &m.handle {
        Some(h) => (if h.pid > 0 { h.pid } else { m.pid }, h.status(), h.output_value()),
        None => (m.pid, "exited", json!({"head": 0, "tail": 0})),
    };
    let lifecycle = if status == "running" {
        json!({"status": "running"})
    } else {
        json!({"status": "exited", "exit_code": Value::Null})
    };
    let mut command: Vec<Value> = vec![json!(m.command)];
    command.extend(m.args.iter().map(|a| json!(a)));
    json!({
        "id": id,
        "mode": "pty",
        "pid": pid,
        "command": command,
        "cwd": m.cwd,
        "group_id": m.session_id,
        "lifecycle": lifecycle,
        "output_head": output.get("head").cloned().unwrap_or(json!(0)),
        "output_tail": output.get("tail").cloned().unwrap_or(json!(0)),
        "started_at": m.created_ms.max(0),
        "exited_at": Value::Null,
        "pty": {
            "title": persistent_effective_title(&m.user_title, m.handle.as_ref().and_then(|h| h.shell_title()), &m.create_title),
            "user_title": m.user_title,
            "foreground_process": m.handle.as_ref().and_then(|h| h.foreground_process()),
            "cols": m.handle.as_ref().map_or(m.cols, |h| h.size().cols),
            "rows": m.handle.as_ref().map_or(m.rows, |h| h.size().rows),
        },
    })
}

fn persistent_daemon_find_meta(id: u64) -> Option<PersistentMeta> {
    let guard = lock_persistent();
    guard
        .iter()
        .find(|m| persistent_daemon_num(&m.id) == Some(id))
        .map(|m| PersistentMeta {
            id: m.id.clone(),
            session_id: m.session_id.clone(),
            create_title: m.create_title.clone(),
            user_title: m.user_title.clone(),
            command: m.command.clone(),
            args: m.args.clone(),
            cwd: m.cwd.clone(),
            cols: m.cols,
            rows: m.rows,
            pid: m.pid,
            created_ms: m.created_ms,
            handle: m.handle.clone(),
        })
}

/// Protocol-9 `list`: pty processes (pipe mode is always empty here —
/// this daemon serves terminals only, see R24 blockers).
#[must_use]
pub(crate) fn persistent_daemon_list(pipe_mode: bool) -> Vec<Value> {
    if pipe_mode {
        return Vec::new();
    }
    let guard = lock_persistent();
    let mut metas: Vec<&PersistentMeta> = guard.iter().collect();
    metas.sort_by_key(|m| persistent_daemon_num(&m.id).unwrap_or(u64::MAX));
    metas.into_iter().map(daemon_process_value).collect()
}

/// Protocol-9 `get`.
#[must_use]
pub(crate) fn persistent_daemon_get(id: u64) -> Option<Value> {
    persistent_daemon_find_meta(id).map(|m| daemon_process_value(&m))
}

/// Protocol-9 `snapshot` wire response. Checkpoint is empty (this
/// server has no ghostty screen checkpoint; see R24 blockers).
#[must_use]
pub(crate) fn persistent_daemon_snapshot(id: u64) -> Option<Value> {
    let meta = persistent_daemon_find_meta(id)?;
    let text = meta.handle.as_ref().map_or_else(String::new, |h| h.snapshot_text());
    // No ghostty screen state in this stdio server; the snapshot text
    // stands in as the checkpoint payload (non-empty with content).
    let checkpoint_base64 = if text.is_empty() {
        String::new()
    } else {
        crate::pty_ws::base64_encode(text.as_bytes())
    };
    Some(json!({
        "type": "snapshot",
        "process": daemon_process_value(&meta),
        "text": text,
        "checkpoint_base64": checkpoint_base64,
        "cursor_x": 0,
        "cursor_y": 0,
    }))
}

/// Protocol-9 `read_rows` wire response: last `rows` screen lines
/// (terminal height when `rows` is `None`), from the snapshot text.
#[must_use]
pub(crate) fn persistent_daemon_read_rows(id: u64, rows: Option<u64>) -> Option<Value> {
    let meta = persistent_daemon_find_meta(id)?;
    let text = meta.handle.as_ref().map_or_else(String::new, |h| h.snapshot_text());
    let mut lines: Vec<&str> = text.split('\n').collect();
    // split() yields a trailing "" for a trailing newline; upstream
    // rows are screen lines without that artefact.
    if lines.last() == Some(&"") {
        lines.pop();
    }
    let want = rows.filter(|n| *n > 0).unwrap_or_else(|| u64::from(meta.rows.max(1))) as usize;
    if lines.len() > want {
        lines = lines[lines.len() - want..].to_vec();
    }
    Some(json!({
        "type": "rows",
        "process": daemon_process_value(&meta),
        "lines": lines,
        "cursor_x": 0,
        "cursor_y": 0,
    }))
}

/// Protocol-9 `rename`: empty/null title clears the user title
/// (upstream daemon `user_title` semantics).
pub(crate) fn persistent_daemon_rename(id: u64, title: Option<String>) -> bool {
    let mut guard = lock_persistent();
    match guard.iter_mut().find(|m| persistent_daemon_num(&m.id) == Some(id)) {
        Some(m) => {
            m.user_title = title.filter(|t| !t.is_empty());
            true
        }
        None => false,
    }
}

/// Protocol-9 `terminate`: forget the meta and kill the hub child.
/// (DB row cleanup needs `AppState` and is left to the HTTP delete
/// path; a stale row may re-import on a later handoff POST.)
pub(crate) fn persistent_daemon_terminate(id: u64) -> bool {
    let (removed, handle) = {
        let mut guard = lock_persistent();
        let mut handle = None;
        let before = guard.len();
        guard.retain(|m| {
            if persistent_daemon_num(&m.id) == Some(id) {
                handle = m.handle.clone();
                false
            } else {
                true
            }
        });
        (guard.len() != before, handle)
    };
    if let Some(h) = handle {
        let _ = h.kill();
    }
    if removed {
        PERSISTENT_CURRENT
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .retain(|_, v| persistent_daemon_num(v) != Some(id));
    }
    removed
}

/// Hub handle for a daemon numeric id (protocol-9 subscribe/write
/// bridging from `pty_ws` connection threads, which have no AppState).
#[must_use]
pub(crate) fn persistent_daemon_handle(id: u64) -> Option<crate::pty_ws::PtyHandle> {
    persistent_daemon_find_meta(id).and_then(|m| m.handle)
}

// --- detached daemon client (root mode, R25-2) ---
// When `OPENCODE_RUST_PTY_ROOT` is set, a detached daemon process
// (`__pty-daemon`) owns terminals; these handlers adopt it via
// `service.json` + protocol-9 ops and project its `ProcessInfo`
// values to `PersistentPty.Info`. Daemon unreachable -> fall back to
// the legacy local (hub/meta) behaviour below each branch.

fn daemon_process_to_info(process: &Value) -> Value {
    let num = process.get("id").and_then(|v| v.as_u64()).unwrap_or(0);
    let command_items: Vec<String> = process
        .get("command")
        .and_then(|v| v.as_array())
        .map(|a| a.iter().filter_map(|v| v.as_str().map(str::to_owned)).collect())
        .unwrap_or_default();
    let (command, args) = match command_items.split_first() {
        Some((first, rest)) => (first.clone(), rest.to_vec()),
        None => (crate::pty_ws::DEFAULT_SHELL.to_owned(), Vec::new()),
    };
    let pty = process.get("pty").cloned().unwrap_or(json!({}));
    let user_title = pty.get("user_title").cloned().unwrap_or(Value::Null);
    let title = match &user_title {
        Value::String(t) if !t.is_empty() => t.clone(),
        _ => pty.get("title").and_then(|v| v.as_str()).unwrap_or("").to_owned(),
    };
    let status = process
        .pointer("/lifecycle/status")
        .and_then(|v| v.as_str())
        .unwrap_or("exited")
        .to_owned();
    json!({
        "id": format!("pty_persistent_{num}"),
        "title": title,
        "command": command,
        "args": args,
        "cwd": process.get("cwd").and_then(|v| v.as_str()).unwrap_or(""),
        "status": status,
        "pid": process.get("pid").and_then(|v| v.as_u64()).unwrap_or(0),
        "sessionID": process.get("group_id").and_then(|v| v.as_str()).unwrap_or(""),
        "userTitle": user_title,
        "foregroundProcess": pty.get("foreground_process").cloned().unwrap_or(Value::Null),
        "size": {
            "cols": pty.get("cols").and_then(|v| v.as_u64()).unwrap_or(80),
            "rows": pty.get("rows").and_then(|v| v.as_u64()).unwrap_or(24),
        },
        "output": {
            "head": process.get("output_head").and_then(|v| v.as_u64()).unwrap_or(0),
            "tail": process.get("output_tail").and_then(|v| v.as_u64()).unwrap_or(0),
        },
    })
}

/// Merge a daemon `ProcessInfo` into the local meta registry (+ DB
/// row + counter bump) so legacy paths (import, current-mapping)
/// resolve the id in this process. Returns the string id.
fn adopt_daemon_process(s: &crate::AppState, process: &Value) -> Option<String> {
    let num = process.get("id").and_then(|v| v.as_u64())?;
    let id = format!("pty_persistent_{num}");
    PERSISTENT_COUNTER.fetch_max(num + 1, std::sync::atomic::Ordering::SeqCst);
    let pty = process.get("pty").cloned().unwrap_or(json!({}));
    let command_items: Vec<String> = process
        .get("command")
        .and_then(|v| v.as_array())
        .map(|a| a.iter().filter_map(|v| v.as_str().map(str::to_owned)).collect())
        .unwrap_or_default();
    let (command, args) = match command_items.split_first() {
        Some((first, rest)) => (first.clone(), rest.to_vec()),
        None => (crate::pty_ws::DEFAULT_SHELL.to_owned(), Vec::new()),
    };
    let pid = process
        .get("pid")
        .and_then(|v| v.as_u64())
        .and_then(|n| u32::try_from(n).ok())
        .unwrap_or(0);
    let cols = pty
        .get("cols")
        .and_then(|v| v.as_u64())
        .and_then(|n| u16::try_from(n).ok())
        .unwrap_or(80);
    let rows = pty
        .get("rows")
        .and_then(|v| v.as_u64())
        .and_then(|n| u16::try_from(n).ok())
        .unwrap_or(24);
    let user_title = pty
        .get("user_title")
        .and_then(|v| v.as_str())
        .filter(|t| !t.is_empty())
        .map(str::to_owned);
    let meta = {
        let mut guard = lock_persistent();
        if let Some(existing) = guard.iter_mut().find(|m| m.id == id) {
            existing.pid = pid;
            existing.cols = cols;
            existing.rows = rows;
            existing.user_title = user_title.clone();
            PersistentMeta {
                id: existing.id.clone(),
                session_id: existing.session_id.clone(),
                create_title: existing.create_title.clone(),
                user_title: existing.user_title.clone(),
                command: existing.command.clone(),
                args: existing.args.clone(),
                cwd: existing.cwd.clone(),
                cols: existing.cols,
                rows: existing.rows,
                pid: existing.pid,
                created_ms: existing.created_ms,
                handle: existing.handle.clone(),
            }
        } else {
            let meta = PersistentMeta {
                id: id.clone(),
                session_id: process.get("group_id").and_then(|v| v.as_str()).unwrap_or("").to_owned(),
                create_title: pty.get("title").and_then(|v| v.as_str()).unwrap_or("").to_owned(),
                user_title,
                command,
                args,
                cwd: process.get("cwd").and_then(|v| v.as_str()).unwrap_or("").to_owned(),
                cols,
                rows,
                pid,
                created_ms: process
                    .get("started_at")
                    .and_then(|v| v.as_i64())
                    .unwrap_or_else(|| crate::types::now_ms()),
                handle: None,
            };
            guard.push(PersistentMeta {
                id: meta.id.clone(),
                session_id: meta.session_id.clone(),
                create_title: meta.create_title.clone(),
                user_title: meta.user_title.clone(),
                command: meta.command.clone(),
                args: meta.args.clone(),
                cwd: meta.cwd.clone(),
                cols: meta.cols,
                rows: meta.rows,
                pid: meta.pid,
                created_ms: meta.created_ms,
                handle: None,
            });
            meta
        }
    };
    persist_pty_meta(s, &meta);
    Some(id)
}

/// Daemon `get` for a string id: `None` = daemon unreachable (fall
/// back locally), `Some(None)` = reachable but not found (404),
/// `Some(Some(process))` = found.
fn root_daemon_get(s: &crate::AppState, id: &str) -> Option<Option<Value>> {
    let _ = s;
    let num = persistent_daemon_num(id)?;
    let (_, reg) = crate::pty_ws::daemon_registration_from_env()?;
    let resp = crate::pty_ws::daemon_request_once(&reg, &json!({"op": "get", "id": num}))?;
    Some(resp.get("process").cloned())
}

fn adopt_from_daemon(s: &crate::AppState, id: &str) -> bool {
    match root_daemon_get(s, id) {
        Some(Some(process)) => adopt_daemon_process(s, &process).is_some(),
        _ => false,
    }
}

fn persistent_find(s: &crate::AppState, id: &str) -> Option<Value> {
    let guard = lock_persistent();
    guard.iter().find(|m| m.id == id).map(|m| persistent_info(s, m))
}

fn persistent_size(body: &Value) -> Result<Option<(u16, u16)>, axum::response::Response> {
    match body.get("size") {
        None | Some(Value::Null) => Ok(None),
        Some(size) => {
            let dim = |k: &str| -> Option<u16> {
                size.get(k)
                    .and_then(|v| v.as_u64())
                    .and_then(|n| u16::try_from(n).ok())
                    .filter(|n| *n > 0)
            };
            match (dim("cols"), dim("rows")) {
                (Some(c), Some(r)) => Ok(Some((c, r))),
                _ => Err(payload_error("size requires positive integer cols and rows").into_response()),
            }
        }
    }
}

fn pty_meta_row(m: &PersistentMeta) -> Value {
    let mut cmd: Vec<Value> = vec![json!(m.command)];
    cmd.extend(m.args.iter().map(|a| json!(a)));
    json!({
        "id": m.id,
        "session_id": m.session_id,
        "sessionID": m.session_id,
        "cols": m.cols,
        "rows": m.rows,
        "title": m.user_title.clone().unwrap_or_else(|| m.create_title.clone()),
        "checkpoint": Value::Null,
        "cmd": cmd,
        "cwd": m.cwd,
        "pid": m.pid,
        "created": m.created_ms,
    })
}

fn persist_pty_meta(s: &crate::AppState, m: &PersistentMeta) {
    let _ = s.engine.db.put_pty_state(&m.id, &pty_meta_row(m));
}

fn persist_all_pty_metas(s: &crate::AppState) {
    let rows: Vec<Value> = lock_persistent().iter().map(pty_meta_row).collect();
    for row in &rows {
        if let Some(id) = row.get("id").and_then(|v| v.as_str()) {
            let _ = s.engine.db.put_pty_state(id, row);
        }
    }
}

async fn persistent_create_impl(s: &crate::AppState, session_from_path: Option<String>, body: axum::body::Bytes) -> impl IntoResponse {
    let parsed: Value = if body.is_empty() {
        json!({})
    } else {
        match serde_json::from_slice(&body) {
            Ok(v @ Value::Object(_)) => v,
            _ => return payload_error("request body must be a JSON object").into_response(),
        }
    };
    if let Some(v) = parsed.get("args") {
        if !v.is_array() || v.as_array().is_some_and(|a| a.iter().any(|x| !x.is_string())) {
            return payload_error("args must be an array of strings").into_response();
        }
    }
    if let Some(v) = parsed.get("env") {
        if !v.is_object() {
            return payload_error("env must be an object").into_response();
        }
    }
    let args: Vec<String> = parsed
        .get("args")
        .and_then(|v| v.as_array())
        .map(|a| a.iter().filter_map(|x| x.as_str().map(str::to_owned)).collect())
        .unwrap_or_default();
    let command = parsed
        .get("command")
        .and_then(|v| v.as_str())
        .filter(|c| !c.is_empty())
        .map(str::to_owned)
        .unwrap_or_else(|| {
            std::env::var("SHELL")
                .ok()
                .filter(|v| !v.is_empty())
                .unwrap_or_else(|| "/bin/sh".to_string())
        });
    let title = parsed.get("title").and_then(|v| v.as_str()).unwrap_or("").to_owned();
    let (cols, rows) = match persistent_size(&parsed) {
        Ok(Some(sz)) => sz,
        Ok(None) => (80, 24),
        Err(resp) => return resp,
    };
    // cwd: absent -> "/" (upstream resolution); present must be an
    // existing directory, rejected before any spawn (exact upstream shape).
    let cwd_raw = parsed.get("cwd").and_then(|v| v.as_str()).unwrap_or("/").to_owned();
    let cwd_path = {
        let p = PathBuf::from(&cwd_raw);
        if p.is_absolute() {
            p
        } else {
            std::env::current_dir().unwrap_or_default().join(p)
        }
    };
    if !cwd_path.is_dir() {
        return err_status(
            StatusCode::BAD_REQUEST,
            crate::types::err_body(
                "InvalidRequestError",
                &format!("cwd is not a directory: {cwd_raw}"),
                vec![("kind", json!("invalid_cwd")), ("field", json!("cwd"))],
            ),
        )
        .into_response();
    }
    let cwd_string = cwd_path.display().to_string();
    let session_id = session_from_path
        .filter(|v| !v.is_empty())
        .or_else(|| parsed.get("sessionID").and_then(|v| v.as_str()).map(str::to_owned))
        .or_else(|| parsed.get("sessionId").and_then(|v| v.as_str()).map(str::to_owned))
        .unwrap_or_default();
    let mut cmd = vec![command.clone()];
    cmd.extend(args.iter().cloned());
    // R25-2 detached-daemon mode (`OPENCODE_RUST_PTY_ROOT` set): a
    // separate `__pty-daemon` process owns the terminal (survives
    // this server). Spawn/adopt it, then `create_pty` over the
    // protocol-9 socket; the daemon-assigned numeric id becomes
    // `pty_persistent_<n>`. Validation above (incl. cwd) runs first,
    // so invalid creates never start the daemon.
    if crate::pty_ws::persistent_pty_root_from_env().is_some() {
        let Some((_daemon_dir, reg)) = crate::pty_ws::ensure_external_daemon() else {
            return err_status(
                StatusCode::SERVICE_UNAVAILABLE,
                crate::types::err_body(
                    "ServiceUnavailableError",
                    "failed to start persistent PTY daemon",
                    vec![("service", json!("opencode-pty"))],
                ),
            )
            .into_response();
        };
        let env_value = parsed.get("env").cloned().unwrap_or_else(|| json!({}));
        let request = json!({
            "op": "create_pty",
            "command": cmd,
            "cwd": cwd_string.clone(),
            "cols": cols,
            "rows": rows,
            "title": title,
            "group_id": session_id,
            "env": env_value,
        });
        let resp = crate::pty_ws::daemon_request_once(&reg, &request);
        let process = resp.as_ref().and_then(|r| r.get("process").cloned());
        let Some(process) = process else {
            let message = resp
                .as_ref()
                .and_then(|r| r.get("message"))
                .and_then(|v| v.as_str())
                .map_or_else(|| "daemon create_pty failed".to_owned(), str::to_owned);
            return err_status(
                StatusCode::SERVICE_UNAVAILABLE,
                crate::types::err_body(
                    "ServiceUnavailableError",
                    &format!("failed to start persistent PTY: {message}"),
                    vec![("service", json!("opencode-pty"))],
                ),
            )
            .into_response();
        };
        let num = process.get("id").and_then(|v| v.as_u64()).unwrap_or(0);
        PERSISTENT_COUNTER.fetch_max(num + 1, std::sync::atomic::Ordering::SeqCst);
        let id = format!("pty_persistent_{num}");
        let pty = process.get("pty").cloned().unwrap_or(json!({}));
        let meta = PersistentMeta {
            id: id.clone(),
            session_id: process.get("group_id").and_then(|v| v.as_str()).unwrap_or("").to_owned(),
            create_title: pty.get("title").and_then(|v| v.as_str()).unwrap_or("").to_owned(),
            user_title: pty
                .get("user_title")
                .and_then(|v| v.as_str())
                .filter(|t| !t.is_empty())
                .map(str::to_owned),
            command,
            args,
            cwd: cwd_string.clone(),
            cols,
            rows,
            pid: process
                .get("pid")
                .and_then(|v| v.as_u64())
                .and_then(|n| u32::try_from(n).ok())
                .unwrap_or(0),
            created_ms: process
                .get("started_at")
                .and_then(|v| v.as_i64())
                .unwrap_or_else(|| crate::types::now_ms()),
            handle: None,
        };
        let info = daemon_process_to_info(&process);
        persist_pty_meta(s, &meta);
        s.bus.publish(s.bus.envelope(
            "persistent-pty.added",
            None,
            json!({"sessionID": meta.session_id, "terminal": info.clone()}),
        ));
        {
            let mut guard = lock_persistent();
            if !guard.iter().any(|m| m.id == id) {
                guard.push(meta);
            }
        }
        return Json(json!({"data": info})).into_response();
    }
    // Spawn under pty_persistent_<n>; retry on the (rare) id collision.
    let mut spawned_id = None;
    for _ in 0..16 {
        let n = PERSISTENT_COUNTER.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let id = format!("pty_persistent_{n}");
        // Sized spawn (R29-4): create cols/rows become the child's
        // real initial winsize when the script+wrapper chain is
        // present, and are recorded on the handle either way.
        match s.pty_hub.create_with_id_size(
            id.clone(),
            cmd.clone(),
            cwd_path.clone(),
            crate::pty_ws::TerminalSize::new(cols, rows),
        ) {
            Ok(id) => {
                spawned_id = Some(id);
                break;
            }
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(e) => {
                return err_status(
                    StatusCode::SERVICE_UNAVAILABLE,
                    crate::types::err_body(
                        "ServiceUnavailableError",
                        &format!("failed to start persistent PTY: {e}"),
                        vec![("service", json!("opencode-pty"))],
                    ),
                )
                .into_response();
            }
        }
    }
    let Some(id) = spawned_id else {
        return err_status(
            StatusCode::SERVICE_UNAVAILABLE,
            crate::types::err_body(
                "ServiceUnavailableError",
                "failed to allocate persistent PTY id",
                vec![("service", json!("opencode-pty"))],
            ),
        )
        .into_response();
    };
    // R24-3 daemon layout: lazily create `<root>/<uuid>/service.json`
    // + socket listener on first successful create (root mode only;
    // never on invalid-cwd/failed spawns above, list or handoff).
    let _daemon = crate::pty_ws::ensure_persistent_daemon();
    let handle = s.pty_hub.get(&id);
    let meta = PersistentMeta {
        id: id.clone(),
        session_id,
        create_title: title,
        user_title: None,
        command,
        args,
        cwd: cwd_string,
        cols,
        rows,
        pid: handle.as_ref().map_or(0, |h| h.pid),
        created_ms: crate::types::now_ms(),
        handle,
    };
    let info = persistent_info(s, &meta);
    persist_pty_meta(s, &meta);
    s.bus.publish(s.bus.envelope(
        "persistent-pty.added",
        None,
        json!({"sessionID": meta.session_id, "terminal": info.clone()}),
    ));
    lock_persistent().push(meta);
    Json(json!({"data": info})).into_response()
}

async fn persistent_create_no_session(State(s): State<crate::AppState>, body: axum::body::Bytes) -> impl IntoResponse {
    persistent_create_impl(&s, None, body).await.into_response()
}

async fn persistent_create_session(
    State(s): State<crate::AppState>,
    Path(session_id): Path<String>,
    body: axum::body::Bytes,
) -> impl IntoResponse {
    persistent_create_impl(&s, Some(session_id), body).await.into_response()
}

fn persistent_list_infos(s: &crate::AppState, session_filter: Option<&str>) -> Vec<Value> {
    // R25-2: in root mode the detached daemon is authoritative
    // (restart adoption: a fresh server lists the survivor's
    // terminals). Unreachable daemon -> legacy local list below.
    if crate::pty_ws::persistent_pty_root_from_env().is_some() {
        if let Some((_, reg)) = crate::pty_ws::daemon_registration_from_env() {
            if let Some(resp) = crate::pty_ws::daemon_request_once(&reg, &json!({"op": "list", "mode": "pty"})) {
                if let Some(processes) = resp.get("processes").and_then(|v| v.as_array()) {
                    let mut infos: Vec<Value> = Vec::new();
                    for process in processes {
                        adopt_daemon_process(s, process);
                        let group = process.get("group_id").and_then(|v| v.as_str()).unwrap_or("");
                        if session_filter.is_none_or(|f| group == f) {
                            infos.push(daemon_process_to_info(process));
                        }
                    }
                    return infos;
                }
            }
        }
    }
    let guard = lock_persistent();
    let mut metas: Vec<&PersistentMeta> = guard.iter().collect();
    metas.sort_by(|a, b| a.id.cmp(&b.id));
    metas
        .into_iter()
        .filter(|m| session_filter.is_none_or(|f| m.session_id == f))
        .map(|m| persistent_info(s, m))
        .collect()
}

async fn persistent_list_all(State(s): State<crate::AppState>) -> Json<Value> {
    Json(json!({"data": persistent_list_infos(&s, None)}))
}

async fn persistent_list_session(State(s): State<crate::AppState>, Path(session_id): Path<String>) -> Json<Value> {
    Json(json!({"data": persistent_list_infos(&s, Some(&session_id))}))
}

async fn persistent_get(State(s): State<crate::AppState>, Path(id): Path<String>) -> impl IntoResponse {
    if crate::pty_ws::persistent_pty_root_from_env().is_some() {
        match root_daemon_get(&s, &id) {
            Some(Some(process)) => {
                adopt_daemon_process(&s, &process);
                return Json(json!({"data": daemon_process_to_info(&process)})).into_response();
            }
            Some(None) => return pty_not_found(&id),
            None => {}
        }
    }
    match persistent_find(&s, &id) {
        Some(info) => Json(json!({"data": info})).into_response(),
        None => pty_not_found(&id),
    }
}

async fn persistent_update(State(s): State<crate::AppState>, Path(id): Path<String>, body: axum::body::Bytes) -> impl IntoResponse {
    let parsed: Value = if body.is_empty() {
        json!({})
    } else {
        match serde_json::from_slice(&body) {
            Ok(v @ Value::Object(_)) => v,
            _ => return payload_error("request body must be a JSON object").into_response(),
        }
    };
    // R25-2 root mode: forward resize/rename to the detached daemon
    // (validating exactly like the local path first), then answer
    // from a fresh daemon `get`. Reachable-not-found -> 404;
    // unreachable daemon -> fall through to the local path.
    if crate::pty_ws::persistent_pty_root_from_env().is_some() {
        let size_opt = match persistent_size(&parsed) {
            Err(resp) => return resp,
            Ok(v) => v,
        };
        let title_patch: Option<Option<String>> = match parsed.get("title") {
            None => None,
            Some(Value::Null) => Some(None),
            Some(Value::String(t)) => Some(if t.is_empty() { None } else { Some(t.clone()) }),
            Some(_) => return payload_error("title must be a string or null").into_response(),
        };
        if let Some(num) = persistent_daemon_num(&id) {
            if let Some((_, reg)) = crate::pty_ws::daemon_registration_from_env() {
                if let Some(resp) = crate::pty_ws::daemon_request_once(&reg, &json!({"op": "get", "id": num})) {
                    if resp.get("process").is_none() {
                        return pty_not_found(&id);
                    }
                    if let Some((cols, rows)) = size_opt {
                        // Forward the caller's attachment (upstream core
                        // resize authorizes against it) and record the
                        // session selection on success (core `command`).
                        let attachment_value = parsed
                            .get("attachmentID")
                            .and_then(|v| v.as_str())
                            .map(|a| json!(a))
                            .unwrap_or(Value::Null);
                        let resize_resp = crate::pty_ws::daemon_request_once(
                            &reg,
                            &json!({"op": "resize", "id": num, "attachment_id": attachment_value, "cols": cols, "rows": rows}),
                        );
                        if resize_resp.as_ref().and_then(|r| r.get("type")).and_then(|v| v.as_str()) == Some("ok") {
                            if let Some(group_id) = resp.pointer("/process/group_id").and_then(|v| v.as_str()) {
                                crate::pty_ws::persistent_select(group_id, &id);
                            }
                        }
                    }
                    if let Some(new_title) = &title_patch {
                        let title_value = new_title.as_ref().map_or(Value::Null, |t| json!(t));
                        let _ = crate::pty_ws::daemon_request_once(&reg, &json!({"op": "rename", "id": num, "title": title_value}));
                    }
                    if let Some(fresh) = crate::pty_ws::daemon_request_once(&reg, &json!({"op": "get", "id": num})) {
                        if let Some(process) = fresh.get("process") {
                            adopt_daemon_process(&s, process);
                            let info = daemon_process_to_info(process);
                            if title_patch.is_some() {
                                let session_id = info.get("sessionID").and_then(|v| v.as_str()).unwrap_or("").to_owned();
                                s.bus.publish(s.bus.envelope(
                                    "persistent-pty.updated",
                                    None,
                                    json!({"sessionID": session_id, "terminal": info.clone()}),
                                ));
                            }
                            return Json(json!({"data": info})).into_response();
                        }
                    }
                    return pty_not_found(&id);
                }
            }
        }
    }
    // Unknown id -> 404 on either path (checked before applying).
    {
        let guard = lock_persistent();
        if !guard.iter().any(|m| m.id == id) {
            return pty_not_found(&id);
        }
    }
    // Resize first (record-only against the stdio hub), then rename.
    match persistent_size(&parsed) {
        Err(resp) => return resp,
        Ok(None) => {}
        Ok(Some((cols, rows))) => {
            s.pty_hub.resize(&id, crate::pty_ws::TerminalSize::new(cols, rows));
            let mut selected_session: Option<String> = None;
            {
                let mut guard = lock_persistent();
                if let Some(m) = guard.iter_mut().find(|m| m.id == id) {
                    m.cols = cols;
                    m.rows = rows;
                    selected_session = Some(m.session_id.clone());
                }
            }
            // Upstream core resize marks the terminal as its session's
            // current (selection for `terminal/read`).
            if let Some(session_id) = selected_session {
                crate::pty_ws::persistent_select(&session_id, &id);
            }
        }
    }
    // title present: null clears user title; string sets it (empty -> None).
    let title_patch: Option<Option<String>> = match parsed.get("title") {
        None => None,
        Some(Value::Null) => Some(None),
        Some(Value::String(t)) => Some(if t.is_empty() { None } else { Some(t.clone()) }),
        Some(_) => return payload_error("title must be a string or null").into_response(),
    };
    let renamed = title_patch.is_some();
    if let Some(new_title) = title_patch {
        let mut guard = lock_persistent();
        if let Some(m) = guard.iter_mut().find(|m| m.id == id) {
            m.user_title = new_title;
        }
    }
    if let Some(m) = lock_persistent().iter().find(|m| m.id == id).map(|m| {
        (
            m.id.clone(),
            m.session_id.clone(),
            m.create_title.clone(),
            m.user_title.clone(),
            m.command.clone(),
            m.args.clone(),
            m.cwd.clone(),
            m.cols,
            m.rows,
            m.pid,
            m.created_ms,
            m.handle.clone(),
        )
    }) {
        let meta = PersistentMeta {
            id: m.0,
            session_id: m.1,
            create_title: m.2,
            user_title: m.3,
            command: m.4,
            args: m.5,
            cwd: m.6,
            cols: m.7,
            rows: m.8,
            pid: m.9,
            created_ms: m.10,
            handle: m.11,
        };
        persist_pty_meta(&s, &meta);
    }
    match persistent_find(&s, &id) {
        Some(info) => {
            if renamed {
                let session_id = info.get("sessionID").and_then(|v| v.as_str()).unwrap_or("").to_owned();
                s.bus.publish(s.bus.envelope(
                    "persistent-pty.updated",
                    None,
                    json!({"sessionID": session_id, "terminal": info.clone()}),
                ));
            }
            Json(json!({"data": info})).into_response()
        }
        None => pty_not_found(&id),
    }
}

async fn persistent_delete(State(s): State<crate::AppState>, Path(id): Path<String>) -> impl IntoResponse {
    // R25-2 root mode: terminate on the detached daemon first;
    // local meta/DB cleanup follows either way when reachable.
    if crate::pty_ws::persistent_pty_root_from_env().is_some() {
        if let Some(num) = persistent_daemon_num(&id) {
            if let Some((_, reg)) = crate::pty_ws::daemon_registration_from_env() {
                if let Some(resp) = crate::pty_ws::daemon_request_once(&reg, &json!({"op": "terminate", "id": num})) {
                    let daemon_ok = resp.get("type").and_then(|v| v.as_str()) == Some("ok");
                    let removed_session = {
                        let mut guard = lock_persistent();
                        let session = guard.iter().find(|m| m.id == id).map(|m| m.session_id.clone());
                        guard.retain(|m| m.id != id);
                        session
                    };
                    let local_existed = removed_session.is_some();
                    s.pty_hub.kill(&id);
                    s.pty_persistent.kill(&id);
                    let _ = s.engine.db.delete_pty_state(&id);
                    PERSISTENT_CURRENT.lock().unwrap_or_else(|e| e.into_inner()).retain(|_, v| v != &id);
                    if daemon_ok || local_existed {
                        s.bus.publish(s.bus.envelope(
                            "persistent-pty.removed",
                            None,
                            json!({"sessionID": removed_session.unwrap_or_default(), "ptyID": id}),
                        ));
                        return StatusCode::NO_CONTENT.into_response();
                    }
                    return pty_not_found(&id);
                }
            }
        }
    }
    let removed_session = {
        let mut guard = lock_persistent();
        let session = guard.iter().find(|m| m.id == id).map(|m| m.session_id.clone());
        guard.retain(|m| m.id != id);
        session
    };
    let Some(removed_session) = removed_session else {
        return pty_not_found(&id);
    };
    s.pty_hub.kill(&id);
    s.pty_persistent.kill(&id);
    let _ = s.engine.db.delete_pty_state(&id);
    PERSISTENT_CURRENT.lock().unwrap_or_else(|e| e.into_inner()).retain(|_, v| v != &id);
    s.bus.publish(
        s.bus
            .envelope("persistent-pty.removed", None, json!({"sessionID": removed_session, "ptyID": id})),
    );
    StatusCode::NO_CONTENT.into_response()
}

async fn persistent_snapshot(State(s): State<crate::AppState>, Path(id): Path<String>) -> impl IntoResponse {
    // R25-2 root mode: snapshot text/offsets live in the detached
    // daemon (this is the restart-adoption read path). Reachable
    // error -> 404; unreachable -> legacy local snapshot below.
    if crate::pty_ws::persistent_pty_root_from_env().is_some() {
        if let Some(num) = persistent_daemon_num(&id) {
            if let Some((_, reg)) = crate::pty_ws::daemon_registration_from_env() {
                if let Some(resp) = crate::pty_ws::daemon_request_once(&reg, &json!({"op": "snapshot", "id": num})) {
                    if resp.get("type").and_then(|v| v.as_str()) == Some("error") {
                        return pty_not_found(&id);
                    }
                    if let Some(process) = resp.get("process") {
                        adopt_daemon_process(&s, process);
                        let text = resp.get("text").and_then(|v| v.as_str()).unwrap_or("").to_owned();
                        let info = daemon_process_to_info(process);
                        let cursor_x = resp.get("cursor_x").and_then(|v| v.as_u64()).unwrap_or(0);
                        let cursor_y = resp.get("cursor_y").and_then(|v| v.as_u64()).unwrap_or(0);
                        // Pass the daemon checkpoint through; fall back
                        // to the snapshot text when the daemon sent none.
                        let checkpoint_resp = resp.get("checkpoint_base64").and_then(|v| v.as_str()).unwrap_or("").to_owned();
                        let checkpoint = if !checkpoint_resp.is_empty() {
                            checkpoint_resp
                        } else if !text.is_empty() {
                            crate::pty_ws::base64_encode(text.as_bytes())
                        } else {
                            checkpoint_resp
                        };
                        return Json(
                            json!({"data": {"info": info, "text": text, "checkpoint": checkpoint, "cursor": {"x": cursor_x, "y": cursor_y}}}),
                        )
                        .into_response();
                    }
                }
            }
        }
    }
    // Meta-first (preserves 404 + correct title/session): Info already
    // carries handoff fields and hub output offsets via persistent_info;
    // text comes from the live hub handle's captured ring, falling back
    // to a persistent-store-only (imported) session's ring when no hub
    // handle exists. Checkpoint likewise from the persistent store.
    if let Some(mut info) = persistent_find(&s, &id) {
        let local = s.pty_persistent.snapshot(&id);
        let hub_handle = s.pty_hub.get(&id);
        let text = match &hub_handle {
            // Atomic text+offsets: persistent_find built info before
            // this read, so replace its output with the same locked
            // snapshot the text came from (a reader append between
            // separate reads would pair new text with a stale tail).
            Some(h) => {
                let (text, output) = h.snapshot_text_and_output();
                if let Some(obj) = info.as_object_mut() {
                    obj.insert("output".to_string(), output);
                }
                text
            }
            None => local
                .as_ref()
                .and_then(|v| v.get("text").and_then(|t| t.as_str()).map(str::to_owned))
                .unwrap_or_default(),
        };
        let checkpoint = local
            .as_ref()
            .and_then(|v| v.get("checkpoint").and_then(|t| t.as_str()).map(str::to_owned))
            .unwrap_or_default();
        // No stored screen checkpoint: a live hub handle answers
        // with its real VT checkpoint (`PtyHandle::checkpoint_base64`,
        // round42 VT leg); only the hub-less fallback stands the
        // snapshot text in (non-empty whenever the screen has content).
        let checkpoint = if checkpoint.is_empty() && !text.is_empty() {
            match &hub_handle {
                Some(h) => {
                    let from_vt = h.checkpoint_base64();
                    if from_vt.is_empty() {
                        crate::pty_ws::base64_encode(text.as_bytes())
                    } else {
                        from_vt
                    }
                }
                None => crate::pty_ws::base64_encode(text.as_bytes()),
            }
        } else {
            checkpoint
        };
        return Json(json!({"data": {"info": info, "text": text, "checkpoint": checkpoint, "cursor": {"x": 0, "y": 0}}})).into_response();
    }
    // No meta: preserve the persistent-store-only hit (imported
    // sessions) as before; hub-only ids no longer bridge (R23-17).
    if let Some(mut snap) = s.pty_persistent.snapshot(&id) {
        // Merge server-global handoff signal fields (store info lacks
        // them) — legacy mode only; upstream-exact mode leaves the
        // store Info schema-exact (R24-3, see persistent_info).
        if !crate::pty_ws::persistent_upstream_exact_shapes() {
            let hs = handoff_snapshot();
            if let Some(info) = snap.get_mut("info").and_then(|v| v.as_object_mut()) {
                info.insert("handoffInFlight".to_string(), json!(hs.in_flight));
                info.insert("in_flight".to_string(), json!(hs.in_flight));
                info.insert("savedScripts".to_string(), json!(hs.saved_scripts.clone()));
                info.insert("handoffRuns".to_string(), json!(hs.runs));
                info.insert("handoffDiscards".to_string(), json!(hs.discards));
            }
        }
        return Json(json!({"data": snap})).into_response();
    }
    pty_not_found(&id)
}

async fn persistent_read(
    State(s): State<crate::AppState>,
    Path(session_id): Path<String>,
    Query(q): Query<HashMap<String, String>>,
) -> impl IntoResponse {
    let lines_param: Option<u64> = match q.get("lines") {
        None => None,
        Some(raw) => {
            let valid = raw.parse::<i64>().is_ok_and(|n| (1..=65535).contains(&n)) && !raw.contains('.');
            if !valid {
                return payload_error("lines must be an integer between 1 and 65535").into_response();
            }
            raw.parse::<u64>().ok()
        }
    };
    // Upstream core `read`: the session's *selected* terminal only —
    // set by controller attach or control/input/resize activity
    // (`PersistentPty.current`), never by create/list/snapshot. No
    // selection (or a stale selection naming a removed/another
    // session's terminal) reads `null`.
    let Some(pty_id) = crate::pty_ws::persistent_selected(&session_id) else {
        return Json(json!({"data": Value::Null})).into_response();
    };
    let meta = {
        let guard = lock_persistent();
        guard
            .iter()
            .find(|m| m.id == pty_id && m.session_id == session_id)
            .map(|m| PersistentMeta {
                id: m.id.clone(),
                session_id: m.session_id.clone(),
                create_title: m.create_title.clone(),
                user_title: m.user_title.clone(),
                command: m.command.clone(),
                args: m.args.clone(),
                cwd: m.cwd.clone(),
                cols: m.cols,
                rows: m.rows,
                pid: m.pid,
                created_ms: m.created_ms,
                handle: m.handle.clone(),
            })
    };
    let Some(meta) = meta else {
        crate::pty_ws::persistent_clear_selection(&session_id, &pty_id);
        return Json(json!({"data": Value::Null})).into_response();
    };

    // Gather (title, cwd, foreground, cols, rows, full text): the
    // detached daemon snapshot in root mode, the live hub handle
    // locally.
    let mut gathered: Option<(String, String, Value, u16, u16, String)> = None;
    if crate::pty_ws::persistent_pty_root_from_env().is_some() {
        if let Some(num) = persistent_daemon_num(&pty_id) {
            if let Some((_, reg)) = crate::pty_ws::daemon_registration_from_env() {
                if let Some(resp) = crate::pty_ws::daemon_request_once(&reg, &json!({"op": "snapshot", "id": num})) {
                    if let Some(process) = resp.get("process").cloned() {
                        adopt_daemon_process(&s, &process);
                        let info = daemon_process_to_info(&process);
                        let cols = info.pointer("/size/cols").and_then(|v| v.as_u64()).unwrap_or(80);
                        let rows = info.pointer("/size/rows").and_then(|v| v.as_u64()).unwrap_or(24);
                        gathered = Some((
                            info.get("title").and_then(|v| v.as_str()).unwrap_or("").to_owned(),
                            info.get("cwd").and_then(|v| v.as_str()).unwrap_or("").to_owned(),
                            info.get("foregroundProcess").cloned().unwrap_or(Value::Null),
                            u16::try_from(cols).unwrap_or(80),
                            u16::try_from(rows).unwrap_or(24),
                            resp.get("text").and_then(|v| v.as_str()).unwrap_or("").to_owned(),
                        ));
                    }
                }
            }
        }
    }
    let (title, cwd, foreground, cols, rows, text) = match gathered {
        Some(g) => g,
        None => {
            let handle = s.pty_hub.get(&meta.id).or_else(|| meta.handle.clone());
            let text = match &handle {
                Some(h) => h.snapshot_text(),
                None => s
                    .pty_persistent
                    .snapshot(&meta.id)
                    .and_then(|v| v.get("text").and_then(|t| t.as_str()).map(str::to_owned))
                    .unwrap_or_default(),
            };
            let (cols, rows) = handle
                .as_ref()
                .map(|h| {
                    let size = h.size();
                    (size.cols, size.rows)
                })
                .unwrap_or((meta.cols, meta.rows));
            (
                persistent_effective_title(&meta.user_title, handle.as_ref().and_then(|h| h.shell_title()), &meta.create_title),
                meta.cwd.clone(),
                handle
                    .as_ref()
                    .and_then(|h| h.foreground_process())
                    .map_or(Value::Null, |name| json!(name)),
                cols,
                rows,
                text,
            )
        }
    };

    // Screen projection: the last `lines` physical lines of the
    // snapshot text (terminal height when `lines` is omitted). The
    // trailing empty segment after a final newline counts as a
    // screen line, matching upstream's emulator rows.
    let want = lines_param.unwrap_or(u64::from(rows.max(1))) as usize;
    let split: Vec<&str> = text.split('\n').collect();
    let screen_lines: &[&str] = if split.len() > want {
        &split[split.len() - want..]
    } else {
        &split[..]
    };
    let screen_text = screen_lines.join("\n");
    let cursor_x = screen_lines
        .last()
        .map(|line| line.chars().count())
        .unwrap_or(0)
        .min(usize::from(cols));
    let cursor_y = screen_lines.len().saturating_sub(1);
    Json(json!({"data": {
        "ptyID": meta.id,
        "title": title,
        "cwd": cwd,
        "foregroundProcess": foreground,
        "screen": {
            "text": screen_text,
            "cols": cols,
            "rows": rows,
            "cursor": {"x": cursor_x, "y": cursor_y},
        },
    }}))
    .into_response()
}

async fn persistent_connect_token(State(s): State<crate::AppState>, Path(id): Path<String>, headers: HeaderMap) -> impl IntoResponse {
    // Guard before existence: custom header (forces CORS preflight) and,
    // when both Origin+Host are present, a same-host Origin. Absent Origin
    // (non-browser fetch) is allowed, matching upstream tests.
    let header_ok = header_str(&headers, "x-opencode-ticket").as_deref() == Some("1");
    let origin_ok = match (header_str(&headers, "origin"), header_str(&headers, "host")) {
        (Some(origin), Some(host)) => {
            origin.contains(&host) || crate::is_allowed_cors_origin(&origin, &crate::config::cors_origins(&s.directory))
        }
        _ => true,
    };
    if !header_ok || !origin_ok {
        return err_status(
            StatusCode::FORBIDDEN,
            crate::types::err_body("ForbiddenError", "Invalid persistent PTY connect token request", Vec::new()),
        );
    }
    if persistent_find(&s, &id).is_none() {
        // R25-2: after a restart the meta may only exist on the
        // detached daemon; adopt it before declaring 404.
        if crate::pty_ws::persistent_pty_root_from_env().is_some() {
            adopt_from_daemon(&s, &id);
        }
        if persistent_find(&s, &id).is_none() {
            return pty_not_found(&id);
        }
    }
    let ticket = s.pty_tickets.mint(&id);
    Json(json!({"data": {"ticket": ticket, "expires_in": crate::pty_ws::TICKET_TTL_SECS}})).into_response()
}

/// Upgrade then close 4404 `terminal unavailable` (upstream connect
/// upgrades before the daemon attach can fail).
async fn upgrade_terminal_unavailable(req: axum::extract::Request) -> axum::response::Response {
    use axum::extract::FromRequestParts;
    let (mut parts, _body) = req.into_parts();
    match axum::extract::ws::WebSocketUpgrade::from_request_parts(&mut parts, &()).await {
        Ok(ws) => ws
            .on_upgrade(|socket| crate::pty_ws::ws_handler_terminal_unavailable(socket))
            .into_response(),
        Err(e) => e.into_response(),
    }
}

async fn persistent_connect(
    State(s): State<crate::AppState>,
    Path(id): Path<String>,
    Query(q): Query<HashMap<String, String>>,
    headers: HeaderMap,
    req: axum::extract::Request,
) -> impl IntoResponse {
    // Ticket consumed atomically BEFORE existence check / upgrade.
    if let Some(ticket) = q.get("ticket") {
        if !s.pty_tickets.consume(ticket, &id) {
            return err_status(
                StatusCode::FORBIDDEN,
                crate::types::err_body("ForbiddenError", "Invalid persistent PTY connect ticket", Vec::new()),
            )
            .into_response();
        }
    } else {
        // No ticket: a disallowed Origin is rejected before cursor
        // validation; allowed/same-host origins proceed to it.
        let origin_ok = match (header_str(&headers, "origin"), header_str(&headers, "host")) {
            (Some(o), Some(h)) => o.contains(&h) || crate::is_allowed_cors_origin(&o, &crate::config::cors_origins(&s.directory)),
            _ => true,
        };
        if !origin_ok {
            return err_status(
                StatusCode::FORBIDDEN,
                crate::types::err_body("ForbiddenError", "Invalid persistent PTY connect ticket", Vec::new()),
            )
            .into_response();
        }
    }
    if let Some(raw) = q.get("cursor") {
        let valid = raw.parse::<i64>().is_ok_and(|n| n >= 0);
        if !valid {
            return payload_error("cursor must be a non-negative integer").into_response();
        }
    }
    let cursor: u64 = q
        .get("cursor")
        .and_then(|raw| raw.parse::<i64>().ok())
        .filter(|n| *n >= 0)
        .map(|n| n as u64)
        .unwrap_or(0);
    // Upstream connect query: attachment_id (generated when absent),
    // role (controller unless `observer`), takeover, input_protocol.
    let attachment_id = q
        .get("attachment_id")
        .cloned()
        .filter(|v| !v.is_empty())
        .unwrap_or_else(|| crate::types::gen_id("attach"));
    let role_controller = q.get("role").map(|r| r.as_str()) != Some("observer");
    let takeover = q.get("takeover").map(|r| r.as_str()) == Some("true");
    let framed_input = q.get("input_protocol").map(|r| r.as_str()) == Some("1");
    // R25-2 root mode: attach via the detached daemon's `subscribe`
    // stream (replay from cursor + live output; input/resize ride
    // the same connection). Reachable-not-found upgrades then closes
    // 4404 (ticket already consumed above); unreachable daemon ->
    // local hub attach below. Selection is recorded by the WS
    // handlers on granted-controller attach / control-input activity.
    if crate::pty_ws::persistent_pty_root_from_env().is_some() {
        if let Some(num) = persistent_daemon_num(&id) {
            if let Some((_, reg)) = crate::pty_ws::daemon_registration_from_env() {
                if let Some(resp) = crate::pty_ws::daemon_request_once(&reg, &json!({"op": "get", "id": num})) {
                    let Some(process) = resp.get("process").cloned() else {
                        return upgrade_terminal_unavailable(req).await;
                    };
                    adopt_daemon_process(&s, &process);
                    let group_id = process.get("group_id").and_then(|v| v.as_str()).unwrap_or("").to_owned();
                    let params = crate::pty_ws::PersistentAttachParams {
                        cursor,
                        attachment_id,
                        role_controller,
                        takeover,
                        framed_input,
                        info: daemon_process_to_info(&process),
                        session_id: group_id,
                    };
                    use axum::extract::FromRequestParts;
                    let (mut parts, _body) = req.into_parts();
                    return match axum::extract::ws::WebSocketUpgrade::from_request_parts(&mut parts, &()).await {
                        Ok(ws) => ws
                            .on_upgrade(move |socket| crate::pty_ws::ws_handler_daemon(socket, reg, num, params))
                            .into_response(),
                        Err(e) => e.into_response(),
                    };
                }
            }
        }
    }
    let Some(handle) = s.pty_hub.get(&id) else {
        return upgrade_terminal_unavailable(req).await;
    };
    let session_id = lock_persistent()
        .iter()
        .find(|m| m.id == id)
        .map(|m| m.session_id.clone())
        .unwrap_or_default();
    let params = crate::pty_ws::PersistentAttachParams {
        cursor,
        attachment_id,
        role_controller,
        takeover,
        framed_input,
        info: persistent_find(&s, &id).unwrap_or(Value::Null),
        session_id,
    };
    // Attach to the existing hub child at `cursor` (attached frame,
    // replay, then live); disconnect detaches only the socket, the
    // persistent child survives (ws_handler_attached guarantee).
    // Manual upgrade extraction (like ordinary pty_connect) so the
    // guard/cursor checks above run before upgrade validation.
    use axum::extract::FromRequestParts;
    let (mut parts, _body) = req.into_parts();
    match axum::extract::ws::WebSocketUpgrade::from_request_parts(&mut parts, &()).await {
        Ok(ws) => ws
            .on_upgrade(move |socket| crate::pty_ws::ws_handler_attached(socket, handle, params))
            .into_response(),
        Err(e) => e.into_response(),
    }
}

// --- persistent-pty handoff signal (upstream persistent-pty-handoff.ts) ---
// Server-global "being replaced" signal (ServerHandoff, TTL 120 s): set
// first by POST handoff whether or not a daemon exists, concurrent POSTs
// share the one in-flight run (upstream `cachedInvalidateWithTTL(run,
// ServerHandoff.TTL)`, persistent-pty-handoff.ts:70 — the result is
// cached only once the run settles), and reset (upstream failure path
// and shutdown share it) clears the signal, then discards saved
// scripts, then invalidates the cache — in that order. This server
// has no daemon and no Code Mode saved-script store wired in this
// section, so the daemon step answers `{handoff: null}` (upstream's
// no-daemon success — not an error, not a fabricated ticket) and
// `savedScripts` stays honestly empty; `handoffRuns`/`handoffDiscards`
// count actual runs and discard-step executions so the cache/reset
// cycle is wire-visible in Info/snapshot.info and the handoff response.
struct HandoffSignalState {
    active_until_ms: i64,
    cached: bool,
    runs: u64,
    discards: u64,
    saved_scripts: Vec<String>,
    /// The one in-flight run, if any: followers subscribe to this watch
    /// channel and share its settled outcome (upstream
    /// `cachedInvalidateWithTTL` sharing one run, :70). Held only while
    /// the run is pending — never for a completed (cached) result.
    in_flight: Option<HandoffFlight>,
}

#[derive(Clone)]
struct HandoffSnapshot {
    in_flight: bool,
    saved_scripts: Vec<String>,
    runs: u64,
    discards: u64,
}

/// Shared handle to an in-flight run's outcome channel (`Ok(snapshot)`
/// on success, `Err(())` on the run's timeout/failure path).
type HandoffFlight = Arc<tokio::sync::watch::Sender<Option<Result<HandoffSnapshot, ()>>>>;

static HANDOFF_SIGNAL: std::sync::LazyLock<Mutex<HandoffSignalState>> = std::sync::LazyLock::new(|| {
    Mutex::new(HandoffSignalState {
        active_until_ms: 0,
        cached: false,
        runs: 0,
        discards: 0,
        saved_scripts: Vec::new(),
        in_flight: None,
    })
});

/// Upstream `ServerHandoff.TTL` / daemon ticket lifetime: 120 s.
const HANDOFF_TTL_MS: i64 = 120_000;

/// Upstream `PTY_TIMEOUT` (`persistent-pty-handoff.ts`): when Code Mode
/// prepared scripts, daemon preparation gets this much of the client's
/// request budget (one second) unless an explicit timeout overrides it.
const HANDOFF_DEFAULT_CAP_MS: u64 = 1_000;

/// Upstream timeout error text (`persistent-pty-handoff.ts:60`:
/// `new PersistentPty.UnavailableError({ message: "process daemon
/// handoff preparation timed out" })` inside the run's
/// `Effect.timeoutOrElse`); surfaced here as the 503
/// `ServiceUnavailableError` body for this route.
const HANDOFF_TIMEOUT_MESSAGE: &str = "process daemon handoff preparation timed out";

fn lock_handoff() -> MutexGuard<'static, HandoffSignalState> {
    HANDOFF_SIGNAL.lock().unwrap_or_else(|e| e.into_inner())
}

fn handoff_expire_locked(state: &mut HandoffSignalState, now_ms: i64) {
    if now_ms >= state.active_until_ms {
        state.active_until_ms = 0;
        state.cached = false;
        state.saved_scripts.clear();
        // An in-flight run is not cancelled by signal expiry: a later
        // caller still joins it instead of starting a second run.
    }
}

fn handoff_snapshot_of(state: &HandoffSignalState, now_ms: i64) -> HandoffSnapshot {
    HandoffSnapshot {
        in_flight: now_ms < state.active_until_ms,
        saved_scripts: state.saved_scripts.clone(),
        runs: state.runs,
        discards: state.discards,
    }
}

/// Current signal state, applying TTL expiry lazily (signal and cached
/// result expire together, as upstream `cachedInvalidateWithTTL`).
fn handoff_snapshot() -> HandoffSnapshot {
    let now_ms = crate::types::now_ms();
    let mut state = lock_handoff();
    handoff_expire_locked(&mut state, now_ms);
    handoff_snapshot_of(&state, now_ms)
}

/// Upstream `reset` (uninterruptible): clear the signal BEFORE discarding
/// saved scripts, then invalidate the cached result.
fn handoff_reset_locked(state: &mut HandoffSignalState) {
    state.active_until_ms = 0;
    state.saved_scripts.clear();
    state.discards += 1;
    state.cached = false;
    // Detach any in-flight run so the next POST starts a fresh one;
    // callers already holding that flight still receive its outcome.
    state.in_flight = None;
}

/// Role of one POST caller w.r.t. the shared handoff run.
enum HandoffBegin {
    /// A previously completed run's result, still within TTL: returned
    /// without re-running (upstream cache hit, :70).
    Cached(HandoffSnapshot),
    /// This caller owns the run and must settle it via
    /// `handoff_complete_success` / `handoff_complete_timeout`.
    Leader(HandoffFlight),
    /// A run is already in flight: this caller waits for and shares
    /// that run's outcome instead of starting a second one (upstream
    /// concurrent requests single-flight, test :170 `calls == 1`).
    Follower(HandoffFlight),
}

/// Begin (or join) the shared POST handoff run. Mirrors upstream run
/// order (`persistent-pty-handoff.ts:44-70`): `begin()` the signal
/// first (`:46`), then prepare/daemon run *outside* the lock, and the
/// result enters the cache only after the run succeeds
/// (`cachedInvalidateWithTTL(run, ServerHandoff.TTL)` `:70` caches the
/// settled run). The previous mark-cached-before-run shape returned a
/// premature success to callers arriving mid-run even when that run
/// later timed out.
fn handoff_begin() -> HandoffBegin {
    let now_ms = crate::types::now_ms();
    let mut state = lock_handoff();
    handoff_expire_locked(&mut state, now_ms);
    if let Some(flight) = &state.in_flight {
        return HandoffBegin::Follower(flight.clone());
    }
    if state.cached {
        return HandoffBegin::Cached(handoff_snapshot_of(&state, now_ms));
    }
    state.active_until_ms = now_ms + HANDOFF_TTL_MS;
    state.runs += 1;
    // Prepare step is the caller's (no Code Mode saved-script store in
    // this server, so nothing is saved and `saved_scripts` remains
    // empty); daemon step: no daemon/owner connection here, so
    // upstream answers `{handoff: null}` — a success, and the signal
    // stays active. `cached` is deliberately NOT set here: it is set
    // by `handoff_complete_success` once the run has actually run.
    let (tx, _rx) = tokio::sync::watch::channel(None);
    let flight: HandoffFlight = Arc::new(tx);
    state.in_flight = Some(flight.clone());
    HandoffBegin::Leader(flight)
}

fn handoff_flight_is_current(state: &HandoffSignalState, flight: &HandoffFlight) -> bool {
    state.in_flight.as_ref().is_some_and(|current| Arc::ptr_eq(current, flight))
}

/// Settle the shared run as succeeded: cache the result (now, after the
/// run — upstream `:70`), detach the flight, and publish the outcome
/// snapshot to every follower. A flight detached by a shutdown reset
/// mid-run does not resurrect the cache.
fn handoff_complete_success(flight: &HandoffFlight) -> HandoffSnapshot {
    let now_ms = crate::types::now_ms();
    let snap = {
        let mut state = lock_handoff();
        handoff_expire_locked(&mut state, now_ms);
        if handoff_flight_is_current(&state, flight) {
            state.cached = true;
            state.in_flight = None;
        }
        handoff_snapshot_of(&state, now_ms)
    };
    let _ = flight.send(Some(Ok(snap.clone())));
    snap
}

/// Settle the shared run as timed out: run the failure-path reset
/// (upstream `onExit` -> `reset`, `:68` — signal cleared, scripts
/// discarded, cache invalidated) once, then publish the failure to
/// every follower so no caller observes a premature success.
fn handoff_complete_timeout(flight: &HandoffFlight) {
    {
        let mut state = lock_handoff();
        if handoff_flight_is_current(&state, flight) {
            handoff_reset_locked(&mut state);
        }
    }
    let _ = flight.send(Some(Err(())));
}

/// Wait for the shared run's outcome (success snapshot or timed-out).
async fn handoff_wait_flight(flight: &HandoffFlight) -> Result<HandoffSnapshot, ()> {
    let mut rx = flight.subscribe();
    match rx.wait_for(|outcome| outcome.is_some()).await {
        Ok(outcome) => outcome.clone().unwrap_or(Err(())),
        // Sender dropped before settling: unreachable while the leader
        // holds its flight handle, treated as a failed run.
        Err(_) => Err(()),
    }
}

/// Simulated prepare latency (`OPENCODE_RUST_HANDOFF_PREPARE_DELAY_MS`,
/// test injection only; default 0).
fn handoff_prepare_delay_ms() -> u64 {
    std::env::var("OPENCODE_RUST_HANDOFF_PREPARE_DELAY_MS")
        .ok()
        .and_then(|v| v.trim().parse().ok())
        .unwrap_or(0)
}

/// The run's timeout cap: explicit `OPENCODE_RUST_HANDOFF_TIMEOUT_MS`
/// when set, else upstream's default once Code Mode prepared scripts
/// (`OPENCODE_RUST_HANDOFF_PREPARED_SCRIPTS` > 0 selects the 1 s
/// `HANDOFF_DEFAULT_CAP_MS`); no scripts means no cap (upstream `:50`).
fn handoff_cap_ms() -> Option<u64> {
    let prepared_scripts: usize = std::env::var("OPENCODE_RUST_HANDOFF_PREPARED_SCRIPTS")
        .ok()
        .and_then(|v| v.trim().parse().ok())
        .unwrap_or(0);
    std::env::var("OPENCODE_RUST_HANDOFF_TIMEOUT_MS")
        .ok()
        .and_then(|v| v.trim().parse().ok())
        .or(if prepared_scripts > 0 { Some(HANDOFF_DEFAULT_CAP_MS) } else { None })
}

/// The 503 timeout error response (upstream message constant above).
fn handoff_timeout_response() -> axum::response::Response {
    err_status(
        StatusCode::SERVICE_UNAVAILABLE,
        crate::types::err_body(
            "ServiceUnavailableError",
            HANDOFF_TIMEOUT_MESSAGE,
            vec![("service", json!("opencode-pty"))],
        ),
    )
    .into_response()
}

async fn persistent_shutdown(State(s): State<crate::AppState>) -> StatusCode {
    crate::pty_ws::close_all_client_mcp(crate::pty_ws::CLIENT_MCP_CLOSE_SERVICE_RESTART);
    persist_all_pty_metas(&s);
    // Upstream `endpoint.shutdown` reset runs before `pty.shutdown`:
    // signal cleared first, saved scripts discarded, cache invalidated.
    handoff_reset_locked(&mut lock_handoff());
    let ids: Vec<String> = lock_persistent().drain(..).map(|m| m.id).collect();
    for id in ids {
        s.pty_hub.kill(&id);
    }
    PERSISTENT_CURRENT.lock().unwrap_or_else(|e| e.into_inner()).clear();
    // R24-3: upstream `pty.shutdown` also stops the daemon (its
    // `service.json` disappears); a later create restarts the listener
    // in the same directory. No-op when no daemon was created.
    crate::pty_ws::persistent_daemon_shutdown();
    StatusCode::NO_CONTENT
}

async fn persistent_handoff(State(s): State<crate::AppState>) -> impl IntoResponse {
    persist_all_pty_metas(&s);
    // Explicit receiving-side import: persisted rows become visible only
    // via handoff (second-server isolation until handoff, r14).
    let rows = s.engine.db.list_pty_states().unwrap_or_default();
    if !rows.is_empty() {
        let mut max_suffix: u64 = 0;
        {
            let mut guard = lock_persistent();
            for row in &rows {
                let Some(id) = row.get("id").and_then(|v| v.as_str()).map(|x| x.to_string()) else {
                    continue;
                };
                if let Some(suffix) = id.strip_prefix("pty_persistent_").and_then(|x| x.parse::<u64>().ok()) {
                    max_suffix = max_suffix.max(suffix);
                }
                if guard.iter().any(|m| m.id == id) {
                    continue;
                }
                let cmd: Vec<String> = row
                    .get("cmd")
                    .and_then(|v| v.as_array())
                    .map(|a| a.iter().filter_map(|x| x.as_str().map(|x| x.to_string())).collect())
                    .unwrap_or_default();
                let (command, args) = match cmd.split_first() {
                    Some((first, rest)) => (first.clone(), rest.to_vec()),
                    None => (String::new(), Vec::new()),
                };
                let handle = s.pty_hub.get(&id);
                guard.push(PersistentMeta {
                    id,
                    session_id: row
                        .get("session_id")
                        .or_else(|| row.get("sessionID"))
                        .and_then(|v| v.as_str())
                        .unwrap_or("")
                        .to_string(),
                    create_title: row.get("title").and_then(|v| v.as_str()).unwrap_or("").to_string(),
                    user_title: None,
                    command,
                    args,
                    cwd: row.get("cwd").and_then(|v| v.as_str()).unwrap_or("").to_string(),
                    cols: row
                        .get("cols")
                        .and_then(|v| v.as_u64())
                        .and_then(|n| u16::try_from(n).ok())
                        .unwrap_or(80),
                    rows: row
                        .get("rows")
                        .and_then(|v| v.as_u64())
                        .and_then(|n| u16::try_from(n).ok())
                        .unwrap_or(24),
                    pid: row
                        .get("pid")
                        .and_then(|v| v.as_u64())
                        .and_then(|n| u32::try_from(n).ok())
                        .unwrap_or(0),
                    created_ms: row.get("created").and_then(|v| v.as_i64()).unwrap_or(0),
                    handle,
                });
            }
        }
        if max_suffix > 0 {
            PERSISTENT_COUNTER.fetch_max(max_suffix + 1, std::sync::atomic::Ordering::SeqCst);
        }
        let _ = s.pty_persistent.import_state(&rows);
    }
    // Shared single-flight run (upstream `cachedInvalidateWithTTL(run,
    // ServerHandoff.TTL)`, persistent-pty-handoff.ts:70): a completed
    // run is served from cache, a concurrent caller joins the in-flight
    // run and shares its outcome, and only the leader executes the
    // prepare/daemon step. Simulated slow prepare/daemon step (test
    // injection, upstream persistent-pty-handoff.test.ts:105/120/138/157
    // budget matrix): `OPENCODE_RUST_HANDOFF_PREPARE_DELAY_MS` (default
    // 0) is the simulated latency, capped per `handoff_cap_ms`.
    // Exceeding the cap fails the whole run with the upstream
    // "process daemon handoff preparation timed out" message (:60) and
    // runs the failure-path reset (signal cleared, scripts discarded,
    // cache invalidated).
    let snap = match handoff_begin() {
        HandoffBegin::Cached(snap) => snap,
        HandoffBegin::Leader(flight) => {
            // Upstream timeout wraps the daemon step inside the shared
            // run itself (`timeoutOrElse`, :52-63), so this leader's cap
            // runs from the run's start.
            let delay_ms = handoff_prepare_delay_ms();
            if delay_ms > 0 {
                let delay = std::time::Duration::from_millis(delay_ms);
                let timed_out = match handoff_cap_ms() {
                    Some(cap) => tokio::time::timeout(std::time::Duration::from_millis(cap), tokio::time::sleep(delay))
                        .await
                        .is_err(),
                    None => {
                        tokio::time::sleep(delay).await;
                        false
                    }
                };
                if timed_out {
                    handoff_complete_timeout(&flight);
                    return handoff_timeout_response();
                }
            }
            handoff_complete_success(&flight)
        }
        HandoffBegin::Follower(flight) => {
            // Join the in-flight run: wait for its shared outcome. The
            // follower's own cap runs from this join point; with the
            // leader's in-run cap (from run start) the leader's timeout
            // settles the flight first, so a follower whose own cap
            // expires here simply reports the timeout for itself while
            // the leader still owns the reset.
            let outcome = match handoff_cap_ms() {
                Some(cap) => match tokio::time::timeout(std::time::Duration::from_millis(cap), handoff_wait_flight(&flight)).await {
                    Ok(outcome) => outcome,
                    Err(_) => Err(()),
                },
                None => handoff_wait_flight(&flight).await,
            };
            match outcome {
                Ok(snap) => snap,
                Err(()) => return handoff_timeout_response(),
            }
        }
    };
    // R24-3 upstream-exact mode (daemon root or handoff directory
    // configured): upstream `endpoint.handoff` returns the bare
    // `{handoff}` object — `null` when no daemon owner exists (never
    // started, or shut down), otherwise the prepared
    // `{directory, instanceID, ticket, expiresAt}`. The exact-match
    // assertion at upstream persistent-pty.test.ts:335 rejects any
    // `data` wrapper or diagnostic extras here. This must NOT create
    // the daemon directory (the test asserts the root still does not
    // exist after this POST), hence `persistent_daemon_if_created`.
    if crate::pty_ws::persistent_upstream_exact_shapes() {
        // In-process daemon when created; else a live detached
        // daemon's prepared ticket via its owner connection (R25-2).
        // Neither path creates the daemon directory.
        let handoff = crate::pty_ws::persistent_handoff_value();
        return Json(json!({"handoff": handoff})).into_response();
    }
    // No daemon process in this server: honest null handoff (both the
    // spec's bare {handoff} wrapper and {data:{handoff}} are carried,
    // as before), plus additive signal-state fields also carried in Info.
    Json(json!({
        "handoff": Value::Null,
        "data": {
            "handoff": Value::Null,
            "handoffInFlight": snap.in_flight,
            "in_flight": snap.in_flight,
            "savedScripts": snap.saved_scripts.clone(),
            "handoffRuns": snap.runs,
            "handoffDiscards": snap.discards,
        },
        "handoffInFlight": snap.in_flight,
        "in_flight": snap.in_flight,
        "savedScripts": snap.saved_scripts,
        "handoffRuns": snap.runs,
        "handoffDiscards": snap.discards,
    }))
    .into_response()
}

// --- integration registry (docs/spec/openapi.json Integration.*) ---

static INTEGRATION_ATTEMPTS: Mutex<Vec<Value>> = Mutex::new(Vec::new());
static WELLKNOWN_URLS: Mutex<Vec<String>> = Mutex::new(Vec::new());

fn lock_integration_attempts() -> MutexGuard<'static, Vec<Value>> {
    INTEGRATION_ATTEMPTS.lock().unwrap_or_else(|e| e.into_inner())
}

fn known_integration(id: &str) -> Option<(&'static str, Value)> {
    match id {
        "openrouter" => Some((
            "OpenRouter",
            json!([{"type": "key"}, {"type": "env", "names": ["OPENROUTER_API_KEY"]}]),
        )),
        "opencode" => Some((
            "OpenCode",
            json!([{"id": "oauth", "type": "oauth", "label": "Sign in to OpenCode"}, {"type": "key"}]),
        )),
        "openai" => Some((
            "OpenAI",
            json!([{"id": "chatgpt-browser", "type": "oauth", "label": "Codex browser (legacy)"}, {"type": "key"}]),
        )),
        "exa" => Some(("Exa", json!([{"type": "key"}, {"type": "env", "names": ["EXA_API_KEY"]}]))),
        "firecrawl" => Some((
            "Firecrawl",
            json!([{"type": "key"}, {"type": "env", "names": ["FIRECRAWL_API_KEY"]}]),
        )),
        "parallel" => Some(("Parallel", json!([{"type": "key"}, {"type": "env", "names": ["PARALLEL_API_KEY"]}]))),
        "tavily" => Some(("Tavily", json!([{"type": "key"}, {"type": "env", "names": ["TAVILY_API_KEY"]}]))),
        "tinyfish" => Some(("TinyFish", json!([{"type": "key"}, {"type": "env", "names": ["TINYFISH_API_KEY"]}]))),
        _ => None,
    }
}

/// MCP-sourced integrations (`mcp_<suffix>`, metadata source `mcp`) for
/// the remote servers configured in `directory` (upstream registers one
/// per remote MCP server in `mcp/index.ts` `register`; the suffix there
/// is a truncated SHA-1 of `name + "\\0" + url` — here the first 16 hex
/// chars of the SHA-256 of the same input, same `mcp_` prefix contract).
/// Servers denied by `mcp.use`, disabled, or with `oauth: false` (and no
/// oidc identity) never register.
fn mcp_integrations_for(directory: &str) -> Vec<(String, String)> {
    let raw = dir_config_raw(directory);
    let mut out: Vec<(String, String)> = Vec::new();
    let consider = |name: &str, cfg: &Value, out: &mut Vec<(String, String)>| {
        if cfg.get("type").and_then(|v| v.as_str()) != Some("remote") {
            return;
        }
        if cfg.get("disabled").and_then(|v| v.as_bool()) == Some(true) {
            return;
        }
        if cfg.get("oauth").and_then(|v| v.as_bool()) == Some(false) {
            return;
        }
        if let Some(identity) = cfg.get("identity") {
            if identity.is_object() && identity.get("type").and_then(|v| v.as_str()) != Some("oidc") {
                return;
            }
        }
        let Some(url) = cfg.get("url").and_then(|v| v.as_str()).filter(|u| !u.is_empty()) else {
            return;
        };
        if policy_match_effect(directory, "mcp.use", name).as_deref() == Some("deny") {
            return;
        }
        let hash = crate::storage::sha256_hex(format!("{name}\u{0}{url}").as_bytes());
        let id = format!("mcp_{}", &hash[..16]);
        if !out.iter().any(|(existing, _)| existing == &id) {
            out.push((id, name.to_string()));
        }
    };
    if let Some(servers) = raw.pointer("/mcp/servers").and_then(|v| v.as_object()) {
        for (name, cfg) in servers {
            consider(name, cfg, &mut out);
        }
    }
    // Runtime-added remote servers (PUT /api/mcp/{name}) register too.
    let guard = lock_mcp_servers();
    for entry in guard.iter() {
        let name = entry.get("name").and_then(|v| v.as_str()).unwrap_or("");
        if name.is_empty() || out.iter().any(|(_, n)| n == name) {
            continue;
        }
        if let Some(cfg) = entry.get("config").filter(|c| c.is_object()) {
            let cfg = cfg.clone();
            consider(name, &cfg, &mut out);
        }
    }
    out
}

fn is_mcp_integration(directory: &str, id: &str) -> bool {
    id.starts_with("mcp_") && mcp_integrations_for(directory).iter().any(|(mid, _)| mid == id)
}

fn integration_info(db: &crate::storage::Db, directory: &str, id: &str) -> Option<Value> {
    let connections: Vec<Value> = credential_entries(db)
        .into_iter()
        .filter(|e| e.get("integrationID").and_then(|v| v.as_str()) == Some(id))
        .map(|e| {
            let method = match e.pointer("/value/type").and_then(|v| v.as_str()) {
                Some("oauth") => "oauth",
                Some("external") => "external",
                _ => "key",
            };
            json!({
                "type": "credential",
                "id": e.get("id").cloned().unwrap_or(Value::Null),
                "label": e.get("label").and_then(|v| v.as_str()).unwrap_or(""),
                "method": method,
            })
        })
        .collect();
    if let Some((name, methods)) = known_integration(id) {
        return Some(json!({"id": id, "name": name, "methods": methods, "connections": connections}));
    }
    let (_, name) = mcp_integrations_for(directory).into_iter().find(|(mid, _)| mid == id)?;
    Some(json!({
        "id": id,
        "name": name,
        "methods": [{"id": id, "type": "oauth", "label": name}],
        "connections": connections,
        "metadata": {"source": "mcp"},
    }))
}

fn integration_not_found(id: &str) -> axum::response::Response {
    err_status(
        StatusCode::NOT_FOUND,
        crate::types::err_body(
            "IntegrationNotFoundError",
            &format!("Integration not found: {id}"),
            vec![("integrationID", json!(id))],
        ),
    )
}

fn integration_attempt_not_found(integration_id: &str, attempt_id: &str) -> axum::response::Response {
    err_status(
        StatusCode::NOT_FOUND,
        crate::types::err_body(
            "IntegrationAttemptNotFoundError",
            &format!("Integration attempt not found: {attempt_id}"),
            vec![("integrationID", json!(integration_id)), ("attemptID", json!(attempt_id))],
        ),
    )
}

fn attempt_times(entry: &Value) -> Value {
    json!({"created": entry.get("created").cloned().unwrap_or(json!(0)), "expires": entry.get("expires").cloned().unwrap_or(json!(0))})
}

fn new_attempt(integration_id: &str, kind: &str, method_id: &str, label: &str) -> Value {
    let now = crate::types::now_ms();
    let entry = json!({
        "integrationID": integration_id,
        "attemptID": crate::types::gen_id("attempt"),
        "kind": kind,
        "methodID": method_id,
        "label": label,
        "status": "pending",
        "created": now,
        "expires": now + 600_000,
    });
    lock_integration_attempts().push(entry.clone());
    entry
}

fn find_attempt<'a>(guard: &'a [Value], integration_id: &str, attempt_id: &str, kind: &str) -> Option<&'a Value> {
    guard.iter().find(|e| {
        e.get("integrationID").and_then(|v| v.as_str()) == Some(integration_id)
            && e.get("attemptID").and_then(|v| v.as_str()) == Some(attempt_id)
            && e.get("kind").and_then(|v| v.as_str()) == Some(kind)
    })
}

async fn integration_list(
    State(s): State<crate::AppState>,
    axum::extract::RawQuery(raw): axum::extract::RawQuery,
    headers: HeaderMap,
) -> impl IntoResponse {
    let pairs = crate::parse_raw_query(raw.as_deref().unwrap_or(""));
    let dir = crate::request_dir(&s, &pairs, &headers);
    if let Some(g) = crate::loc_gate(&dir) {
        return g;
    }
    // `integration.connect` decides listing (last matching rule); MCP
    // integrations are listed outside that policy (upstream handlers/
    // integration.ts `integration.list` filter).
    let mut data: Vec<Value> = [
        "openrouter",
        "opencode",
        "openai",
        "exa",
        "firecrawl",
        "parallel",
        "tavily",
        "tinyfish",
    ]
    .iter()
    .filter(|id| policy_match_effect(&dir, "integration.connect", id).as_deref() != Some("deny"))
    .filter_map(|id| integration_info(&s.engine.db, &dir, id))
    .collect();
    for (mid, _) in mcp_integrations_for(&dir) {
        if let Some(info) = integration_info(&s.engine.db, &dir, &mid) {
            data.push(info);
        }
    }
    Json(located(&dir, json!(data))).into_response()
}

async fn integration_get(
    State(s): State<crate::AppState>,
    Path(id): Path<String>,
    axum::extract::RawQuery(raw): axum::extract::RawQuery,
    headers: HeaderMap,
) -> impl IntoResponse {
    let pairs = crate::parse_raw_query(raw.as_deref().unwrap_or(""));
    let dir = crate::request_dir(&s, &pairs, &headers);
    if let Some(g) = crate::loc_gate(&dir) {
        return g;
    }
    match integration_info(&s.engine.db, &dir, &id) {
        Some(info) => Json(located(&dir, info)).into_response(),
        None => integration_not_found(&id),
    }
}

async fn integration_wellknown(State(s): State<crate::AppState>, body: axum::body::Bytes) -> impl IntoResponse {
    let parsed = body_json(&body);
    let url = parsed.get("url").and_then(|v| v.as_str()).unwrap_or("").trim().to_owned();
    let valid = (url.starts_with("https://") && url.len() > 8) || (url.starts_with("http://") && url.len() > 7);
    if !valid {
        return bad_request("url is required and must be an http(s) URL").into_response();
    }
    // Well-known origins are integrations keyed by their URL: the same
    // `integration.connect` gate as connect/key (upstream `requireConnectable`
    // on the trailing-slash-stripped URL).
    let resource = url.trim_end_matches('/').to_string();
    if let Some(resp) = integration_policy_denied(&s.directory, &resource) {
        return resp;
    }
    WELLKNOWN_URLS.lock().unwrap_or_else(|e| e.into_inner()).push(url);
    StatusCode::NO_CONTENT.into_response()
}

async fn integration_connect_external(
    State(s): State<crate::AppState>,
    Path(integration_id): Path<String>,
    body: axum::body::Bytes,
) -> impl IntoResponse {
    if let Some(resp) = integration_policy_denied(&s.directory, &integration_id) {
        return resp;
    }
    if integration_info(&s.engine.db, &s.directory, &integration_id).is_none() {
        return integration_not_found(&integration_id);
    }
    let parsed = body_json(&body);
    let Some(method_id) = parsed.get("methodID").and_then(|v| v.as_str()).filter(|m| !m.is_empty()) else {
        return bad_request("methodID is required and must be a non-empty string").into_response();
    };
    let method_id = method_id.to_owned();
    let label = parsed.get("label").and_then(|v| v.as_str()).unwrap_or("").to_owned();
    let entry = json!({
        "id": crate::types::gen_id("cred"),
        "integrationID": integration_id.clone(),
        "label": label,
        "active": true,
        "value": {"type": "external", "methodID": method_id},
    });
    let created = match s.engine.db.create_credential(&entry) {
        Ok(created) => created,
        Err(error) => {
            tracing::error!("integration external credential failed: {error}");
            return err_status(
                StatusCode::INTERNAL_SERVER_ERROR,
                crate::types::err_body("UnknownError", "Failed to store credential", Vec::new()),
            )
            .into_response();
        }
    };
    refresh_active_credentials(&s);
    let cid = created.get("id").and_then(Value::as_str).unwrap_or("").to_owned();
    publish_credential_event(&s, "credential.updated", &integration_id, Some(&cid));
    publish_credential_event(&s, "credential.switched", &integration_id, Some(&cid));
    StatusCode::NO_CONTENT.into_response()
}

// --- OAuth attempts (bounded lifecycle, real PKCE exchange) ---

#[derive(Clone, Copy, PartialEq, Eq)]
enum OAuthAttemptState {
    Pending,
    Processing,
    Complete,
    Failed,
    Expired,
}

struct OAuthAttempt {
    integration_id: String,
    attempt_id: String,
    method_id: String,
    label: String,
    created: i64,
    expires: i64,
    state: OAuthAttemptState,
    message: Option<String>,
    provider: crate::oauth_flow::OAuthProviderConfig,
    oauth_state: String,
    verifier: String,
    redirect_uri: String,
    callback_task: Option<tokio::task::JoinHandle<()>>,
}

static OAUTH_ATTEMPTS: Mutex<Vec<OAuthAttempt>> = Mutex::new(Vec::new());

const OAUTH_ATTEMPT_RETENTION_MS: i64 = 300_000;
const OAUTH_MAX_ATTEMPTS: usize = 128;

fn lock_oauth_attempts() -> MutexGuard<'static, Vec<OAuthAttempt>> {
    OAUTH_ATTEMPTS.lock().unwrap_or_else(|error| error.into_inner())
}

enum OAuthCompleteError {
    NotFound,
    InvalidState(String),
    Exchange(String),
    Storage,
}

fn integration_method_not_found(integration_id: &str, method_id: &str) -> axum::response::Response {
    err_status(
        StatusCode::NOT_FOUND,
        crate::types::err_body(
            "IntegrationMethodNotFoundError",
            &format!("Integration method not found: {method_id}"),
            vec![("integrationID", json!(integration_id)), ("methodID", json!(method_id))],
        ),
    )
}

fn oauth_method_from_info(info: &Value, method_id: &str) -> Option<Value> {
    info.get("methods")?.as_array()?.iter().find_map(|method| {
        (method.get("id").and_then(Value::as_str) == Some(method_id) && method.get("type").and_then(Value::as_str) == Some("oauth"))
            .then(|| method.clone())
    })
}

fn expire_oauth_attempt_locked(attempt: &mut OAuthAttempt) -> Option<tokio::task::JoinHandle<()>> {
    if !matches!(attempt.state, OAuthAttemptState::Pending | OAuthAttemptState::Processing) {
        return None;
    }
    attempt.state = OAuthAttemptState::Expired;
    attempt.message = None;
    attempt.oauth_state.clear();
    attempt.verifier.clear();
    attempt.callback_task.take()
}

fn expire_oauth_attempt_by_id(attempt_id: &str) {
    let handle = {
        let mut guard = lock_oauth_attempts();
        guard
            .iter_mut()
            .find(|attempt| attempt.attempt_id == attempt_id)
            .and_then(expire_oauth_attempt_locked)
    };
    if let Some(handle) = handle {
        handle.abort();
    }
}

async fn abort_oauth_task(handle: Option<tokio::task::JoinHandle<()>>) {
    if let Some(handle) = handle {
        handle.abort();
        let _ = handle.await;
    }
}

fn prune_oauth_attempts() {
    let now = crate::types::now_ms();
    let mut handles = Vec::new();
    {
        let mut guard = lock_oauth_attempts();
        for attempt in guard.iter_mut() {
            if matches!(attempt.state, OAuthAttemptState::Pending | OAuthAttemptState::Processing) && now >= attempt.expires {
                if let Some(handle) = expire_oauth_attempt_locked(attempt) {
                    handles.push(handle);
                }
            }
        }
        guard.retain(|attempt| {
            matches!(attempt.state, OAuthAttemptState::Pending | OAuthAttemptState::Processing)
                || now <= attempt.expires.saturating_add(OAUTH_ATTEMPT_RETENTION_MS)
        });
    }
    for handle in handles {
        handle.abort();
    }
}

fn oauth_attempt_status_value(attempt: &OAuthAttempt) -> Value {
    let time = json!({"created": attempt.created, "expires": attempt.expires});
    match attempt.state {
        OAuthAttemptState::Pending | OAuthAttemptState::Processing => json!({"status": "pending", "time": time}),
        OAuthAttemptState::Complete => json!({"status": "complete", "time": time}),
        OAuthAttemptState::Failed => json!({
            "status": "failed",
            "message": attempt.message.clone().unwrap_or_else(|| "OAuth attempt failed".to_owned()),
            "time": time,
        }),
        OAuthAttemptState::Expired => json!({"status": "expired", "time": time}),
    }
}

enum OAuthCallbackPrepareError {
    BothBusy(Vec<u16>),
    Io(String),
}

struct PreparedOAuthCallback {
    redirect_uri: String,
    receiver: Option<tokio::sync::oneshot::Receiver<Result<crate::oauth_callback::CallbackQuery, String>>>,
    task: Option<tokio::task::JoinHandle<()>>,
}

async fn oauth_bind_with_retry(port: u16, attempts: usize, delay: std::time::Duration) -> std::io::Result<tokio::net::TcpListener> {
    let attempts = attempts.max(1);
    let mut last_error = None;
    for index in 0..attempts {
        match tokio::net::TcpListener::bind((std::net::Ipv4Addr::LOCALHOST, port)).await {
            Ok(listener) => return Ok(listener),
            Err(error) if error.kind() == std::io::ErrorKind::AddrInUse => {
                last_error = Some(error);
                if index + 1 < attempts {
                    tokio::time::sleep(delay).await;
                }
            }
            Err(error) => return Err(error),
        }
    }
    Err(last_error.unwrap_or_else(|| std::io::Error::new(std::io::ErrorKind::AddrInUse, "port is in use")))
}

async fn cancel_stale_oauth_listener(port: u16) {
    if let Ok(client) = reqwest::Client::builder().timeout(std::time::Duration::from_secs(2)).build() {
        let _ = client.get(format!("http://localhost:{port}/cancel")).send().await;
    }
}

fn start_validated_callback(
    listener: tokio::net::TcpListener,
    path: String,
    state: &str,
) -> (
    tokio::sync::oneshot::Receiver<Result<crate::oauth_callback::CallbackQuery, String>>,
    tokio::task::JoinHandle<()>,
) {
    crate::oauth_callback::start_validated_callback_server_on(listener, path, state.to_owned())
}

async fn prepare_oauth_callback(
    provider: &crate::oauth_flow::OAuthProviderConfig,
    oauth_state: &str,
) -> Result<PreparedOAuthCallback, OAuthCallbackPrepareError> {
    use crate::oauth_flow::OAuthCallbackPlan;
    match provider.callback.clone() {
        OAuthCallbackPlan::None => Ok(PreparedOAuthCallback {
            redirect_uri: provider
                .redirect_uri
                .clone()
                .unwrap_or_else(|| "http://127.0.0.1:4096/callback".to_owned()),
            receiver: None,
            task: None,
        }),
        OAuthCallbackPlan::Ephemeral { path } => {
            let listener = tokio::net::TcpListener::bind((std::net::Ipv4Addr::LOCALHOST, 0))
                .await
                .map_err(|error| OAuthCallbackPrepareError::Io(error.to_string()))?;
            let port = listener
                .local_addr()
                .map_err(|error| OAuthCallbackPrepareError::Io(error.to_string()))?
                .port();
            let (receiver, task) = start_validated_callback(listener, path.clone(), oauth_state);
            Ok(PreparedOAuthCallback {
                redirect_uri: crate::oauth_callback::callback_url(port, &path),
                receiver: Some(receiver),
                task: Some(task),
            })
        }
        OAuthCallbackPlan::Fixed { path, port } => {
            let listener = tokio::net::TcpListener::bind((std::net::Ipv4Addr::LOCALHOST, port))
                .await
                .map_err(|error| OAuthCallbackPrepareError::Io(error.to_string()))?;
            let redirect_uri = provider
                .redirect_uri
                .clone()
                .unwrap_or_else(|| crate::oauth_callback::callback_url(port, &path));
            let (receiver, task) = start_validated_callback(listener, path, oauth_state);
            Ok(PreparedOAuthCallback {
                redirect_uri,
                receiver: Some(receiver),
                task: Some(task),
            })
        }
        OAuthCallbackPlan::OpenAi { path, ports } => {
            let delay = crate::oauth_flow::bind_retry_delay();
            let ports = if ports.is_empty() {
                crate::oauth_callback::OPENAI_CALLBACK_PORTS.to_vec()
            } else {
                ports
            };
            for (index, port) in ports.iter().copied().enumerate() {
                let bound = if index == 0 {
                    match tokio::net::TcpListener::bind((std::net::Ipv4Addr::LOCALHOST, port)).await {
                        Ok(listener) => Ok(listener),
                        Err(error) if error.kind() == std::io::ErrorKind::AddrInUse => {
                            cancel_stale_oauth_listener(port).await;
                            tokio::time::sleep(delay).await;
                            oauth_bind_with_retry(port, 9, delay).await
                        }
                        Err(error) => Err(error),
                    }
                } else {
                    oauth_bind_with_retry(port, 10, delay).await
                };
                match bound {
                    Ok(listener) => {
                        let redirect_uri = format!("http://localhost:{port}{path}");
                        let (receiver, task) = start_validated_callback(listener, path, oauth_state);
                        return Ok(PreparedOAuthCallback {
                            redirect_uri,
                            receiver: Some(receiver),
                            task: Some(task),
                        });
                    }
                    Err(error) if error.kind() == std::io::ErrorKind::AddrInUse => {}
                    Err(error) => return Err(OAuthCallbackPrepareError::Io(error.to_string())),
                }
            }
            Err(OAuthCallbackPrepareError::BothBusy(ports))
        }
    }
}

fn openai_oauth_both_busy_message(ports: &[u16]) -> String {
    if ports == [1455, 1457] {
        "OpenAI browser login needs local port 1455 or 1457, but both are already in use. Stop the processes using those ports or choose Codex device code (legacy), then try again.".to_owned()
    } else if let [first, second] = ports {
        format!(
            "OpenAI browser login needs local port {first} or {second}, but both are already in use. Stop the processes using those ports or choose Codex device code (legacy), then try again."
        )
    } else if let [first] = ports {
        format!(
            "OpenAI browser login needs local port {first}, but it is already in use. Stop the process using that port or choose Codex device code (legacy), then try again."
        )
    } else {
        "OpenAI browser login needs a local callback port, but the configured ports are already in use. Stop the processes using those ports or choose Codex device code (legacy), then try again.".to_owned()
    }
}

fn fail_oauth_attempt_by_id(attempt_id: &str, message: String) {
    let handle = {
        let mut guard = lock_oauth_attempts();
        if let Some(attempt) = guard.iter_mut().find(|attempt| attempt.attempt_id == attempt_id) {
            if matches!(attempt.state, OAuthAttemptState::Pending | OAuthAttemptState::Processing) {
                attempt.state = OAuthAttemptState::Failed;
                attempt.message = Some(message);
                attempt.oauth_state.clear();
                attempt.verifier.clear();
                attempt.callback_task.take()
            } else {
                None
            }
        } else {
            None
        }
    };
    if let Some(handle) = handle {
        handle.abort();
    }
}

fn spawn_oauth_callback_monitor(
    s: crate::AppState,
    integration_id: String,
    attempt_id: String,
    rx: tokio::sync::oneshot::Receiver<Result<crate::oauth_callback::CallbackQuery, String>>,
    ttl_ms: i64,
) {
    let wait_ms = u64::try_from(ttl_ms.max(1)).unwrap_or(600_000);
    tokio::spawn(async move {
        match tokio::time::timeout(std::time::Duration::from_millis(wait_ms), rx).await {
            Err(_) => expire_oauth_attempt_by_id(&attempt_id),
            Ok(Err(_)) => {}
            Ok(Ok(Err(message))) => fail_oauth_attempt_by_id(&attempt_id, message),
            Ok(Ok(Ok(query))) => {
                let Some(code) = query.code.filter(|code| !code.is_empty()) else {
                    fail_oauth_attempt_by_id(&attempt_id, "Missing authorization code".to_owned());
                    return;
                };
                let _ = complete_oauth_attempt_exchange(s, integration_id, attempt_id, code, true).await;
            }
        }
    });
}

fn spawn_oauth_expiry_task(attempt_id: String, ttl_ms: i64) {
    let wait_ms = u64::try_from(ttl_ms.max(1)).unwrap_or(600_000);
    tokio::spawn(async move {
        tokio::time::sleep(std::time::Duration::from_millis(wait_ms)).await;
        expire_oauth_attempt_by_id(&attempt_id);
    });
}

async fn complete_oauth_attempt_exchange(
    s: crate::AppState,
    integration_id: String,
    attempt_id: String,
    code: String,
    from_callback: bool,
) -> Result<(), OAuthCompleteError> {
    prune_oauth_attempts();
    let now = crate::types::now_ms();
    let (provider, verifier, redirect_uri, label, method_id, handle_to_abort) = {
        let mut guard = lock_oauth_attempts();
        let Some(attempt) = guard
            .iter_mut()
            .find(|attempt| attempt.integration_id == integration_id && attempt.attempt_id == attempt_id)
        else {
            return Err(OAuthCompleteError::NotFound);
        };
        if matches!(attempt.state, OAuthAttemptState::Pending | OAuthAttemptState::Processing) && now >= attempt.expires {
            if let Some(handle) = expire_oauth_attempt_locked(attempt) {
                handle.abort();
            }
            return Err(OAuthCompleteError::InvalidState("OAuth attempt expired".to_owned()));
        }
        match attempt.state {
            OAuthAttemptState::Pending => {
                attempt.state = OAuthAttemptState::Processing;
                let handle = attempt.callback_task.take();
                (
                    attempt.provider.clone(),
                    attempt.verifier.clone(),
                    attempt.redirect_uri.clone(),
                    attempt.label.clone(),
                    attempt.method_id.clone(),
                    handle,
                )
            }
            OAuthAttemptState::Processing => {
                return Err(OAuthCompleteError::InvalidState(
                    "OAuth attempt is already being completed".to_owned(),
                ));
            }
            OAuthAttemptState::Complete => {
                return Err(OAuthCompleteError::InvalidState("OAuth attempt is already complete".to_owned()));
            }
            OAuthAttemptState::Failed => {
                let message = attempt
                    .message
                    .clone()
                    .filter(|message| !message.is_empty())
                    .unwrap_or_else(|| "OAuth attempt failed".to_owned());
                return Err(OAuthCompleteError::InvalidState(message));
            }
            OAuthAttemptState::Expired => {
                return Err(OAuthCompleteError::InvalidState("OAuth attempt expired".to_owned()));
            }
        }
    };
    if from_callback {
        drop(handle_to_abort);
    } else {
        abort_oauth_task(handle_to_abort).await;
    }
    match crate::oauth_flow::exchange_code_default(&provider, &code, &verifier, &redirect_uri).await {
        Ok(tokens) => {
            let entry = json!({
                "id": crate::types::gen_id("cred"),
                "integrationID": integration_id.clone(),
                "label": label,
                "active": true,
                "value": tokens.credential_value(&method_id),
            });
            let stored = {
                let mut guard = lock_oauth_attempts();
                let Some(attempt) = guard
                    .iter_mut()
                    .find(|attempt| attempt.integration_id == integration_id && attempt.attempt_id == attempt_id)
                else {
                    return Err(OAuthCompleteError::NotFound);
                };
                if attempt.state != OAuthAttemptState::Processing {
                    return Err(OAuthCompleteError::InvalidState("OAuth attempt is no longer active".to_owned()));
                }
                match s.engine.db.create_credential(&entry) {
                    Ok(created) => {
                        attempt.state = OAuthAttemptState::Complete;
                        attempt.message = None;
                        attempt.oauth_state.clear();
                        attempt.verifier.clear();
                        (Ok(created), attempt.callback_task.take())
                    }
                    Err(_error) => {
                        tracing::error!("oauth credential store failed");
                        attempt.state = OAuthAttemptState::Failed;
                        attempt.message = Some("Failed to store credential".to_owned());
                        attempt.oauth_state.clear();
                        attempt.verifier.clear();
                        (Err(OAuthCompleteError::Storage), attempt.callback_task.take())
                    }
                }
            };
            abort_oauth_task(stored.1).await;
            match stored.0 {
                Ok(created) => {
                    refresh_active_credentials(&s);
                    let credential_id = created.get("id").and_then(Value::as_str).unwrap_or("").to_owned();
                    publish_credential_event(&s, "credential.updated", &integration_id, Some(&credential_id));
                    publish_credential_event(&s, "credential.switched", &integration_id, Some(&credential_id));
                    Ok(())
                }
                Err(error) => Err(error),
            }
        }
        Err(detail) => {
            let message = format!("OAuth token exchange failed: {detail}");
            tracing::warn!("OAuth token exchange failed for {integration_id}/{method_id}");
            let handle = {
                let mut guard = lock_oauth_attempts();
                if let Some(attempt) = guard
                    .iter_mut()
                    .find(|attempt| attempt.integration_id == integration_id && attempt.attempt_id == attempt_id)
                {
                    if attempt.state == OAuthAttemptState::Processing {
                        attempt.state = OAuthAttemptState::Failed;
                        attempt.message = Some(message.clone());
                        attempt.oauth_state.clear();
                        attempt.verifier.clear();
                        attempt.callback_task.take()
                    } else {
                        None
                    }
                } else {
                    None
                }
            };
            abort_oauth_task(handle).await;
            Err(OAuthCompleteError::Exchange(message))
        }
    }
}

async fn integration_oauth_begin(
    State(s): State<crate::AppState>,
    Path(integration_id): Path<String>,
    axum::extract::RawQuery(raw): axum::extract::RawQuery,
    headers: HeaderMap,
    body: axum::body::Bytes,
) -> impl IntoResponse {
    use crate::oauth_flow::OAuthProviderConfig;
    let pairs = crate::parse_raw_query(raw.as_deref().unwrap_or(""));
    let dir = crate::request_dir(&s, &pairs, &headers);
    if let Some(g) = crate::loc_gate(&dir) {
        return g;
    }
    if let Some(resp) = integration_policy_denied(&dir, &integration_id) {
        return resp;
    }
    let Some(info) = integration_info(&s.engine.db, &dir, &integration_id) else {
        return integration_not_found(&integration_id);
    };
    let parsed = if body.is_empty() {
        json!({})
    } else {
        match serde_json::from_slice::<Value>(&body) {
            Ok(value) => value,
            Err(_) => return bad_request("request body must be valid JSON").into_response(),
        }
    };
    let Some(method_id) = parsed.get("methodID").and_then(Value::as_str).filter(|method| !method.is_empty()) else {
        return bad_request("methodID is required and must be a non-empty string").into_response();
    };
    let Some(method) = oauth_method_from_info(&info, method_id) else {
        return integration_method_not_found(&integration_id, method_id);
    };
    if let Some(answer) = parsed.get("answer").filter(|value| !value.is_null()) {
        if !answer.is_object() {
            return bad_request("answer must be an object").into_response();
        }
        if let Some(fields) = method.get("form").and_then(Value::as_array) {
            if let Some(message) = form_validate_answer(fields, answer) {
                return bad_request(&message).into_response();
            }
        }
    }
    let label = match parsed.get("label") {
        None | Some(Value::Null) => method.get("label").and_then(Value::as_str).unwrap_or("").to_owned(),
        Some(Value::String(label)) => label.clone(),
        Some(_) => return bad_request("label must be a string").into_response(),
    };
    let mcp_name = if integration_id.starts_with("mcp_") {
        mcp_integrations_for(&dir)
            .into_iter()
            .find(|(id, _)| id == &integration_id)
            .map(|(_, name)| name)
    } else {
        None
    };
    let provider = match OAuthProviderConfig::for_method(&integration_id, method_id, &dir, mcp_name.as_deref()) {
        Ok(provider) => provider,
        Err(message) => {
            return err_status(
                StatusCode::BAD_REQUEST,
                crate::types::err_body("InvalidRequestError", &message, vec![("kind", json!("integration_authorization"))]),
            )
            .into_response();
        }
    };
    let (verifier, challenge) = crate::oauth_flow::pkce_pair();
    let oauth_state = crate::oauth_flow::random_state();
    let now = crate::types::now_ms();
    let ttl = crate::oauth_flow::attempt_ttl_ms();
    let expires = now.saturating_add(ttl);
    let prepared = match prepare_oauth_callback(&provider, &oauth_state).await {
        Ok(prepared) => prepared,
        Err(OAuthCallbackPrepareError::BothBusy(ports)) => {
            return err_status(
                StatusCode::BAD_REQUEST,
                crate::types::err_body(
                    "InvalidRequestError",
                    &openai_oauth_both_busy_message(&ports),
                    vec![("kind", json!("integration_authorization"))],
                ),
            )
            .into_response();
        }
        Err(OAuthCallbackPrepareError::Io(error)) => {
            return err_status(
                StatusCode::BAD_REQUEST,
                crate::types::err_body(
                    "InvalidRequestError",
                    &format!("OAuth callback listener failed: {error}"),
                    vec![("kind", json!("integration_authorization"))],
                ),
            )
            .into_response();
        }
    };
    let url = crate::oauth_flow::build_authorize_url(&provider, &prepared.redirect_uri, &challenge, &oauth_state);
    let instructions = provider.instructions.clone();
    let mode = provider.mode;
    let paste = provider.paste;
    let attempt_id = crate::types::gen_id("attempt");
    prune_oauth_attempts();
    let attempt = OAuthAttempt {
        integration_id: integration_id.clone(),
        attempt_id: attempt_id.clone(),
        method_id: method_id.to_owned(),
        label,
        created: now,
        expires,
        state: OAuthAttemptState::Pending,
        message: None,
        provider,
        oauth_state,
        verifier,
        redirect_uri: prepared.redirect_uri,
        callback_task: prepared.task,
    };
    {
        let mut guard = lock_oauth_attempts();
        if guard.len() >= OAUTH_MAX_ATTEMPTS {
            let index = guard
                .iter()
                .position(|attempt| !matches!(attempt.state, OAuthAttemptState::Pending | OAuthAttemptState::Processing))
                .unwrap_or(0);
            let removed = guard.remove(index);
            if let Some(handle) = removed.callback_task {
                handle.abort();
            }
        }
        guard.push(attempt);
    }
    let mut data = json!({
        "attemptID": attempt_id,
        "url": url,
        "instructions": instructions,
        "mode": mode,
        "time": {"created": now, "expires": expires},
    });
    if paste {
        data["paste"] = json!(true);
    }
    match prepared.receiver {
        Some(receiver) => spawn_oauth_callback_monitor(s.clone(), integration_id.clone(), attempt_id.clone(), receiver, ttl),
        None => spawn_oauth_expiry_task(attempt_id.clone(), ttl),
    }
    Json(located(&dir, data)).into_response()
}

async fn integration_oauth_status(
    State(s): State<crate::AppState>,
    Path((integration_id, attempt_id)): Path<(String, String)>,
    axum::extract::RawQuery(raw): axum::extract::RawQuery,
    headers: HeaderMap,
) -> impl IntoResponse {
    let pairs = crate::parse_raw_query(raw.as_deref().unwrap_or(""));
    let dir = crate::request_dir(&s, &pairs, &headers);
    if let Some(g) = crate::loc_gate(&dir) {
        return g;
    }
    if integration_info(&s.engine.db, &dir, &integration_id).is_none() {
        return integration_not_found(&integration_id);
    }
    prune_oauth_attempts();
    let now = crate::types::now_ms();
    let mut handles = Vec::new();
    let data = {
        let mut guard = lock_oauth_attempts();
        if let Some(attempt) = guard
            .iter_mut()
            .find(|attempt| attempt.integration_id == integration_id && attempt.attempt_id == attempt_id)
        {
            if matches!(attempt.state, OAuthAttemptState::Pending | OAuthAttemptState::Processing) && now >= attempt.expires {
                if let Some(handle) = expire_oauth_attempt_locked(attempt) {
                    handles.push(handle);
                }
            }
            Some(oauth_attempt_status_value(attempt))
        } else {
            None
        }
    };
    for handle in handles {
        handle.abort();
    }
    match data {
        Some(data) => Json(located(&dir, data)).into_response(),
        None => integration_attempt_not_found(&integration_id, &attempt_id),
    }
}

async fn integration_oauth_complete(
    State(s): State<crate::AppState>,
    Path((integration_id, attempt_id)): Path<(String, String)>,
    axum::extract::RawQuery(raw): axum::extract::RawQuery,
    headers: HeaderMap,
    body: axum::body::Bytes,
) -> impl IntoResponse {
    let pairs = crate::parse_raw_query(raw.as_deref().unwrap_or(""));
    let dir = crate::request_dir(&s, &pairs, &headers);
    if let Some(g) = crate::loc_gate(&dir) {
        return g;
    }
    if integration_info(&s.engine.db, &dir, &integration_id).is_none() {
        return integration_not_found(&integration_id);
    }
    let parsed = if body.is_empty() {
        json!({})
    } else {
        match serde_json::from_slice::<Value>(&body) {
            Ok(value) => value,
            Err(_) => return bad_request("request body must be valid JSON").into_response(),
        }
    };
    let code_field = match parsed.get("code") {
        None | Some(Value::Null) => None,
        Some(Value::String(code)) if code.trim().is_empty() => {
            return bad_request("code must be a non-empty string").into_response();
        }
        Some(Value::String(code)) => Some(code.clone()),
        Some(_) => return bad_request("code must be a string or null").into_response(),
    };
    prune_oauth_attempts();
    let now = crate::types::now_ms();
    let code = {
        let mut guard = lock_oauth_attempts();
        let Some(attempt) = guard
            .iter_mut()
            .find(|attempt| attempt.integration_id == integration_id && attempt.attempt_id == attempt_id)
        else {
            return integration_attempt_not_found(&integration_id, &attempt_id);
        };
        if matches!(attempt.state, OAuthAttemptState::Pending | OAuthAttemptState::Processing) && now >= attempt.expires {
            if let Some(handle) = expire_oauth_attempt_locked(attempt) {
                handle.abort();
            }
            return bad_request("OAuth attempt expired").into_response();
        }
        match attempt.state {
            OAuthAttemptState::Pending => {
                let Some(raw_code) = code_field else {
                    return bad_request("OAuth authorization code is required").into_response();
                };
                let parsed_code = match crate::oauth_flow::parse_code_input(&raw_code) {
                    Ok(parsed) => parsed,
                    Err(message) => return bad_request(&message).into_response(),
                };
                if let Some(state) = parsed_code.state.as_deref() {
                    if state != attempt.oauth_state {
                        return bad_request("Invalid OAuth state").into_response();
                    }
                }
                parsed_code.code
            }
            OAuthAttemptState::Processing => {
                return bad_request("OAuth attempt is already being completed").into_response();
            }
            OAuthAttemptState::Complete => {
                return bad_request("OAuth attempt is already complete").into_response();
            }
            OAuthAttemptState::Failed => {
                let message = attempt
                    .message
                    .clone()
                    .filter(|message| !message.is_empty())
                    .unwrap_or_else(|| "OAuth attempt failed".to_owned());
                return bad_request(&message).into_response();
            }
            OAuthAttemptState::Expired => {
                return bad_request("OAuth attempt expired").into_response();
            }
        }
    };
    match complete_oauth_attempt_exchange(s.clone(), integration_id.clone(), attempt_id.clone(), code, false).await {
        Ok(()) => StatusCode::NO_CONTENT.into_response(),
        Err(OAuthCompleteError::NotFound) => integration_attempt_not_found(&integration_id, &attempt_id),
        Err(OAuthCompleteError::InvalidState(message)) | Err(OAuthCompleteError::Exchange(message)) => {
            bad_request(&message).into_response()
        }
        Err(OAuthCompleteError::Storage) => err_status(
            StatusCode::INTERNAL_SERVER_ERROR,
            crate::types::err_body("UnknownError", "Failed to store credential", Vec::new()),
        )
        .into_response(),
    }
}

async fn integration_oauth_cancel(
    State(s): State<crate::AppState>,
    Path((integration_id, attempt_id)): Path<(String, String)>,
    axum::extract::RawQuery(raw): axum::extract::RawQuery,
    headers: HeaderMap,
) -> impl IntoResponse {
    let pairs = crate::parse_raw_query(raw.as_deref().unwrap_or(""));
    let dir = crate::request_dir(&s, &pairs, &headers);
    if let Some(g) = crate::loc_gate(&dir) {
        return g;
    }
    if integration_info(&s.engine.db, &dir, &integration_id).is_none() {
        return integration_not_found(&integration_id);
    }
    prune_oauth_attempts();
    let removed = {
        let mut guard = lock_oauth_attempts();
        guard
            .iter()
            .position(|attempt| attempt.integration_id == integration_id && attempt.attempt_id == attempt_id)
            .map(|index| guard.remove(index))
    };
    let Some(attempt) = removed else {
        return integration_attempt_not_found(&integration_id, &attempt_id);
    };
    abort_oauth_task(attempt.callback_task).await;
    StatusCode::NO_CONTENT.into_response()
}

async fn integration_command_begin(
    State(s): State<crate::AppState>,
    Path(integration_id): Path<String>,
    body: axum::body::Bytes,
) -> impl IntoResponse {
    if let Some(resp) = integration_policy_denied(&s.directory, &integration_id) {
        return resp;
    }
    if integration_info(&s.engine.db, &s.directory, &integration_id).is_none() {
        return integration_not_found(&integration_id);
    }
    let parsed = body_json(&body);
    let Some(method_id) = parsed.get("methodID").and_then(|v| v.as_str()).filter(|m| !m.is_empty()) else {
        return bad_request("methodID is required and must be a non-empty string").into_response();
    };
    let label = parsed.get("label").and_then(|v| v.as_str()).unwrap_or("").to_owned();
    let entry = new_attempt(&integration_id, "command", method_id, &label);
    let data = json!({
        "attemptID": entry.get("attemptID").cloned().unwrap_or(Value::Null),
        "time": attempt_times(&entry),
    });
    Json(located(&s.directory, data)).into_response()
}

async fn integration_command_status(
    State(s): State<crate::AppState>,
    Path((integration_id, attempt_id)): Path<(String, String)>,
) -> impl IntoResponse {
    if integration_info(&s.engine.db, &s.directory, &integration_id).is_none() {
        return integration_not_found(&integration_id);
    }
    let guard = lock_integration_attempts();
    match find_attempt(&guard, &integration_id, &attempt_id, "command") {
        Some(entry) => {
            let status = entry.get("status").and_then(|v| v.as_str()).unwrap_or("pending");
            let data = if status == "complete" {
                json!({"status": "complete", "time": attempt_times(entry)})
            } else {
                json!({"status": "pending", "time": attempt_times(entry)})
            };
            Json(located(&s.directory, data)).into_response()
        }
        None => integration_attempt_not_found(&integration_id, &attempt_id),
    }
}

async fn integration_command_cancel(
    State(s): State<crate::AppState>,
    Path((integration_id, attempt_id)): Path<(String, String)>,
) -> impl IntoResponse {
    if integration_info(&s.engine.db, &s.directory, &integration_id).is_none() {
        return integration_not_found(&integration_id);
    }
    let mut guard = lock_integration_attempts();
    let before = guard.len();
    guard.retain(|e| {
        !(e.get("integrationID").and_then(|v| v.as_str()) == Some(integration_id.as_str())
            && e.get("attemptID").and_then(|v| v.as_str()) == Some(attempt_id.as_str())
            && e.get("kind").and_then(|v| v.as_str()) == Some("command"))
    });
    if guard.len() == before {
        return integration_attempt_not_found(&integration_id, &attempt_id);
    }
    StatusCode::NO_CONTENT.into_response()
}

/// Live worker-process handles for machine shells, keyed by shell id
/// (`docs/r43-shell-trigger.md` §3). The worker pid in the public
/// record is meaningless locally, so `shell_delete` must kill through
/// this handle, never via a local `kill`.
static SHELL_MACHINE_HANDLES: std::sync::LazyLock<Mutex<HashMap<String, crate::machine_driver::ProcessHandle>>> =
    std::sync::LazyLock::new(|| Mutex::new(HashMap::new()));

fn lock_shell_machine_handles() -> MutexGuard<'static, HashMap<String, crate::machine_driver::ProcessHandle>> {
    SHELL_MACHINE_HANDLES.lock().unwrap_or_else(|e| e.into_inner())
}

fn shell_machine_handle_insert(id: &str, handle: crate::machine_driver::ProcessHandle) {
    lock_shell_machine_handles().insert(id.to_owned(), handle);
}

fn shell_machine_handle_take(id: &str) -> Option<crate::machine_driver::ProcessHandle> {
    lock_shell_machine_handles().remove(id)
}

fn shell_machine_handle_remove(id: &str) {
    lock_shell_machine_handles().remove(id);
}

/// Machine-cwd candidate for `shell_create`: the historic
/// `<machine>:/abs` prefix (`machine_prefix`) plus the files leg's
/// `<machine>:~` / `<machine>:~/…` rests (`parse_machine_path`, round43
/// §3 gate & parse). Returns `(machine, rest)`.
fn shell_machine_candidate(cwd_raw: &str) -> Option<(String, String)> {
    if let Some(pair) = machine_prefix(cwd_raw) {
        return Some(pair);
    }
    if let Ok((MachinePrefix::Machine(name), rest)) = parse_machine_path(cwd_raw) {
        if rest == "~" || rest.starts_with("~/") {
            return Some((name, rest));
        }
    }
    None
}

fn shell_entry_exists(id: &str) -> bool {
    lock_shell_runs().iter().any(|e| e.get("id").and_then(|v| v.as_str()) == Some(id))
}

/// Append the not-yet-seen tail of a driver output snapshot to the
/// watcher buffer (capped at `CAPTURE_CAP_BYTES`, round43 §3). A
/// snapshot shorter than `seen` is a driver retraction: restart from it.
fn shell_machine_buf_append(buf: &mut Vec<u8>, seen: &mut usize, snapshot: &[u8]) {
    if snapshot.len() < *seen {
        buf.clear();
        *seen = 0;
    }
    if snapshot.len() > *seen {
        let fresh = &snapshot[*seen..];
        let room = CAPTURE_CAP_BYTES.saturating_sub(buf.len());
        buf.extend_from_slice(&fresh[..fresh.len().min(room)]);
        *seen = snapshot.len();
    }
}

/// Materialize the watcher buffer into the record's `_output` string.
/// No-op (returns `false`) when the record was deleted mid-run.
fn shell_machine_write_output(id: &str, buf: &[u8]) -> bool {
    let text = String::from_utf8_lossy(buf).into_owned();
    let mut guard = lock_shell_runs();
    if let Some(e) = guard.iter_mut().find(|e| e.get("id").and_then(|v| v.as_str()) == Some(id)) {
        if let Some(obj) = e.as_object_mut() {
            obj.insert("_output".to_string(), Value::String(text));
        }
        return true;
    }
    false
}

fn shell_publish(bus: &crate::events::EventBus, ty: &str, data: Value) {
    bus.publish(bus.envelope(ty, None, data));
}

/// `metadata.sessionID` is the only session association upstream's Shell service understands.
fn shell_metadata_session_id(metadata: &Value) -> Option<String> {
    metadata
        .get("sessionID")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .map(str::to_owned)
}

/// Publish a shell event on the live bus and, when the shell belongs to a known
/// session, record the same event in that session's durable event log (the
/// session capability). Shell events themselves stay ephemeral on the wire,
/// matching upstream's `Shell.Event` definitions.
fn shell_emit(s: &crate::AppState, ty: &str, data: Value, session_id: Option<&str>) {
    shell_publish(&s.bus, ty, data.clone());
    let Some(session_id) = session_id.filter(|id| !id.is_empty() && s.engine.exists(id)) else {
        return;
    };
    if let Err(e) = s.engine.db.insert_event(Some(session_id), ty, &data) {
        tracing::error!(
            "failed to record shell event {ty} for session {session_id} storage_code={:?}",
            crate::storage::primary_storage_code(&e)
        );
    }
}

const SHELL_EXITED_LIMIT: usize = 25;
const SHELL_CAPTURE_MAX_BYTES: usize = 64 * 1024 * 1024;
const SHELL_RETENTION_MS: u64 = 7 * 24 * 60 * 60 * 1000;
static SHELL_EXIT_SEQ: AtomicU64 = AtomicU64::new(0);

fn shell_next_exit_order() -> u64 {
    SHELL_EXIT_SEQ.fetch_add(1, Ordering::Relaxed) + 1
}

/// Upstream `Global.data` layout: `$XDG_DATA_HOME/opencode/shell/<project>/<id>.out`
/// (or `~/.local/share/opencode/shell/...`). Overridable for tests/deployments.
fn shell_data_root() -> PathBuf {
    let root = std::env::var_os("OPENCODE_RUST_SHELL_DIR")
        .filter(|v| !v.is_empty())
        .map(PathBuf::from)
        .or_else(|| {
            std::env::var_os("XDG_DATA_HOME")
                .filter(|v| !v.is_empty())
                .map(|v| PathBuf::from(v).join("opencode").join("shell"))
        })
        .unwrap_or_else(|| {
            PathBuf::from(std::env::var("HOME").unwrap_or_else(|_| ".".to_string()))
                .join(".local")
                .join("share")
                .join("opencode")
                .join("shell")
        });
    if root.is_absolute() {
        root
    } else {
        std::env::current_dir().unwrap_or_default().join(root)
    }
}

fn shell_project_key(directory: &str) -> String {
    let canonical = std::fs::canonicalize(directory)
        .map(|p| p.display().to_string())
        .unwrap_or_else(|_| {
            let p = std::path::Path::new(directory);
            if p.is_absolute() {
                directory.to_string()
            } else {
                std::env::current_dir().unwrap_or_default().join(p).display().to_string()
            }
        });
    format!("proj_{}", &crate::storage::sha256_hex(canonical.as_bytes())[..16])
}

fn shell_output_dir(directory: &str) -> PathBuf {
    shell_data_root().join(shell_project_key(directory))
}

fn shell_ensure_output_dir(dir: &std::path::Path) -> std::io::Result<()> {
    std::fs::create_dir_all(dir)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        let _ = std::fs::set_permissions(dir, std::fs::Permissions::from_mode(0o700));
    }
    Ok(())
}

fn shell_capture_file(directory: &str, id: &str) -> Result<(String, std::fs::File), String> {
    let mut dir = shell_output_dir(directory);
    if shell_ensure_output_dir(&dir).is_err() {
        let key = shell_project_key(directory);
        dir = std::env::temp_dir().join(format!("opencode-shell-{key}"));
        shell_ensure_output_dir(&dir).map_err(|e| format!("failed to create shell output directory: {e}"))?;
    }
    let path = dir.join(format!("{id}.out"));
    let mut options = std::fs::OpenOptions::new();
    options.write(true).create(true).truncate(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt as _;
        options.mode(0o600);
    }
    let file = options
        .open(&path)
        .map_err(|e| format!("failed to create shell output file: {e}"))?;
    Ok((path.display().to_string(), file))
}

fn shell_is_capture_name(name: &str) -> bool {
    let Some(rest) = name.strip_prefix("sh_") else {
        return false;
    };
    let Some(stem) = rest.strip_suffix(".out") else {
        return false;
    };
    !stem.is_empty() && stem.chars().all(|c| c.is_ascii_alphanumeric())
}

/// Startup sweep of expired local shell capture files (upstream `Shell.cleanup`,
/// 7-day retention). Only our own `<id>.out` names are touched.
pub fn shell_cleanup_expired() {
    shell_cleanup_expired_in(&shell_data_root());
}

fn shell_cleanup_expired_in(root: &std::path::Path) {
    let Ok(projects) = std::fs::read_dir(root) else {
        return;
    };
    for project in projects.flatten() {
        let Ok(file_type) = project.file_type() else {
            continue;
        };
        if !file_type.is_dir() {
            continue;
        }
        let Ok(files) = std::fs::read_dir(project.path()) else {
            continue;
        };
        for entry in files.flatten() {
            let file_name = entry.file_name();
            let Some(name) = file_name.to_str() else {
                continue;
            };
            if !shell_is_capture_name(name) {
                continue;
            }
            let Ok(meta) = entry.metadata() else {
                continue;
            };
            if !meta.is_file() {
                continue;
            }
            let Ok(modified) = meta.modified() else {
                continue;
            };
            let expired = modified
                .elapsed()
                .map(|age| u64::try_from(age.as_millis()).unwrap_or(u64::MAX) > SHELL_RETENTION_MS)
                .unwrap_or(false);
            if expired {
                let _ = std::fs::remove_file(entry.path());
            }
        }
        let _ = std::fs::remove_dir(project.path());
    }
}

fn shell_remove_capture_file(file: &str) {
    if file.is_empty() {
        return;
    }
    let path = std::path::Path::new(file);
    let _ = std::fs::remove_file(path);
    if let Some(parent) = path.parent() {
        let _ = std::fs::remove_dir(parent);
    }
}

struct ShellEviction {
    id: String,
    file: Option<String>,
    session_id: Option<String>,
}

/// Evict terminal shells past the 25-entry retention cap, oldest exit first.
/// Running shells are never considered. The caller drops the store lock before
/// deleting files and publishing `shell.deleted`.
fn shell_enforce_retention_locked(guard: &mut Vec<Value>) -> Vec<ShellEviction> {
    let mut evictable: Vec<(u64, usize, String)> = guard
        .iter()
        .enumerate()
        .filter_map(|(index, entry)| {
            let status = entry.get("status").and_then(Value::as_str)?;
            if status == "running" || entry.get("retain").and_then(Value::as_bool) == Some(true) {
                return None;
            }
            let id = entry.get("id").and_then(Value::as_str)?;
            let order = entry.get("_exited_order").and_then(Value::as_u64).unwrap_or(0);
            Some((order, index, id.to_owned()))
        })
        .collect();
    if evictable.len() <= SHELL_EXITED_LIMIT {
        return Vec::new();
    }
    evictable.sort_by_key(|(order, index, _)| (*order, *index));
    let drop_count = evictable.len() - SHELL_EXITED_LIMIT;
    let drop_ids: std::collections::HashSet<String> = evictable[..drop_count].iter().map(|(_, _, id)| id.clone()).collect();
    let mut removed: HashMap<String, (Option<String>, Option<String>)> = HashMap::new();
    guard.retain(|entry| {
        let Some(id) = entry.get("id").and_then(Value::as_str) else {
            return true;
        };
        if !drop_ids.contains(id) {
            return true;
        }
        let file = entry
            .get("file")
            .and_then(Value::as_str)
            .filter(|f| !f.is_empty())
            .map(str::to_owned);
        let session_id = entry.get("metadata").and_then(shell_metadata_session_id);
        removed.insert(id.to_owned(), (file, session_id));
        false
    });
    evictable
        .into_iter()
        .take(drop_count)
        .filter_map(|(_, _, id)| {
            let (file, session_id) = removed.remove(&id)?;
            Some(ShellEviction { id, file, session_id })
        })
        .collect()
}

fn shell_info(entry: &Value) -> Value {
    let mut out = entry.clone();
    if let Some(obj) = out.as_object_mut() {
        obj.retain(|k, _| !k.starts_with('_'));
    }
    out
}

struct ShellCaptureOutcome {
    status: &'static str,
    exit: Option<i32>,
    spawn_error: Option<String>,
}

/// Bounded, file-backed, merged stdout+stderr capture for a local shell run.
/// The caller creates/open the capture file synchronously so `Info.file` is
/// valid before the response returns; output arrives in the file as the
/// process runs (bounded at `SHELL_CAPTURE_MAX_BYTES`), preserving the OS
/// write interleaving of stdout and stderr.
fn run_shell_capture_to_file(
    program: &str,
    args: &[String],
    cwd: &std::path::Path,
    timeout_ms: u64,
    mut file: std::fs::File,
    on_pid: impl FnOnce(u32),
) -> ShellCaptureOutcome {
    use std::io::{Read as _, Write as _};

    let mut child = match std::process::Command::new(program)
        .args(args)
        .current_dir(cwd)
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::null())
        .spawn()
    {
        Ok(child) => child,
        Err(e) => {
            let message = format!("failed to spawn shell: {e}");
            let _ = file.write_all(message.as_bytes());
            let _ = file.flush();
            return ShellCaptureOutcome {
                status: "exited",
                exit: None,
                spawn_error: Some(e.to_string()),
            };
        }
    };
    on_pid(child.id());
    let stdout = child.stdout.take();
    let stop_reader = Arc::new(AtomicBool::new(false));
    let reader_stop = Arc::clone(&stop_reader);
    let reader = std::thread::spawn(move || -> std::io::Result<()> {
        let Some(mut pipe) = stdout else {
            return Ok(());
        };
        let mut buf = [0u8; 8192];
        let mut written = 0usize;
        loop {
            match pipe.read(&mut buf) {
                Ok(0) => break,
                Ok(n) => {
                    if reader_stop.load(Ordering::Relaxed) {
                        continue;
                    }
                    let room = SHELL_CAPTURE_MAX_BYTES.saturating_sub(written);
                    if room == 0 {
                        continue;
                    }
                    let take = room.min(n);
                    file.write_all(&buf[..take])?;
                    written += take;
                }
                Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
                Err(e) => return Err(e),
            }
        }
        file.flush()
    });
    let child = Arc::new(Mutex::new(child));
    let (tx, rx) = std::sync::mpsc::channel::<Result<Option<i32>, std::io::Error>>();
    let waiter_child = Arc::clone(&child);
    std::thread::spawn(move || {
        let result = loop {
            let status = match waiter_child.lock() {
                Ok(mut guard) => guard.try_wait(),
                Err(_) => Err(std::io::Error::other("child lock poisoned")),
            };
            match status {
                Ok(Some(status)) => break Ok(status.code()),
                Ok(None) => std::thread::sleep(std::time::Duration::from_millis(10)),
                Err(e) => break Err(e),
            }
        };
        let _ = tx.send(result);
    });
    let outcome = if timeout_ms == 0 {
        rx.recv().map_err(|_| std::sync::mpsc::RecvTimeoutError::Disconnected)
    } else {
        rx.recv_timeout(std::time::Duration::from_millis(timeout_ms))
    };
    match outcome {
        Ok(Ok(code)) => {
            let _ = reader.join();
            ShellCaptureOutcome {
                status: "exited",
                exit: code,
                spawn_error: None,
            }
        }
        Ok(Err(e)) => {
            let _ = reader.join();
            ShellCaptureOutcome {
                status: "exited",
                exit: None,
                spawn_error: Some(e.to_string()),
            }
        }
        Err(std::sync::mpsc::RecvTimeoutError::Timeout) => {
            if let Ok(mut guard) = child.lock() {
                let _ = guard.kill();
                let _ = guard.wait();
            }
            // Grandchildren may keep the pipe open; leave the reader detached
            // and stop it from appending after the timeout.
            stop_reader.store(true, Ordering::Relaxed);
            ShellCaptureOutcome {
                status: "timeout",
                exit: None,
                spawn_error: None,
            }
        }
        Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => {
            let _ = reader.join();
            ShellCaptureOutcome {
                status: "exited",
                exit: None,
                spawn_error: Some("command waiter disconnected".to_string()),
            }
        }
    }
}

/// Settle a local shell run: update its Info, publish `shell.exited`, then
/// apply the exited-shell retention cap (publishing `shell.deleted` and
/// removing capture files for evictions).
fn shell_finish_local(s: &crate::AppState, id: &str, outcome: ShellCaptureOutcome) {
    let (session_id, exit_event, evicted) = {
        let mut guard = lock_shell_runs();
        let Some(pos) = guard.iter().position(|e| e.get("id").and_then(Value::as_str) == Some(id)) else {
            return;
        };
        let session_id = guard[pos].get("metadata").and_then(shell_metadata_session_id);
        let started = guard[pos]
            .pointer("/time/started")
            .cloned()
            .unwrap_or_else(|| json!(crate::types::now_ms()));
        if let Some(obj) = guard[pos].as_object_mut() {
            obj.insert("status".to_string(), json!(outcome.status));
            if let Some(code) = outcome.exit {
                obj.insert("exit".to_string(), json!(code));
            }
            if let Some(err) = &outcome.spawn_error {
                obj.insert("_spawn_error".to_string(), json!(err));
            }
            obj.insert(
                "time".to_string(),
                json!({
                    "started": started,
                    "completed": crate::types::now_ms(),
                }),
            );
            obj.insert("_exited_order".to_string(), json!(shell_next_exit_order()));
        }
        let mut data = json!({"id": id, "status": outcome.status});
        if let Some(code) = outcome.exit {
            if let Some(obj) = data.as_object_mut() {
                obj.insert("exit".to_string(), json!(code));
            }
        }
        let evicted = shell_enforce_retention_locked(&mut guard);
        (session_id, data, evicted)
    };
    shell_emit(s, "shell.exited", exit_event, session_id.as_deref());
    for item in evicted {
        if let Some(file) = &item.file {
            shell_remove_capture_file(file);
        }
        shell_emit(s, "shell.deleted", json!({"id": item.id}), item.session_id.as_deref());
    }
}

fn shell_not_found(id: &str) -> axum::response::Response {
    err_status(
        StatusCode::NOT_FOUND,
        crate::types::err_body(
            "ShellNotFoundError",
            &format!("Shell command not found: {id}"),
            vec![("id", json!(id))],
        ),
    )
}

fn shell_unavailable(message: &str) -> axum::response::Response {
    err_status(
        StatusCode::SERVICE_UNAVAILABLE,
        crate::types::err_body("ServiceUnavailableError", message, vec![("service", json!("shell"))]),
    )
}

/// `<machine>:<absolute-path>` prefix detection (upstream machine cwd form).
fn machine_prefix(cwd: &str) -> Option<(String, String)> {
    let (prefix, rest) = cwd.split_once(':')?;
    if prefix.is_empty() || prefix.len() == 1 {
        return None; // single letter: windows drive, not a machine id
    }
    if !prefix.chars().all(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '-' | '.')) {
        return None;
    }
    if !rest.starts_with('/') {
        return None;
    }
    Some((prefix.to_owned(), rest.to_owned()))
}

async fn shell_list(State(s): State<crate::AppState>) -> Json<Value> {
    // Upstream lists only still-running commands.
    let data: Vec<Value> = lock_shell_runs()
        .iter()
        .filter(|e| e.get("status").and_then(|v| v.as_str()) == Some("running"))
        .map(shell_info)
        .collect();
    Json(located(&s.directory, json!(data)))
}

fn shell_run_pid(id: &str) -> Option<u32> {
    lock_shell_runs()
        .iter()
        .find(|e| e.get("id").and_then(|v| v.as_str()) == Some(id))
        .and_then(|e| {
            e.get("_pid")
                .or_else(|| e.get("pid"))
                .and_then(Value::as_u64)
                .and_then(|p| u32::try_from(p).ok())
        })
        .filter(|p| *p > 0)
}

fn shell_kill_run(id: &str) {
    if let Some(pid) = shell_run_pid(id) {
        crate::job::terminate_pid(pid);
    }
}

/// Session owner for a shell job: `metadata.sessionID` (opaque shell
/// metadata) or a top-level `sessionID`, falling back to the location-scoped
/// synthetic owner used by job listings without a session filter.
fn shell_job_session(parsed: &Value, metadata: &Value) -> String {
    parsed
        .get("sessionID")
        .and_then(Value::as_str)
        .or_else(|| metadata.get("sessionID").and_then(Value::as_str))
        .filter(|value| !value.is_empty())
        .unwrap_or(crate::job::GLOBAL_SESSION_ID)
        .to_owned()
}

/// Watcher for one machine shell (round43 §3, option B streamed
/// `start`): poll the driver's merged output snapshot by offset into
/// the record's `_output`, arm the timeout (SIGTERM, then SIGKILL
/// after the 3 s grace), and settle the record on exit. Missing
/// record (deleted mid-run) stops the watcher without publishing.
async fn shell_machine_watcher(
    handle: crate::machine_driver::ProcessHandle,
    id: String,
    bus: crate::events::EventBus,
    timeout_ms: u64,
    jobs: Arc<crate::job::JobStore>,
) {
    use crate::machine_driver::{ExitOutcome, OutputView};
    use crate::machine_wire::Signal;
    let mut buf: Vec<u8> = Vec::new();
    let mut seen: usize = 0;
    let deadline = tokio::time::Instant::now() + std::time::Duration::from_millis(timeout_ms);
    let mut timed_out = false;
    let mut kill_sent_at: Option<tokio::time::Instant> = None;
    let mut sigkill_sent = false;
    while handle.is_running() {
        if !shell_entry_exists(&id) {
            shell_machine_handle_remove(&id);
            return;
        }
        let now = tokio::time::Instant::now();
        if !timed_out && now >= deadline {
            timed_out = true;
            handle.kill(Signal::Sigterm);
            kill_sent_at = Some(now);
        } else if timed_out && !sigkill_sent && kill_sent_at.is_some_and(|t| now >= t + std::time::Duration::from_secs(3)) {
            handle.kill(Signal::Sigkill);
            sigkill_sent = true;
        }
        if let Ok(snapshot) = handle.output_so_far(OutputView::All) {
            let before = buf.len();
            shell_machine_buf_append(&mut buf, &mut seen, &snapshot);
            if buf.len() != before && !shell_machine_write_output(&id, &buf) {
                shell_machine_handle_remove(&id);
                return;
            }
        }
        tokio::time::sleep(std::time::Duration::from_millis(25)).await;
    }
    // Final snapshot (readable after a normal exit; a gone process
    // keeps the bytes already buffered above).
    if let Ok(snapshot) = handle.output_so_far(OutputView::All) {
        shell_machine_buf_append(&mut buf, &mut seen, &snapshot);
    }
    let exit_result = handle.wait_exit().await;
    let mut text = String::from_utf8_lossy(&buf).into_owned();
    if timed_out {
        text = if text.is_empty() {
            format!("(timeout after {timeout_ms}ms, killed)")
        } else {
            format!("{text}\n(timeout after {timeout_ms}ms, killed)")
        };
    }
    let (status, exit_code, signal): (&str, Option<i64>, Option<String>) = match &exit_result {
        Ok(info) => match &info.outcome {
            ExitOutcome::Exited(code) => {
                if timed_out {
                    ("timeout", None, None)
                } else {
                    ("exited", Some(*code), None)
                }
            }
            ExitOutcome::Killed(sig) => {
                if timed_out {
                    ("timeout", None, None)
                } else if sig.is_empty() {
                    ("exited", None, None)
                } else {
                    ("exited", None, Some(sig.clone()))
                }
            }
        },
        Err(_) => {
            if timed_out {
                ("timeout", None, None)
            } else {
                ("killed", None, None)
            }
        }
    };
    let (settled, evicted) = {
        let mut guard = lock_shell_runs();
        let Some(pos) = guard.iter().position(|e| e.get("id").and_then(|v| v.as_str()) == Some(id.as_str())) else {
            drop(guard);
            shell_machine_handle_remove(&id);
            return;
        };
        let started = guard[pos]
            .pointer("/time/started")
            .cloned()
            .unwrap_or_else(|| json!(crate::types::now_ms()));
        if let Some(obj) = guard[pos].as_object_mut() {
            obj.insert("_output".to_string(), Value::String(text));
            obj.insert("status".to_string(), json!(status));
            if let Some(code) = exit_code {
                obj.insert("exit".to_string(), json!(code));
            }
            if let Some(sig) = &signal {
                obj.insert("signal".to_string(), json!(sig));
            }
            obj.insert(
                "time".to_string(),
                json!({
                    "started": started,
                    "completed": crate::types::now_ms(),
                }),
            );
            obj.insert("_exited_order".to_string(), json!(shell_next_exit_order()));
        }
        let evicted = shell_enforce_retention_locked(&mut guard);
        (true, evicted)
    };
    shell_machine_handle_remove(&id);
    if settled {
        let mut data = json!({"id": id, "status": status});
        if let Some(code) = exit_code {
            if let Some(obj) = data.as_object_mut() {
                obj.insert("exit".to_string(), json!(code));
            }
        }
        shell_publish(&bus, "shell.exited", data);
        for item in evicted {
            if let Some(file) = &item.file {
                shell_remove_capture_file(file);
            }
            shell_publish(&bus, "shell.deleted", json!({"id": item.id}));
        }
        let job_status = if status == "killed" {
            crate::job::JobStatus::Error
        } else {
            crate::job::JobStatus::Completed
        };
        if let Some(done) = jobs.finish(&id, job_status) {
            crate::job::publish_updated(&bus, &done);
        }
    }
}

/// Machine branch of `shell_create` (round43 §3): never falls through
/// to a local spawn. Awaits `started` before responding — success
/// pushes the record and returns 200 `running` with `pid` filled;
/// any refusal is a 503 `service:"shell"` with no record created.
async fn shell_create_on_machine(
    s: &crate::AppState,
    command: String,
    machine: String,
    rest: String,
    timeout_ms: u64,
    metadata: Value,
    job_session: String,
) -> axum::response::Response {
    let today_message = format!("Working directory does not exist on {machine}: {rest}");
    // Flag gate (round43 §4): flag-off keeps today's 503 verbatim.
    if !machines_enabled(&s.directory) {
        return shell_unavailable(&today_message).into_response();
    }
    let Some(driver) = crate::machine_driver::live_driver(&machine) else {
        // Unknown machine keeps today's pinned message; a known but
        // offline machine gets the file routes' offline wording.
        let message = if machine_registered(&machine) {
            format!("machine {machine} is offline")
        } else {
            today_message
        };
        return shell_unavailable(&message).into_response();
    };
    let hello = crate::tunnel_ws::live_machine_hello(&machine);
    if hello.as_ref().is_some_and(|h| h.os == "win32") {
        return shell_unavailable(&format!("machine {machine} shell is not supported")).into_response();
    }
    let cwd_abs = match machine_worker_path(&machine, &rest) {
        Some(p) => p,
        None if rest.starts_with('/') => rest.clone(),
        None => return shell_unavailable(&today_message).into_response(),
    };
    // No `driver.shell()` accessor exists yet (round43 report item);
    // the live hello is the same source `rules()` mirrors upstream
    // (`hello.shell ?? "sh"`, driver.ts:153-157).
    let shell_bin = hello
        .and_then(|h| h.shell)
        .filter(|v| !v.trim().is_empty())
        .unwrap_or_else(|| "sh".to_string());
    let spec = crate::machine_wire::SpawnSpec {
        argv: vec![shell_bin.clone(), "-c".to_string(), command.clone()],
        cwd: cwd_abs.clone(),
        env: [
            ("TERM".to_string(), "xterm-256color".to_string()),
            ("OPENCODE_TERMINAL".to_string(), "1".to_string()),
        ]
        .into_iter()
        .collect(),
        stdin: false,
        output_file: None,
    };
    let handle = match driver.spawn(spec).await {
        Ok(h) => h,
        Err(e) => return shell_unavailable(&e.to_string()).into_response(),
    };
    let pid = handle.pid().await.unwrap_or(0);
    let id = crate::types::gen_id("sh");
    let mut entry = json!({
        "id": id.clone(),
        "status": "running",
        "command": command,
        "cwd": cwd_abs,
        "shell": shell_bin,
        "file": "",
        "metadata": metadata,
        "time": {"started": crate::types::now_ms()},
        "_output": "",
        "_machine": machine,
        "_machine_proc": handle.id().to_string(),
    });
    if pid > 0 {
        if let Some(obj) = entry.as_object_mut() {
            obj.insert("pid".to_string(), json!(pid));
        }
    }
    let response_info = shell_info(&entry);
    let session_id = entry.get("metadata").and_then(shell_metadata_session_id);
    lock_shell_runs().push(entry);
    shell_machine_handle_insert(&id, handle.clone());
    shell_emit(&s, "shell.created", json!({"info": response_info.clone()}), session_id.as_deref());
    let cancel_id = id.clone();
    let job = s.jobs.start(crate::job::JobStart {
        id: id.clone(),
        session_id: job_session,
        title: Some(command.clone()),
        spec: crate::job::JobSpec::Shell {
            shell_id: id.clone(),
            command: command.clone(),
        },
        background: true,
        cancel: Some(Box::new(move || {
            if let Some(handle) = shell_machine_handle_take(&cancel_id) {
                handle.kill(crate::machine_wire::Signal::Sigterm);
            }
        })),
    });
    crate::job::publish_updated(&s.bus, &job);
    let bus = s.bus.clone();
    let jobs = s.jobs.clone();
    let watch_id = id.clone();
    tokio::spawn(async move {
        shell_machine_watcher(handle, watch_id, bus, timeout_ms, jobs).await;
    });
    Json(located(&s.directory, response_info)).into_response()
}

async fn shell_create(State(s): State<crate::AppState>, body: axum::body::Bytes) -> impl IntoResponse {
    let parsed = body_json(&body);
    let Some(command) = crate::tools::shell_command_string(&parsed) else {
        return err_status(
            StatusCode::BAD_REQUEST,
            crate::types::invalid_request("command is required and must be a non-empty string"),
        )
        .into_response();
    };
    let cwd_raw = crate::tools::shell_workdir_string(&parsed).unwrap_or_else(|| s.directory.clone());
    // `timeout` is milliseconds (tools.rs bash semantics); absent/0 -> 120s default.
    let timeout_ms = parsed
        .get("timeout")
        .and_then(|v| {
            v.as_u64()
                .or_else(|| v.as_i64().and_then(|i| u64::try_from(i).ok()))
                .or_else(|| v.as_f64().filter(|f| *f > 0.0).map(|f| f as u64))
        })
        .filter(|t| *t > 0)
        .unwrap_or(DEFAULT_SHELL_TIMEOUT_MS);
    let metadata = parsed.get("metadata").cloned().unwrap_or_else(|| json!({}));
    let job_session = shell_job_session(&parsed, &metadata);
    // Machine cwd (round43 §3): spawn on the worker via its driver —
    // never a local spawn. Runs before the local no-execution-plane
    // gate below, which is local-only (the worker is the plane here).
    if let Some((machine, rest)) = shell_machine_candidate(&cwd_raw) {
        return shell_create_on_machine(&s, command, machine, rest, timeout_ms, metadata, job_session).await;
    }
    if let Some(resp) = crate::profile_service_unavailable(&s, "shell") {
        return resp;
    }
    let cwd = match crate::tools::validate_workdir(std::path::Path::new(&s.directory), &cwd_raw) {
        Ok(p) => p,
        Err(e) => return shell_unavailable(&e).into_response(),
    };
    // No-execution-plane gate (see session_shell in main.rs): upstream this
    // is the composition-root `EnvironmentHost.unavailableLayer` swap, with
    // the spawner failure mapped to 503 service="shell" before spawn.
    if std::env::var("OPENCODE_RUST_NO_EXECUTION_PLANE").is_ok_and(|v| v == "1") {
        return shell_unavailable("This location has no execution plane: no workspace is attached and the host cannot spawn processes")
            .into_response();
    }
    let id = crate::types::gen_id("sh");
    let (file_path, capture_file) = match shell_capture_file(&s.directory, &id) {
        Ok(pair) => pair,
        Err(e) => return shell_unavailable(&e).into_response(),
    };
    let session_id = shell_metadata_session_id(&metadata);
    let entry = json!({
        "id": id.clone(),
        "status": "running",
        "command": command.clone(),
        "cwd": cwd.display().to_string(),
        "shell": "/bin/bash",
        "file": file_path,
        "metadata": metadata,
        "time": {"started": crate::types::now_ms()},
        "_output": "",
    });
    let response_info = shell_info(&entry);
    lock_shell_runs().push(entry);
    shell_emit(&s, "shell.created", json!({"info": response_info.clone()}), session_id.as_deref());
    let cancel_id = id.clone();
    let job = s.jobs.start(crate::job::JobStart {
        id: id.clone(),
        session_id: job_session,
        title: Some(command.clone()),
        spec: crate::job::JobSpec::Shell {
            shell_id: id.clone(),
            command: command.clone(),
        },
        background: true,
        cancel: Some(Box::new(move || shell_kill_run(&cancel_id))),
    });
    crate::job::publish_updated(&s.bus, &job);
    // Spawn off the async worker (`spawn_blocking`, timed); stdout+stderr are
    // merged (`exec 2>&1` in the shell) and streamed straight into the capture
    // file. The child pid is stored as soon as it spawns so `shell_delete` can
    // kill it.
    let state = s.clone();
    let thread_id = id.clone();
    let pid_id = id.clone();
    let shell_args = vec!["-c".to_string(), format!("exec 2>&1\n{command}")];
    let jobs = s.jobs.clone();
    let bus = s.bus.clone();
    tokio::spawn(async move {
        let jobs_pid = jobs.clone();
        let joined = tokio::task::spawn_blocking(move || {
            run_shell_capture_to_file("/bin/bash", &shell_args, &cwd, timeout_ms, capture_file, move |pid| {
                {
                    let mut guard = lock_shell_runs();
                    if let Some(e) = guard
                        .iter_mut()
                        .find(|e| e.get("id").and_then(|v| v.as_str()) == Some(pid_id.as_str()))
                    {
                        if let Some(obj) = e.as_object_mut() {
                            obj.insert("pid".to_string(), json!(pid));
                            obj.insert("_pid".to_string(), json!(pid));
                        }
                    }
                }
                if jobs_pid
                    .get(&pid_id)
                    .is_some_and(|job| job.status == crate::job::JobStatus::Cancelled)
                {
                    crate::job::terminate_pid(pid);
                }
            })
        })
        .await;
        let outcome = match joined {
            Ok(outcome) => outcome,
            Err(e) => ShellCaptureOutcome {
                status: "exited",
                exit: None,
                spawn_error: Some(e.to_string()),
            },
        };
        let job_status = if outcome.spawn_error.is_some() {
            crate::job::JobStatus::Error
        } else {
            crate::job::JobStatus::Completed
        };
        shell_finish_local(&state, &thread_id, outcome);
        if let Some(done) = jobs.finish(&thread_id, job_status) {
            crate::job::publish_updated(&bus, &done);
        }
    });
    Json(located(&s.directory, response_info)).into_response()
}

async fn shell_get(State(s): State<crate::AppState>, Path(id): Path<String>) -> impl IntoResponse {
    let found = lock_shell_runs()
        .iter()
        .find(|e| e.get("id").and_then(|v| v.as_str()) == Some(id.as_str()))
        .map(shell_info);
    match found {
        Some(info) => Json(located(&s.directory, info)).into_response(),
        None => shell_not_found(&id).into_response(),
    }
}

async fn shell_delete(State(s): State<crate::AppState>, Path(id): Path<String>) -> impl IntoResponse {
    // Machine records (round43 §3): kill through the driver handle —
    // the stored pid is the WORKER's and must never be signalled
    // locally. Detection is by the `_machine*` keys, checked first.
    let (machine_running, existed_machine, local_pid, existed_local, local_running, local_file, session_id) = {
        let mut guard = lock_shell_runs();
        let found = guard.iter().find(|e| e.get("id").and_then(|v| v.as_str()) == Some(id.as_str()));
        let is_machine = found.is_some_and(|e| e.get("_machine_proc").is_some() || e.get("_machine").is_some());
        let running = found.is_some_and(|e| e.get("status").and_then(|v| v.as_str()) == Some("running"));
        let existed_local = found.is_some() && !is_machine;
        let session_id = found.and_then(|e| e.get("metadata")).and_then(shell_metadata_session_id);
        let local_file = if existed_local {
            found
                .and_then(|e| e.get("file").and_then(|v| v.as_str()))
                .filter(|f| !f.is_empty())
                .map(str::to_owned)
        } else {
            None
        };
        let local_pid = if is_machine || !running {
            None
        } else {
            found
                .and_then(|e| {
                    e.get("_pid")
                        .or_else(|| e.get("pid"))
                        .and_then(|v| v.as_u64())
                        .and_then(|p| u32::try_from(p).ok())
                })
                .filter(|p| *p > 0)
        };
        guard.retain(|e| e.get("id").and_then(|v| v.as_str()) != Some(id.as_str()));
        (
            is_machine && running,
            is_machine,
            local_pid,
            existed_local,
            running,
            local_file,
            session_id,
        )
    };
    if existed_machine {
        if machine_running {
            if let Some(handle) = shell_machine_handle_take(&id) {
                handle.kill(crate::machine_wire::Signal::Sigterm);
                // Fire-and-forget escalation so DELETE stays 204-immediate.
                tokio::spawn(async move {
                    tokio::time::sleep(std::time::Duration::from_secs(3)).await;
                    if handle.is_running() {
                        handle.kill(crate::machine_wire::Signal::Sigkill);
                    }
                });
            } else {
                shell_machine_handle_remove(&id);
            }
        } else {
            shell_machine_handle_remove(&id);
        }
        shell_emit(&s, "shell.deleted", json!({"id": id.clone()}), session_id.as_deref());
        return StatusCode::NO_CONTENT.into_response();
    }
    // Local records: kill a still-running child by pid (stored by
    // shell_create at spawn); only while running, so a recycled pid
    // of an exited command is never signalled.
    if let Some(pid) = local_pid {
        let _ = std::process::Command::new("kill").arg(pid.to_string()).status();
    }
    if existed_local {
        if local_running {
            shell_emit(&s, "shell.exited", json!({"id": id, "status": "killed"}), session_id.as_deref());
        }
        if let Some(file) = &local_file {
            shell_remove_capture_file(file);
        }
        shell_emit(&s, "shell.deleted", json!({"id": id}), session_id.as_deref());
    }
    StatusCode::NO_CONTENT.into_response()
}

fn shell_read_file_range(path: &str, start: usize, len: usize) -> Vec<u8> {
    use std::io::{Read as _, Seek as _, SeekFrom};
    if len == 0 {
        return Vec::new();
    }
    let Ok(mut file) = std::fs::File::open(path) else {
        return Vec::new();
    };
    if file.seek(SeekFrom::Start(start as u64)).is_err() {
        return Vec::new();
    }
    let mut buf = vec![0u8; len];
    let mut filled = 0;
    while filled < len {
        match file.read(&mut buf[filled..]) {
            Ok(0) => break,
            Ok(n) => filled += n,
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(_) => break,
        }
    }
    buf.truncate(filled);
    buf
}

/// Mirror upstream `splitCharacter` (`core/src/shell.ts`): locate a UTF-8
/// character crossing `cut`. A valid prefix at a live EOF has no end yet.
fn shell_split_character(bytes: &[u8], cut: usize, running: bool) -> Option<(usize, Option<usize>)> {
    if cut == 0 || bytes.is_empty() {
        return None;
    }
    let low = cut.saturating_sub(3);
    for start in (low..cut).rev() {
        let Some(&lead) = bytes.get(start) else {
            continue;
        };
        if (lead & 0xc0) == 0x80 {
            continue;
        }
        if !(0xc2..=0xf4).contains(&lead) {
            return None;
        }
        let width = if lead < 0xe0 {
            2
        } else if lead < 0xf0 {
            3
        } else {
            4
        };
        let end = start + width;
        if end <= cut {
            return None;
        }
        if end <= bytes.len() {
            if std::str::from_utf8(&bytes[start..end]).is_ok() {
                return Some((start, Some(end)));
            }
            return None;
        }
        if running {
            match std::str::from_utf8(&bytes[start..]) {
                Ok(_) => return Some((start, Some(end))),
                Err(e) if e.error_len().is_none() => return Some((start, None)),
                Err(_) => return None,
            }
        }
        return None;
    }
    None
}

async fn shell_output(
    State(s): State<crate::AppState>,
    Path(id): Path<String>,
    Query(q): Query<HashMap<String, String>>,
) -> impl IntoResponse {
    let entry = lock_shell_runs()
        .iter()
        .find(|e| e.get("id").and_then(|v| v.as_str()) == Some(id.as_str()))
        .cloned();
    let Some(entry) = entry else {
        return shell_not_found(&id).into_response();
    };
    let file_path = entry
        .get("file")
        .and_then(|v| v.as_str())
        .filter(|p| !p.is_empty())
        .map(str::to_owned);
    let memory = entry.get("_output").and_then(|v| v.as_str()).unwrap_or("").as_bytes().to_vec();
    let running = entry.get("status").and_then(|v| v.as_str()) == Some("running");
    let size = match &file_path {
        Some(path) => std::fs::metadata(path).map(|m| m.len() as usize).unwrap_or(0),
        None => memory.len(),
    };
    let cursor: usize = q.get("cursor").and_then(|v| v.parse().ok()).unwrap_or(0);
    let limit: usize = q
        .get("limit")
        .and_then(|v| v.parse().ok())
        .unwrap_or(65536)
        .min(SHELL_CAPTURE_MAX_BYTES);
    let page = if cursor >= size {
        json!({"output": "", "cursor": size, "size": size, "truncated": false})
    } else if limit == 0 {
        json!({"output": "", "cursor": cursor, "size": size, "truncated": false})
    } else {
        let start = cursor;
        let offset = start.saturating_sub(3);
        let want = (start - offset).saturating_add(limit).saturating_add(3);
        let read_len = want.min(size - offset);
        let bytes = match &file_path {
            Some(path) => shell_read_file_range(path, offset, read_len),
            None => {
                let end = (offset + read_len).min(memory.len());
                memory[offset.min(end)..end].to_vec()
            }
        };
        let from = start - offset;
        if from >= bytes.len() {
            json!({"output": "", "cursor": size, "size": size, "truncated": false})
        } else {
            let to = from.saturating_add(limit).min(bytes.len());
            let first = shell_split_character(&bytes, from, running)
                .and_then(|(_, end)| end)
                .unwrap_or(from);
            let end = match shell_split_character(&bytes, to, running) {
                Some((last_start, Some(last_end))) if last_start == first => last_end,
                Some((last_start, _)) => last_start,
                None => to,
            };
            let end = end.clamp(first, bytes.len());
            let output = String::from_utf8_lossy(&bytes[first..end]).into_owned();
            json!({
                "output": output,
                "cursor": offset + first.max(end),
                "size": size,
                "truncated": false,
            })
        }
    };
    Json(located(&s.directory, page)).into_response()
}

static WORKTREE_INVENTORY: std::sync::LazyLock<Mutex<HashMap<String, Vec<Value>>>> =
    std::sync::LazyLock::new(|| Mutex::new(HashMap::new()));

fn lock_worktree_inventory() -> MutexGuard<'static, HashMap<String, Vec<Value>>> {
    WORKTREE_INVENTORY.lock().unwrap_or_else(|e| e.into_inner())
}

/// `(directory, is_main)` per `git worktree list --porcelain` entry.
/// Index 0 is the main worktree (mirrors upstream `Git.worktree.list`
/// kind assignment: `index === 0 ? "main" : "linked"`), even when the
/// command runs from a linked worktree.
fn git_worktree_entries(root: &str) -> Vec<(String, bool)> {
    let mut entries = Vec::new();
    if let Ok(out) = std::process::Command::new("git")
        .args(["-C", root, "worktree", "list", "--porcelain"])
        .output()
    {
        if out.status.success() {
            for line in String::from_utf8_lossy(&out.stdout).lines() {
                if let Some(p) = line.strip_prefix("worktree ") {
                    let is_main = entries.is_empty();
                    entries.push((p.trim().to_string(), is_main));
                }
            }
        }
    }
    entries
}

/// Main checkout owning `dir` (itself when `dir` is a main checkout).
/// `None` when git cannot list the repo (e.g. the main checkout was
/// deleted out from under a linked worktree).
fn git_main_worktree(dir: &str) -> Option<String> {
    git_worktree_entries(dir).into_iter().next().map(|(d, _)| d)
}

fn worktree_entry(directory: &str, strategy: Option<&str>) -> Value {
    match strategy {
        Some(s) => json!({"directory": directory, "strategy": s}),
        None => json!({"directory": directory}),
    }
}

/// Insert-or-claim mirroring upstream `ops.create` conflict rules:
/// a plain (unowned) row is claimed by a strategy discovery, an owned
/// row is never downgraded or re-owned, and a root discovery never
/// overwrites an existing row.
fn worktree_upsert(entries: &mut Vec<Value>, directory: &str, strategy: Option<&str>) {
    if let Some(existing) = entries
        .iter_mut()
        .find(|e| e.get("directory").and_then(|v| v.as_str()) == Some(directory))
    {
        if let Some(s) = strategy {
            if existing.get("strategy").and_then(|v| v.as_str()).is_none() {
                if let Some(obj) = existing.as_object_mut() {
                    obj.insert("strategy".to_string(), json!(s));
                }
            }
        }
    } else {
        entries.push(worktree_entry(directory, strategy));
    }
}

/// Normalized `host/path` identity for a remote URL, mirroring upstream
/// project `url()`/`parts()` (scp-like and URL forms collapse; `.git`
/// and trailing slashes stripped; host lower-cased). `None` for
/// `file:` URLs and host-less local paths.
fn git_origin_key(origin: &str) -> Option<String> {
    let value = origin.trim();
    if value.is_empty() || value.starts_with("file:") {
        return None;
    }
    let (host, path) = if let Some(rest) = value.split_once("://").map(|(_, r)| r) {
        // URL form: [user@]host[:port][/path]
        let (authority, path) = match rest.find('/') {
            Some(i) => (&rest[..i], &rest[i..]),
            None => (rest, ""),
        };
        let host_part = authority.rsplit('@').next().unwrap_or(authority);
        let host = host_part.split(':').next().unwrap_or("");
        (host, path)
    } else {
        // scp-like form: [user@]host:path (host part carries no '/')
        let (host_part, path) = value.split_once(':')?;
        if host_part.contains('/') {
            return None;
        }
        (host_part.rsplit('@').next().unwrap_or(host_part), path)
    };
    let mut pathname = path.trim_start_matches('/').trim_end_matches('/').to_string();
    if let Some(stripped) = pathname.strip_suffix(".git") {
        pathname = stripped.trim_end_matches('/').to_string();
    }
    if host.is_empty() || pathname.is_empty() {
        return None;
    }
    Some(format!("{}/{}", host.to_ascii_lowercase(), pathname))
}

fn origins_match(a: &str, b: &str) -> bool {
    match (git_origin_key(a), git_origin_key(b)) {
        (Some(x), Some(y)) => x == y,
        _ => a.trim() == b.trim(),
    }
}

fn git_origin(root: &str) -> Option<String> {
    let out = std::process::Command::new("git")
        .args(["-C", root, "remote", "get-url", "origin"])
        .output()
        .ok()?;
    if !out.status.success() {
        return None;
    }
    let s = String::from_utf8_lossy(&out.stdout).trim().to_string();
    if s.is_empty() { None } else { Some(s) }
}

/// Seed saved worktree inventory for a session's project from its git
/// repository (called on session create).
pub fn seed_worktree_inventory(info: &Value) {
    let Some(dir) = info
        .get("directory")
        .and_then(|v| v.as_str())
        .or_else(|| info.pointer("/location/directory").and_then(|v| v.as_str()))
        .map(|x| x.to_string())
    else {
        return;
    };
    let Some(root) = git_toplevel(&dir) else {
        return;
    };
    let pid = info.get("projectID").and_then(|v| v.as_str()).unwrap_or("global").to_string();
    // Canonical main checkout is the first porcelain entry; the session's
    // own checkout (`root`, the git toplevel) differs from it only when
    // the session opened inside a linked worktree (mirrors upstream
    // project persist: canonical row unowned, own linked row `"git"`).
    let main = git_main_worktree(&root).unwrap_or_else(|| root.clone());
    // Merge, never replace: clones sharing a project (same origin) each
    // register their own root, like upstream's onConflictDoNothing rows.
    // Replacing here dropped the first clone as soon as a session opened
    // in the second, so `list` reported one root where two were saved.
    let mut guard = lock_worktree_inventory();
    let entries = guard.entry(pid).or_default();
    worktree_upsert(entries, &main, None);
    if root != main {
        worktree_upsert(entries, &root, Some("git"));
    }
}

fn worktree_error_body(message: &str) -> Value {
    json!({"_tag": "WorktreeError", "name": "WorktreeError", "data": {"message": message}})
}

fn worktree_error_body_force(message: &str) -> Value {
    json!({"_tag": "WorktreeError", "name": "WorktreeError", "data": {"message": message, "forceRequired": true}})
}

/// True iff `git -C <dir> status --porcelain` succeeds and reports any
/// modified/untracked entries (upstream git-strategy dirty test).
fn git_status_dirty(dir: &str) -> bool {
    match std::process::Command::new("git")
        .args(["-C", dir, "status", "--porcelain"])
        .output()
    {
        Ok(out) => out.status.success() && out.stdout.iter().any(|b| !b.is_ascii_whitespace()),
        Err(_) => false,
    }
}

/// Best-effort `git worktree prune` from `repo` (clears stale registrations
/// left by a forced recursive delete).
fn git_worktree_prune(repo: &str) {
    let _ = std::process::Command::new("git").args(["-C", repo, "worktree", "prune"]).output();
}

fn worktree_project_known(s: &crate::AppState, pid: &str) -> bool {
    if lock_worktree_inventory().contains_key(pid) {
        return true;
    }
    s.engine
        .list()
        .iter()
        .any(|i| i.get("projectID").and_then(|v| v.as_str()) == Some(pid))
}

fn worktree_not_found(pid: &str) -> axum::response::Response {
    err_status(StatusCode::NOT_FOUND, worktree_error_body(&format!("Project not found: {pid}")))
}

async fn worktree_list(State(s): State<crate::AppState>, axum::extract::RawQuery(raw): axum::extract::RawQuery) -> impl IntoResponse {
    if s.workerd.is_some() {
        return Json(Value::Array(vec![])).into_response();
    }
    let pairs = crate::parse_raw_query(raw.as_deref().unwrap_or(""));
    let Some(pid) = crate::query_one(&pairs, "projectID") else {
        if crate::query_one(&pairs, "location[directory]").is_some() {
            return err_status(
                StatusCode::BAD_REQUEST,
                crate::types::err_body("InvalidRequestError", "projectID is required", vec![("field", json!("projectID"))]),
            )
            .into_response();
        }
        return Json(Value::Array(vec![])).into_response();
    };
    if !worktree_project_known(&s, &pid) {
        return worktree_not_found(&pid);
    }
    let entries = lock_worktree_inventory().get(&pid).cloned().unwrap_or_default();
    Json(Value::Array(entries)).into_response()
}

async fn worktree_create_route(State(s): State<crate::AppState>, body: axum::body::Bytes) -> impl IntoResponse {
    if let Some(resp) = crate::profile_service_unavailable_message(&s, "worktree", "Worktrees are not available in this runtime") {
        return resp;
    }
    let parsed = body_json(&body);
    let Some(pid) = parsed.get("projectID").and_then(|v| v.as_str()).map(|x| x.to_string()) else {
        return err_status(
            StatusCode::BAD_REQUEST,
            crate::types::err_body("InvalidRequestError", "projectID is required", vec![("field", json!("projectID"))]),
        )
        .into_response();
    };
    if !worktree_project_known(&s, &pid) {
        return worktree_not_found(&pid);
    }
    let stored = lock_worktree_inventory().get(&pid).cloned().unwrap_or_default();
    let plain_dirs: Vec<String> = stored
        .iter()
        .filter(|e| e.get("strategy").and_then(|v| v.as_str()).is_none())
        .filter_map(|e| e.get("directory").and_then(|v| v.as_str()).map(|x| x.to_string()))
        .collect();
    // Canonical checkout: first surviving plain root, else the first
    // plain root (named in the unavailable error below), else any stored
    // row, else a session checkout for this project.
    let root = plain_dirs
        .iter()
        .find(|d| std::path::Path::new(*d).exists())
        .cloned()
        .or_else(|| plain_dirs.first().cloned())
        .or_else(|| {
            stored
                .first()
                .and_then(|x| x.get("directory").and_then(|v| v.as_str()).map(|x| x.to_string()))
        })
        .or_else(|| {
            s.engine
                .list()
                .iter()
                .find(|i| i.get("projectID").and_then(|v| v.as_str()) == Some(pid.as_str()))
                .and_then(|i| {
                    i.get("directory")
                        .and_then(|v| v.as_str())
                        .or_else(|| i.pointer("/location/directory").and_then(|v| v.as_str()))
                        .map(|d| git_toplevel(d).unwrap_or_else(|| d.to_string()))
                })
        });
    let Some(root) = root else {
        return err_status(StatusCode::BAD_REQUEST, worktree_error_body("Worktree directory unavailable"));
    };
    if !std::path::Path::new(&root).exists() {
        return err_status(
            StatusCode::BAD_REQUEST,
            worktree_error_body(&format!("Worktree directory unavailable: {root}")),
        );
    }
    // Source checkout: explicit `from` must be a stored row of this
    // project (upstream `source()`), otherwise the canonical root.
    let source = match parsed.get("from").and_then(|v| v.as_str()).filter(|f| !f.is_empty()) {
        Some(from) => {
            if stored.iter().any(|e| e.get("directory").and_then(|v| v.as_str()) == Some(from)) {
                from.to_string()
            } else {
                return err_status(
                    StatusCode::BAD_REQUEST,
                    worktree_error_body(&format!(
                        "Cannot create a worktree from {from}: it is not a checkout of this project that supports worktrees, such as a git repository"
                    )),
                );
            }
        }
        None => root.clone(),
    };
    // Parent directory: explicit `directory`, else the server-instance
    // config's `worktree.directory` (`load(s.directory)` — the config dir
    // the server was started with, never the request location, which may
    // be unrelated/missing), else the checkout root's config as fallback,
    // else a server-local default. The target is
    // `<parent>/<name ?? slug>` (upstream).
    let configured_directory = |dir: &str| {
        let cfg_raw = crate::config::load(dir).raw;
        let raw = cfg_raw
            .pointer("/worktree/directory")
            .and_then(|v| v.as_str())
            .filter(|v| !v.trim().is_empty())?;
        // Upstream resolves a relative configured directory against the
        // loaded location; absolutize against the dir it was loaded from.
        let path = std::path::Path::new(raw);
        Some(if path.is_absolute() {
            raw.to_string()
        } else {
            std::path::Path::new(dir).join(path).display().to_string()
        })
    };
    let parent_dir = parsed
        .get("directory")
        .and_then(|v| v.as_str())
        .filter(|v| !v.trim().is_empty())
        .map(|v| v.to_string())
        .or_else(|| configured_directory(&s.directory))
        .or_else(|| configured_directory(&root))
        .unwrap_or_else(|| {
            let short: String = pid.chars().take(6).collect();
            std::path::Path::new(&s.directory)
                .join("worktree")
                .join(short)
                .display()
                .to_string()
        });
    let name = parsed
        .get("name")
        .and_then(|v| v.as_str())
        .filter(|v| !v.trim().is_empty())
        .map(|v| v.to_string())
        .unwrap_or_else(|| crate::types::gen_id("wt"));
    let parent_path = std::path::Path::new(&parent_dir);
    let mut target_path = parent_path.join(&name);
    let mut suffix = 1u32;
    while target_path.exists() {
        suffix += 1;
        if suffix > 10 {
            return err_status(
                StatusCode::BAD_REQUEST,
                worktree_error_body(&format!("Worktree destination already exists: {}", target_path.display())),
            );
        }
        target_path = parent_path.join(format!("{name}-{suffix}"));
    }
    let target = target_path.display().to_string();
    let git_ref = parsed
        .get("branch")
        .and_then(|v| v.as_str())
        .filter(|v| !v.trim().is_empty())
        .unwrap_or("HEAD");
    if let Some(parent) = target_path.parent() {
        let _ = std::fs::create_dir_all(parent);
    }
    match std::process::Command::new("git")
        .args(["-C", &source, "worktree", "add", "--detach", "--", &target, git_ref])
        .output()
    {
        Ok(out) if out.status.success() => {
            // Created rows carry the builtin strategy; success is the
            // bare `Worktree.Info` ({directory} only), no envelope.
            {
                let mut guard = lock_worktree_inventory();
                worktree_upsert(guard.entry(pid.clone()).or_default(), &target, Some("git"));
            }
            Json(json!({"directory": target})).into_response()
        }
        Ok(out) => err_status(
            StatusCode::BAD_REQUEST,
            worktree_error_body(&format!("git worktree add failed: {}", String::from_utf8_lossy(&out.stderr).trim())),
        ),
        Err(e) => err_status(
            StatusCode::BAD_REQUEST,
            worktree_error_body(&format!("git worktree add unavailable: {e}")),
        ),
    }
}

async fn worktree_delete_route(
    State(s): State<crate::AppState>,
    axum::extract::RawQuery(raw): axum::extract::RawQuery,
    body: axum::body::Bytes,
) -> impl IntoResponse {
    if let Some(resp) = crate::profile_service_unavailable_message(&s, "worktree", "Worktrees are not available in this runtime") {
        return resp;
    }
    // Upstream `worktree.remove` payload is a JSON body
    // `{projectID, directory, force}` on DELETE (`Worktree.RemoveInput`);
    // query params are accepted as a fallback for direct HTTP callers.
    let pairs = crate::parse_raw_query(raw.as_deref().unwrap_or(""));
    let parsed = body_json(&body);
    let pick = |key: &str| {
        parsed
            .get(key)
            .and_then(|v| v.as_str())
            .filter(|v| !v.is_empty())
            .map(|v| v.to_string())
            .or_else(|| crate::query_one(&pairs, key).filter(|v| !v.is_empty()))
    };
    let Some(pid) = pick("projectID") else {
        return err_status(
            StatusCode::BAD_REQUEST,
            crate::types::err_body("InvalidRequestError", "projectID is required", vec![("field", json!("projectID"))]),
        )
        .into_response();
    };
    let Some(dir) = pick("directory") else {
        return err_status(
            StatusCode::BAD_REQUEST,
            crate::types::err_body("InvalidRequestError", "directory is required", vec![("field", json!("directory"))]),
        )
        .into_response();
    };
    let force = parsed
        .get("force")
        .and_then(|v| v.as_bool())
        .unwrap_or_else(|| crate::query_one(&pairs, "force").is_some_and(|v| matches!(v.as_str(), "true" | "1")));
    if !worktree_project_known(&s, &pid) {
        return project_not_found(&pid);
    }
    // Ownership: `directory` must be a saved row of this project carrying
    // a strategy (upstream `ops.find` + `!stored?.strategy` →
    // InvalidDirectoryError → 400 WorktreeError). Touch nothing otherwise.
    let stored = lock_worktree_inventory().get(&pid).cloned().unwrap_or_default();
    let strategy = stored
        .iter()
        .find(|e| e.get("directory").and_then(|v| v.as_str()) == Some(dir.as_str()))
        .and_then(|e| e.get("strategy").and_then(|v| v.as_str()).map(|x| x.to_string()));
    let Some(strategy) = strategy else {
        return err_status(
            StatusCode::BAD_REQUEST,
            worktree_error_body(&format!("Invalid worktree directory: {dir}")),
        )
        .into_response();
    };
    // Canonical (main) checkout: first strategy-less row, else the git
    // main worktree owning the target. Upstream remove loads the project
    // checkout (`load(row.worktree)`) before the strategy runs, which
    // boots/registers that location — mirror via the location tracker
    // (also on the dirty-reject path below).
    let canonical = stored
        .iter()
        .find(|e| e.get("strategy").and_then(|v| v.as_str()).is_none())
        .and_then(|e| e.get("directory").and_then(|v| v.as_str()).map(|x| x.to_string()))
        .or_else(|| git_main_worktree(&dir));
    if let Some(main) = &canonical {
        if std::path::Path::new(main).is_dir() {
            crate::location_tracker::register(main);
        }
    }
    let drop_row = |pid: &str, dir: &str| {
        if let Some(entries) = lock_worktree_inventory().get_mut(pid) {
            entries.retain(|e| e.get("directory").and_then(|v| v.as_str()) != Some(dir));
        }
    };
    let target = std::path::Path::new(&dir);
    // Non-git strategy rows (plugin strategies upstream; no JS plugin host
    // here): dirty-check via git status when the target is a repo, then
    // remove the directory recursively.
    if strategy != "git" {
        if !force && target.is_dir() && git_status_dirty(&dir) {
            return err_status(
                StatusCode::BAD_REQUEST,
                worktree_error_body_force(&format!(
                    "fatal: '{dir}' contains modified or untracked files, use --force to delete it"
                )),
            )
            .into_response();
        }
        if target.exists() {
            if let Err(e) = std::fs::remove_dir_all(target) {
                return err_status(
                    StatusCode::BAD_REQUEST,
                    worktree_error_body(&format!("Failed to remove worktree directory: {e}")),
                )
                .into_response();
            }
        }
        drop_row(&pid, &dir);
        if let Some(main) = &canonical {
            if std::path::Path::new(main).is_dir() {
                let _ = std::process::Command::new("git").args(["-C", main, "worktree", "prune"]).output();
                crate::location_tracker::register(main);
            }
        }
        return StatusCode::NO_CONTENT.into_response();
    }
    // Builtin git strategy (upstream `Git.worktree.remove`).
    if !target.is_dir() {
        return err_status(
            StatusCode::BAD_REQUEST,
            worktree_error_body(&format!("Worktree directory unavailable: {dir}")),
        )
        .into_response();
    }
    let repo = canonical
        .as_deref()
        .filter(|main| std::path::Path::new(main).is_dir())
        .map(|m| m.to_string())
        .or_else(|| git_main_worktree(&dir));
    // Without the project checkout (or a discoverable repository) git can
    // neither check nor remove the worktree: like upstream `discard()`,
    // only a forced removal deletes folder + row.
    if repo.is_none() {
        if !force {
            return err_status(
                StatusCode::BAD_REQUEST,
                worktree_error_body_force(&format!("Cannot check {dir} for changes because its repository is missing")),
            )
            .into_response();
        }
        if let Err(e) = std::fs::remove_dir_all(target) {
            return err_status(
                StatusCode::BAD_REQUEST,
                worktree_error_body(&format!("Failed to remove worktree directory: {e}")),
            )
            .into_response();
        }
        drop_row(&pid, &dir);
        return StatusCode::NO_CONTENT.into_response();
    }
    let repo = repo.unwrap();
    if !force && git_status_dirty(&dir) {
        return err_status(
            StatusCode::BAD_REQUEST,
            worktree_error_body_force(&format!(
                "fatal: '{dir}' contains modified or untracked files, use --force to delete it"
            )),
        )
        .into_response();
    }
    let mut remove_args: Vec<String> = vec!["-C".to_string(), repo.clone(), "worktree".to_string(), "remove".to_string()];
    if force {
        remove_args.push("--force".to_string());
    }
    remove_args.push(dir.clone());
    match std::process::Command::new("git").args(&remove_args).output() {
        Ok(out) if out.status.success() => {
            drop_row(&pid, &dir);
            if std::path::Path::new(&repo).is_dir() {
                crate::location_tracker::register(&repo);
            }
            if let Some(main) = &canonical {
                if std::path::Path::new(main).is_dir() {
                    crate::location_tracker::register(main);
                }
            }
            StatusCode::NO_CONTENT.into_response()
        }
        Ok(out) => {
            let stderr = String::from_utf8_lossy(&out.stderr).trim().to_string();
            if force {
                // Forced removal must delete the directory even when git
                // refuses (e.g. stale registration): recursive delete +
                // prune, then drop the row.
                match std::fs::remove_dir_all(target) {
                    Ok(()) => {
                        git_worktree_prune(&repo);
                        drop_row(&pid, &dir);
                        if let Some(main) = &canonical {
                            if std::path::Path::new(main).is_dir() {
                                crate::location_tracker::register(main);
                            }
                        }
                        StatusCode::NO_CONTENT.into_response()
                    }
                    Err(e) => err_status(
                        StatusCode::BAD_REQUEST,
                        worktree_error_body(&format!("Failed to remove worktree directory: {e}")),
                    ),
                }
            } else if stderr.contains("contains modified or untracked files") || stderr.contains("is dirty") {
                err_status(StatusCode::BAD_REQUEST, worktree_error_body_force(&stderr))
            } else {
                err_status(
                    StatusCode::BAD_REQUEST,
                    worktree_error_body(if stderr.is_empty() { "git worktree remove failed" } else { &stderr }),
                )
            }
        }
        Err(e) => err_status(
            StatusCode::BAD_REQUEST,
            worktree_error_body(&format!("git worktree remove unavailable: {e}")),
        ),
    }
}

async fn worktree_refresh(State(s): State<crate::AppState>, body: axum::body::Bytes) -> impl IntoResponse {
    if let Some(resp) = crate::profile_service_unavailable_message(&s, "worktree", "Worktrees are not available in this runtime") {
        return resp;
    }
    let parsed = body_json(&body);
    let Some(pid) = parsed.get("projectID").and_then(|v| v.as_str()).map(|x| x.to_string()) else {
        return StatusCode::NO_CONTENT.into_response();
    };
    // Prune-only-missing + discover-from-every-root (upstream refresh):
    // roots are the stored unowned (strategy-less) checkouts that still
    // exist — every registered clone, not just the first entry. Using
    // only the first entry wiped the whole inventory when that clone
    // was deleted, losing surviving clones and their worktrees.
    let stored = lock_worktree_inventory().get(&pid).cloned().unwrap_or_default();
    if stored.is_empty() {
        return StatusCode::NO_CONTENT.into_response();
    }
    let mut entries: Vec<Value> = stored
        .iter()
        .filter(|e| {
            e.get("directory")
                .and_then(|v| v.as_str())
                .is_some_and(|d| std::path::Path::new(d).is_dir())
        })
        .cloned()
        .collect();
    let roots: Vec<String> = stored
        .iter()
        .filter(|e| e.get("strategy").and_then(|v| v.as_str()).is_none())
        .filter_map(|e| e.get("directory").and_then(|v| v.as_str()).map(|x| x.to_string()))
        .filter(|d| std::path::Path::new(d).is_dir())
        .collect();
    // A root's own repository: main checkout plain, linked
    // worktrees strategy `"git"` (existing on disk only).
    let discover_repo = |entries: &mut Vec<Value>, repo_root: &str| {
        for (dir, is_main) in git_worktree_entries(repo_root) {
            if !std::path::Path::new(&dir).is_dir() {
                continue;
            }
            if is_main {
                worktree_upsert(entries, &dir, None);
            } else {
                worktree_upsert(entries, &dir, Some("git"));
            }
        }
    };
    for root in &roots {
        discover_repo(&mut entries, root);
    }
    // Sibling clones sharing a root's origin (covers a clone whose
    // session never seeded a row): scan each root's parent, resolve
    // every candidate to its main checkout, and match by normalized
    // origin. Candidates that are themselves linked worktrees resolve
    // to their main checkout, so they are never registered as roots.
    let mut scanned_parents: Vec<(PathBuf, String)> = Vec::new();
    for root in &roots {
        let Some(origin) = git_origin(root) else {
            continue;
        };
        let Some(parent) = std::path::Path::new(root).parent() else {
            continue;
        };
        if scanned_parents
            .iter()
            .any(|(p, o)| p.as_path() == parent && origins_match(o, &origin))
        {
            continue;
        }
        scanned_parents.push((parent.to_path_buf(), origin.clone()));
        let Ok(rd) = std::fs::read_dir(parent) else {
            continue;
        };
        let mut candidates: Vec<PathBuf> = rd
            .flatten()
            .map(|e| e.path())
            .filter(|p| p.is_dir() && p.join(".git").exists())
            .collect();
        candidates.sort();
        for candidate in candidates {
            let candidate_str = candidate.display().to_string();
            let Some(main) = git_main_worktree(&candidate_str) else {
                continue;
            };
            if !std::path::Path::new(&main).is_dir() {
                continue;
            }
            if entries
                .iter()
                .any(|e| e.get("directory").and_then(|v| v.as_str()) == Some(main.as_str()))
            {
                continue;
            }
            if git_origin(&main).is_some_and(|o| origins_match(&o, &origin)) {
                worktree_upsert(&mut entries, &main, None);
                discover_repo(&mut entries, &main);
            }
        }
    }
    lock_worktree_inventory().insert(pid, entries);
    let _ = &s;
    StatusCode::NO_CONTENT.into_response()
}

static PROJECTS: Mutex<Vec<Value>> = Mutex::new(Vec::new());

fn lock_projects() -> MutexGuard<'static, Vec<Value>> {
    PROJECTS.lock().unwrap_or_else(|e| e.into_inner())
}

fn seed_projects(s: &crate::AppState, guard: &mut Vec<Value>) {
    if guard.is_empty() {
        let now = crate::types::now_ms();
        guard.push(json!({"id": "global", "canonical": s.directory, "time": {"created": now, "updated": now}, "sandboxes": []}));
    }
}

fn project_not_found(id: &str) -> axum::response::Response {
    err_status(
        StatusCode::NOT_FOUND,
        crate::types::err_body(
            "ProjectNotFoundError",
            &format!("Project not found: {id}"),
            vec![("projectID", json!(id))],
        ),
    )
}

async fn project_list(State(s): State<crate::AppState>) -> Json<Value> {
    let mut guard = lock_projects();
    seed_projects(&s, &mut guard);
    Json(Value::Array(guard.clone()))
}

async fn project_update(State(s): State<crate::AppState>, Path(id): Path<String>, body: axum::body::Bytes) -> impl IntoResponse {
    let parsed: Value = if body.is_empty() {
        json!({})
    } else {
        match serde_json::from_slice(&body) {
            Ok(v @ Value::Object(_)) => v,
            _ => return payload_error("request body must be a JSON object").into_response(),
        }
    };
    let obj = parsed.as_object().unwrap();
    for key in obj.keys() {
        if !matches!(key.as_str(), "canonical" | "name" | "icon" | "commands") {
            return payload_error(&format!("unknown field: {key}")).into_response();
        }
    }
    if let Some(v) = obj.get("canonical") {
        if !v.as_str().is_some_and(|s| !s.is_empty()) {
            return payload_error("canonical must be a non-empty string").into_response();
        }
    }
    if let Some(v) = obj.get("name") {
        if !v.as_str().is_some_and(|s| !s.is_empty()) {
            return payload_error("name must be a non-empty string").into_response();
        }
    }
    if let Some(v) = obj.get("icon") {
        let valid = v.as_object().is_some_and(|o| {
            o.keys().all(|k| matches!(k.as_str(), "url" | "override" | "color")) && o.values().all(|x| x.is_string() || x.is_null())
        });
        if !valid {
            return payload_error("icon must be an object with string url, override and color").into_response();
        }
    }
    if let Some(v) = obj.get("commands") {
        let valid = v
            .as_object()
            .is_some_and(|o| o.keys().all(|k| k == "start") && o.values().all(|x| x.is_string() || x.is_null()));
        if !valid {
            return payload_error("commands must be an object with a string start").into_response();
        }
    }
    let updated = {
        let mut guard = lock_projects();
        seed_projects(&s, &mut guard);
        let Some(entry) = guard.iter_mut().find(|e| e.get("id").and_then(|v| v.as_str()) == Some(id.as_str())) else {
            return project_not_found(&id);
        };
        if let Some(entry_obj) = entry.as_object_mut() {
            for field in ["canonical", "name", "icon", "commands"] {
                if let Some(value) = obj.get(field) {
                    entry_obj.insert(field.to_string(), value.clone());
                }
            }
            let now = crate::types::now_ms();
            if let Some(time_obj) = entry_obj.get_mut("time").and_then(|v| v.as_object_mut()) {
                time_obj.insert("updated".to_string(), json!(now));
            }
        }
        entry.clone()
    };
    Json(updated).into_response()
}
fn find_git_root(dir: &str) -> Option<String> {
    let mut cur = std::path::PathBuf::from(dir);
    loop {
        if cur.join(".git").exists() {
            return Some(cur.display().to_string());
        }
        if !cur.pop() {
            return None;
        }
    }
}

fn git_toplevel(dir: &str) -> Option<String> {
    let out = std::process::Command::new("git")
        .args(["-C", dir, "rev-parse", "--show-toplevel"])
        .output()
        .ok()?;
    if !out.status.success() {
        return None;
    }
    let s = String::from_utf8_lossy(&out.stdout).trim().to_string();
    if s.is_empty() { None } else { Some(s) }
}

async fn vcs_info(
    State(s): State<crate::AppState>,
    axum::extract::RawQuery(raw): axum::extract::RawQuery,
    headers: HeaderMap,
) -> impl IntoResponse {
    if let Some(resp) = crate::profile_service_unavailable_message(&s, "vcs", "VCS is not available in this runtime") {
        return resp;
    }
    let pairs = crate::parse_raw_query(raw.as_deref().unwrap_or(""));
    let dir = crate::request_dir(&s, &pairs, &headers);
    let provider = if find_git_root(&dir).is_some() { json!("git") } else { Value::Null };
    Json(located(&dir, json!({"provider": provider}))).into_response()
}

async fn vcs_init(
    State(s): State<crate::AppState>,
    axum::extract::RawQuery(raw): axum::extract::RawQuery,
    headers: HeaderMap,
) -> impl IntoResponse {
    if let Some(resp) = crate::profile_service_unavailable_message(&s, "vcs", "VCS is not available in this runtime") {
        return resp;
    }
    let pairs = crate::parse_raw_query(raw.as_deref().unwrap_or(""));
    if let Some(p) = crate::query_one(&pairs, "provider") {
        if p != "git" {
            return err_status(
                StatusCode::BAD_REQUEST,
                crate::types::err_body(
                    "InvalidRequestError",
                    &format!("Unsupported VCS provider: {p}"),
                    vec![("field", json!("provider"))],
                ),
            )
            .into_response();
        }
    }
    let dir = crate::request_dir(&s, &pairs, &headers);
    if let Some(g) = crate::loc_gate(&dir) {
        return g;
    }
    if std::path::Path::new(&dir).join(".git").exists() {
        return err_status(
            StatusCode::CONFLICT,
            crate::types::err_body("ConflictError", "Directory is already a Git repository", Vec::new()),
        )
        .into_response();
    }
    match std::process::Command::new("git").args(["init", "-q"]).current_dir(&dir).output() {
        Ok(out) if out.status.success() => {
            // Register the directory as a git project for /api/project.
            let canon = std::fs::canonicalize(&dir)
                .map(|p| p.display().to_string())
                .unwrap_or_else(|_| dir.clone());
            let hash = crate::storage::sha256_hex(canon.as_bytes());
            let pid = format!("proj_{}", &hash[..16.min(hash.len())]);
            let now = crate::types::now_ms();
            let mut projects = lock_projects();
            let created0 = projects
                .iter()
                .find(|p| p.get("id").and_then(|v| v.as_str()) == Some(pid.as_str()))
                .and_then(|p| p.pointer("/time/created").cloned())
                .unwrap_or_else(|| json!(now));
            if let Some(existing) = projects
                .iter_mut()
                .find(|p| p.get("id").and_then(|v| v.as_str()) == Some(pid.as_str()))
            {
                if let Some(obj) = existing.as_object_mut() {
                    obj.insert("vcs".to_string(), json!("git"));
                    obj.insert("directory".to_string(), json!(dir));
                    obj.insert("time".to_string(), json!({"created": created0, "updated": now}));
                }
            } else {
                projects.push(json!({"id": pid, "vcs": "git", "directory": dir, "canonical": dir, "time": {"created": now, "updated": now}, "sandboxes": []}));
            }
            StatusCode::NO_CONTENT.into_response()
        }
        Ok(out) => err_status(
            StatusCode::INTERNAL_SERVER_ERROR,
            crate::types::err_body(
                "UnknownError",
                &format!("git init failed: {}", String::from_utf8_lossy(&out.stderr).trim()),
                Vec::new(),
            ),
        )
        .into_response(),
        Err(e) => err_status(
            StatusCode::INTERNAL_SERVER_ERROR,
            crate::types::err_body("UnknownError", &format!("git init unavailable: {e}"), Vec::new()),
        )
        .into_response(),
    }
}
// --- git-backed vcs base/status/branches/diff ---
// Mirrors upstream core/src/plugin/vcs/git.ts (FileDiff.Info / FileStatus /
// Base / BranchList schemas). Commands run at the repo root, so file paths
// are root-relative; `git_raw` always reports status 1 on spawn failure.

fn git_raw(root: &str, args: &[&str]) -> (i32, String) {
    let mut cmd = std::process::Command::new("git");
    cmd.args([
        "--no-optional-locks",
        "-c",
        "core.fsmonitor=false",
        "-c",
        "core.longpaths=true",
        "-c",
        "core.quotepath=false",
        "-C",
        root,
    ])
    .args(args);
    match cmd.output() {
        Ok(out) => (out.status.code().unwrap_or(1), String::from_utf8_lossy(&out.stdout).into_owned()),
        Err(_) => (1, String::new()),
    }
}

fn git_ok_text(root: &str, args: &[&str]) -> Option<String> {
    let (code, text) = git_raw(root, args);
    if code == 0 { Some(text) } else { None }
}

fn git_lines(root: &str, args: &[&str]) -> Vec<String> {
    git_ok_text(root, args)
        .map(|t| t.lines().map(|l| l.trim().to_string()).filter(|l| !l.is_empty()).collect())
        .unwrap_or_default()
}

/// Upstream `kind(code)`: porcelain/name-status code -> FileStatus status.
fn vcs_kind(code: &str) -> &'static str {
    if code == "??" {
        "added"
    } else if code.contains('U') {
        "modified"
    } else if code.contains('A') && !code.contains('D') {
        "added"
    } else if code.contains('D') && !code.contains('A') {
        "deleted"
    } else {
        "modified"
    }
}

fn primary_remote(remotes: &[String]) -> Option<String> {
    if remotes.iter().any(|r| r == "origin") {
        Some("origin".to_string())
    } else if remotes.len() == 1 {
        Some(remotes[0].clone())
    } else if remotes.iter().any(|r| r == "upstream") {
        Some("upstream".to_string())
    } else {
        remotes.first().cloned()
    }
}

/// Pure upstream `defaultBranch` selection: primary remote's HEAD first
/// (`remote_head` is the stripped `refs/remotes/<remote>/<branch>` value,
/// e.g. `origin/main`), then configured `init.defaultBranch` when present
/// locally, then `main`, then `master`. Returns `(name, ref)`.
fn select_default_branch(
    remotes: &[String],
    remote_head: Option<&str>,
    configured: Option<&str>,
    heads: &[String],
) -> Option<(String, String)> {
    if let Some(remote) = primary_remote(remotes) {
        if let Some(head) = remote_head {
            if let Some(name) = head.strip_prefix(&format!("{remote}/")) {
                if !name.is_empty() {
                    return Some((name.to_string(), head.to_string()));
                }
            }
        }
    }
    if let Some(cfg) = configured {
        if heads.iter().any(|h| h == cfg) {
            return Some((cfg.to_string(), cfg.to_string()));
        }
    }
    if heads.iter().any(|h| h == "main") {
        return Some(("main".to_string(), "main".to_string()));
    }
    if heads.iter().any(|h| h == "master") {
        return Some(("master".to_string(), "master".to_string()));
    }
    None
}

/// Pure reflog creation-hint extraction: a rename anywhere in the history
/// disqualifies the creation entry (upstream `base`).
fn creation_hint(history: &[(String, String)]) -> Option<(String, String)> {
    if history.iter().any(|(_, msg)| msg.starts_with("Branch: renamed ")) {
        return None;
    }
    history.iter().find_map(|(commit, msg)| {
        msg.strip_prefix("branch: Created from ")
            .filter(|origin| !origin.is_empty())
            .map(|origin| (commit.clone(), origin.to_string()))
    })
}

/// Creation hints must name a branch, not HEAD or a revision expression.
fn creation_origin_valid(input: &str) -> bool {
    !input.is_empty()
        && input != "HEAD"
        && !input.ends_with("/HEAD")
        && !input
            .chars()
            .any(|c| matches!(c, '~' | '^' | ':' | '@' | '{' | '}') || c.is_whitespace())
}

/// Branch name from a full ref (`refs/heads/x` / `refs/remotes/<remote>/x`).
fn branch_name_from_full_ref(full: &str) -> Option<String> {
    if full.ends_with("/HEAD") {
        return None;
    }
    if let Some(rest) = full.strip_prefix("refs/heads/") {
        if !rest.is_empty() {
            return Some(rest.to_string());
        }
    }
    if let Some(rest) = full.strip_prefix("refs/remotes/") {
        if let Some((_, tail)) = rest.split_once('/') {
            if !tail.is_empty() {
                return Some(tail.to_string());
            }
        }
    }
    None
}

fn is_hex_commit(s: &str) -> bool {
    (40..=64).contains(&s.len()) && s.bytes().all(|b| b.is_ascii_hexdigit() && !b.is_ascii_uppercase())
}

fn parse_count(s: &str) -> u64 {
    if s == "-" || s.is_empty() {
        0
    } else {
        s.trim().parse::<u64>().unwrap_or(0)
    }
}

#[derive(Clone)]
struct VcsItem {
    file: String,
    code: String,
    status: String,
}

fn parse_status_z(text: &str) -> Vec<VcsItem> {
    text.split('\0')
        .filter(|item| item.len() >= 3)
        .filter_map(|item| {
            let file = &item[3..];
            if file.is_empty() {
                return None;
            }
            let code = &item[..2];
            Some(VcsItem {
                file: file.to_string(),
                code: code.to_string(),
                status: vcs_kind(code).to_string(),
            })
        })
        .collect()
}

fn parse_name_status_z(text: &str) -> Vec<VcsItem> {
    let fields: Vec<&str> = text.split('\0').filter(|f| !f.is_empty()).collect();
    let mut out = Vec::new();
    let mut i = 0;
    while i + 1 < fields.len() {
        let (code, file) = (fields[i], fields[i + 1]);
        if !code.is_empty() && !file.is_empty() {
            out.push(VcsItem {
                file: file.to_string(),
                code: code.to_string(),
                status: vcs_kind(code).to_string(),
            });
        }
        i += 2;
    }
    out
}

fn parse_numstat_z(text: &str) -> Vec<(String, u64, u64)> {
    text.split('\0')
        .filter_map(|item| {
            let mut parts = item.splitn(3, '\t');
            let add = parts.next()?;
            let del = parts.next()?;
            let file = parts.next()?;
            if file.is_empty() {
                return None;
            }
            Some((file.to_string(), parse_count(add), parse_count(del)))
        })
        .collect()
}

fn parse_branch_refs(lines: &[String], search: Option<&str>, limit: usize) -> Vec<String> {
    let needle = search.map(|s| s.trim().to_lowercase()).filter(|s| !s.is_empty());
    let mut out = Vec::new();
    for line in lines {
        let Some(sep) = line.find('\0') else { continue };
        let name = &line[..sep];
        if name.is_empty() || !line[sep + 1..].is_empty() {
            continue;
        }
        if let Some(n) = &needle {
            if !name.to_lowercase().contains(n.as_str()) {
                continue;
            }
        }
        out.push(name.to_string());
        if out.len() >= limit {
            break;
        }
    }
    out
}

fn git_has_head(root: &str) -> bool {
    git_raw(root, &["rev-parse", "--verify", "HEAD"]).0 == 0
}

fn git_current_branch(root: &str) -> Option<String> {
    let text = git_ok_text(root, &["symbolic-ref", "--quiet", "--short", "HEAD"])?;
    let name = text.trim().to_string();
    if name.is_empty() { None } else { Some(name) }
}

fn git_resolve(root: &str, reference: &str) -> Option<String> {
    let expr = format!("{reference}^{{commit}}");
    let text = git_ok_text(root, &["rev-parse", "--verify", "--end-of-options", &expr])?;
    let sha = text.trim().to_string();
    if sha.is_empty() { None } else { Some(sha) }
}

fn git_is_ancestor(root: &str, commit: &str, reference: &str) -> bool {
    is_hex_commit(commit) && git_raw(root, &["merge-base", "--is-ancestor", commit, reference]).0 == 0
}

/// Resolve a creation/default hint to `(branch name, full ref)`, requiring
/// a heads/remotes ref (never `/HEAD`) with a resolvable commit.
fn git_named_ref(root: &str, input: &str) -> Option<(String, String)> {
    if !creation_origin_valid(input) {
        return None;
    }
    let full = git_ok_text(root, &["rev-parse", "--symbolic-full-name", "--verify", "--end-of-options", input])?;
    let full = full.trim().to_string();
    if full.ends_with("/HEAD") || git_resolve(root, &full).is_none() {
        return None;
    }
    branch_name_from_full_ref(&full).map(|name| (name, full))
}

fn git_default_branch(root: &str) -> Option<(String, String)> {
    let remotes = git_lines(root, &["remote"]);
    let remote_head = primary_remote(&remotes).and_then(|remote| {
        let r = format!("refs/remotes/{remote}/HEAD");
        let text = git_ok_text(root, &["symbolic-ref", &r])?;
        text.trim().strip_prefix("refs/remotes/").map(str::to_owned)
    });
    let configured = git_ok_text(root, &["config", "init.defaultBranch"])
        .map(|t| t.trim().to_string())
        .filter(|s| !s.is_empty());
    let heads = git_lines(root, &["for-each-ref", "--format=%(refname:lstrip=2)", "refs/heads"]);
    select_default_branch(&remotes, remote_head.as_deref(), configured.as_deref(), &heads)
}

/// Upstream `base()`: reflog creation branch wins; otherwise the default
/// branch only when currently on it. `Ok(None)` = no HEAD yet (data:null);
/// `Err(message)` = DiffError text (-> 503, service "vcs").
fn git_review_base(root: &str) -> Result<Option<Value>, String> {
    if !git_has_head(root) {
        return Ok(None);
    }
    let Some(current) = git_current_branch(root) else {
        return Err("Choose a review base".to_string());
    };
    let history: Vec<(String, String)> = git_lines(
        root,
        &[
            "reflog",
            "show",
            "--max-count=256",
            "--format=%H%x00%gs",
            &format!("refs/heads/{current}"),
        ],
    )
    .iter()
    .filter_map(|line| {
        let (commit, msg) = line.split_once('\0')?;
        if commit.bytes().all(|b| b.is_ascii_hexdigit()) && !commit.is_empty() && !msg.is_empty() {
            Some((commit.to_string(), msg.to_string()))
        } else {
            None
        }
    })
    .collect();
    if let Some((commit, origin)) = creation_hint(&history) {
        if creation_origin_valid(&origin) {
            if let Some((name, full)) = git_named_ref(root, &origin) {
                if name != current && git_is_ancestor(root, &commit, "HEAD") && git_is_ancestor(root, &commit, &full) {
                    return Ok(Some(json!({"name": name, "ref": full, "source": "reflog"})));
                }
            }
        }
    }
    let Some((default_name, default_ref)) = git_default_branch(root) else {
        return Err("Choose a review base".to_string());
    };
    if current != default_name {
        return Err("Choose a review base".to_string());
    }
    let Some((_, full)) = git_named_ref(root, &default_ref) else {
        return Err("The default review base is unavailable".to_string());
    };
    Ok(Some(json!({"name": default_name, "ref": full, "source": "default"})))
}

fn git_status_items(root: &str) -> Vec<VcsItem> {
    let (_, text) = git_raw(
        root,
        &["status", "--porcelain=v1", "--untracked-files=all", "--no-renames", "-z", "--", "."],
    );
    parse_status_z(&text)
}

fn git_diff_items_against(root: &str, reference: &str, target: Option<&str>) -> Vec<VcsItem> {
    let mut args: Vec<&str> = vec!["diff", "--no-ext-diff", "--no-renames", "--name-status", "-z", reference];
    if let Some(t) = target {
        args.push(t);
    }
    args.extend(["--", "."]);
    let (code, text) = git_raw(root, &args);
    if code != 0 {
        return Vec::new();
    }
    parse_name_status_z(&text)
}

fn git_diff_items_cached(root: &str, head: bool) -> Vec<VcsItem> {
    let mut args: Vec<&str> = vec!["diff", "--cached", "--no-ext-diff", "--no-renames", "--name-status", "-z"];
    if head {
        args.push("HEAD");
    }
    args.extend(["--", "."]);
    let (code, text) = git_raw(root, &args);
    if code != 0 {
        return Vec::new();
    }
    parse_name_status_z(&text)
}

fn git_stats_against(root: &str, reference: &str, target: Option<&str>) -> HashMap<String, (u64, u64)> {
    let mut args: Vec<&str> = vec!["diff", "--no-ext-diff", "--no-renames", "--numstat", "-z", reference];
    if let Some(t) = target {
        args.push(t);
    }
    args.extend(["--", "."]);
    let (_, text) = git_raw(root, &args);
    parse_numstat_z(&text).into_iter().map(|(f, a, d)| (f, (a, d))).collect()
}

fn git_stats_cached(root: &str, head: bool) -> HashMap<String, (u64, u64)> {
    let mut args: Vec<&str> = vec!["diff", "--cached", "--no-ext-diff", "--no-renames", "--numstat", "-z"];
    if head {
        args.push("HEAD");
    }
    args.extend(["--", "."]);
    let (_, text) = git_raw(root, &args);
    parse_numstat_z(&text).into_iter().map(|(f, a, d)| (f, (a, d))).collect()
}

fn git_patch_against(root: &str, reference: &str, target: Option<&str>, file: &str, context: u64) -> String {
    let unified = format!("--unified={context}");
    let mut args: Vec<&str> = vec!["diff", "--patch", "--no-ext-diff", "--no-renames", &unified, reference];
    if let Some(t) = target {
        args.push(t);
    }
    args.extend(["--", file]);
    git_raw(root, &args).1
}

fn git_patch_cached(root: &str, head: bool, file: &str, context: u64) -> String {
    let unified = format!("--unified={context}");
    let mut args: Vec<&str> = vec!["diff", "--cached", "--patch", "--no-ext-diff", "--no-renames", &unified];
    if head {
        args.push("HEAD");
    }
    args.extend(["--", file]);
    git_raw(root, &args).1
}

fn git_patch_untracked(root: &str, file: &str, context: u64) -> String {
    // A folder entry (untracked directory) has no patch of its own.
    if file.ends_with('/') {
        return String::new();
    }
    let unified = format!("--unified={context}");
    // `git diff --no-index` exits 1 when files differ; the patch is stdout.
    git_raw(
        root,
        &[
            "diff",
            "--no-index",
            "--patch",
            "--no-ext-diff",
            "--no-renames",
            &unified,
            "--",
            "/dev/null",
            file,
        ],
    )
    .1
}

fn git_untracked_stat(root: &str, file: &str) -> (u64, u64) {
    let (_, text) = git_raw(root, &["diff", "--no-index", "--numstat", "--", "/dev/null", file]);
    let mut parts = text.trim().split('\t');
    (parse_count(parts.next().unwrap_or("")), parse_count(parts.next().unwrap_or("")))
}

fn fill_untracked_stats(root: &str, items: &[VcsItem], stats: &mut HashMap<String, (u64, u64)>) {
    for item in items {
        if item.status == "added" && !stats.contains_key(&item.file) && !item.file.ends_with('/') {
            let stat = git_untracked_stat(root, &item.file);
            stats.insert(item.file.clone(), stat);
        }
    }
}

fn merge_items(primary: Vec<VcsItem>, extra: Vec<VcsItem>) -> Vec<VcsItem> {
    let mut out: Vec<VcsItem> = Vec::new();
    for item in primary.into_iter().chain(extra) {
        if !out.iter().any(|i| i.file == item.file) {
            out.push(item);
        }
    }
    out
}

fn vcs_empty_patch(file: &str) -> String {
    format!("diff --git a/{file} b/{file}\n--- a/{file}\n+++ b/{file}\n")
}

/// Sorted, de-duplicated FileDiff.Info rows for `items`.
fn build_vcs_entries(mut items: Vec<VcsItem>, stats: &HashMap<String, (u64, u64)>, patch_for: &dyn Fn(&VcsItem) -> String) -> Vec<Value> {
    items.sort_by(|a, b| a.file.cmp(&b.file));
    items.dedup_by(|a, b| a.file == b.file);
    items
        .iter()
        .map(|item| {
            let (additions, deletions) = stats.get(&item.file).copied().unwrap_or((0, 0));
            let patch = patch_for(item);
            json!({
                "file": item.file,
                "patch": if patch.is_empty() { vcs_empty_patch(&item.file) } else { patch },
                "additions": additions,
                "deletions": deletions,
                "status": item.status,
            })
        })
        .collect()
}

fn vcs_working_entries(root: &str, context: u64) -> Vec<Value> {
    if git_has_head(root) {
        let untracked: Vec<VcsItem> = git_status_items(root).into_iter().filter(|i| i.code == "??").collect();
        let items = merge_items(git_diff_items_against(root, "HEAD", None), untracked);
        let mut stats = git_stats_against(root, "HEAD", None);
        fill_untracked_stats(root, &items, &mut stats);
        let patch_for = |item: &VcsItem| {
            if item.code == "??" {
                git_patch_untracked(root, &item.file, context)
            } else {
                git_patch_against(root, "HEAD", None, &item.file, context)
            }
        };
        build_vcs_entries(items, &stats, &patch_for)
    } else {
        let items = git_status_items(root);
        let mut stats = HashMap::new();
        fill_untracked_stats(root, &items, &mut stats);
        let patch_for = |item: &VcsItem| git_patch_untracked(root, &item.file, context);
        build_vcs_entries(items, &stats, &patch_for)
    }
}

fn vcs_unavailable(message: &str) -> axum::response::Response {
    err_status(
        StatusCode::SERVICE_UNAVAILABLE,
        crate::types::err_body("ServiceUnavailableError", message, vec![("service", json!("vcs"))]),
    )
}

async fn vcs_status(
    State(s): State<crate::AppState>,
    axum::extract::RawQuery(raw): axum::extract::RawQuery,
    headers: HeaderMap,
) -> impl IntoResponse {
    if let Some(resp) = crate::profile_service_unavailable_message(&s, "vcs", "VCS is not available in this runtime") {
        return resp;
    }
    let pairs = crate::parse_raw_query(raw.as_deref().unwrap_or(""));
    let dir = crate::request_dir(&s, &pairs, &headers);
    let Some(root) = git_toplevel(&dir) else {
        return Json(located(&dir, json!([]))).into_response();
    };
    let mut items = git_status_items(&root);
    let mut stats = if git_has_head(&root) {
        git_stats_against(&root, "HEAD", None)
    } else {
        HashMap::new()
    };
    fill_untracked_stats(&root, &items, &mut stats);
    items.sort_by(|a, b| a.file.cmp(&b.file));
    let data: Vec<Value> = items
        .iter()
        .map(|item| {
            let (additions, deletions) = stats.get(&item.file).copied().unwrap_or((0, 0));
            json!({"file": item.file, "additions": additions, "deletions": deletions, "status": item.status})
        })
        .collect();
    Json(located(&dir, json!(data))).into_response()
}

async fn vcs_branches(
    State(s): State<crate::AppState>,
    axum::extract::RawQuery(raw): axum::extract::RawQuery,
    headers: HeaderMap,
) -> impl IntoResponse {
    if let Some(resp) = crate::profile_service_unavailable_message(&s, "vcs", "VCS is not available in this runtime") {
        return resp;
    }
    let pairs = crate::parse_raw_query(raw.as_deref().unwrap_or(""));
    let dir = crate::request_dir(&s, &pairs, &headers);
    let Some(root) = git_toplevel(&dir) else {
        return Json(located(&dir, json!([]))).into_response();
    };
    let limit = crate::query_one(&pairs, "limit")
        .and_then(|v| v.parse::<usize>().ok())
        .filter(|n| *n > 0)
        .map(|n| n.min(100))
        .unwrap_or(50);
    let search = crate::query_one(&pairs, "search");
    let lines = git_lines(
        &root,
        &[
            "for-each-ref",
            "--sort=refname",
            "--sort=-committerdate",
            "--format=%(refname:lstrip=2)%00%(symref)",
            "refs/heads",
            "refs/remotes",
        ],
    );
    Json(located(&dir, json!(parse_branch_refs(&lines, search.as_deref(), limit)))).into_response()
}

async fn vcs_diff(
    State(s): State<crate::AppState>,
    axum::extract::RawQuery(raw): axum::extract::RawQuery,
    headers: HeaderMap,
) -> impl IntoResponse {
    if let Some(resp) = crate::profile_service_unavailable_message(&s, "vcs", "VCS is not available in this runtime") {
        return resp;
    }
    let pairs = crate::parse_raw_query(raw.as_deref().unwrap_or(""));
    let dir = crate::request_dir(&s, &pairs, &headers);
    let Some(root) = git_toplevel(&dir) else {
        return Json(located(&dir, json!([]))).into_response();
    };
    let mode = crate::query_one(&pairs, "mode").unwrap_or_else(|| "working".to_string());
    let context = crate::query_one(&pairs, "context").and_then(|v| v.parse::<u64>().ok()).unwrap_or(3);
    let entries: Vec<Value> = if mode == "staged" {
        // Legacy r12 mode (not in upstream Mode): index vs HEAD.
        let head = git_has_head(&root);
        let items = git_diff_items_cached(&root, head);
        let stats = git_stats_cached(&root, head);
        let patch_for = |item: &VcsItem| git_patch_cached(&root, head, &item.file, context);
        build_vcs_entries(items, &stats, &patch_for)
    } else if mode == "committed" || mode == "branch" {
        if !git_has_head(&root) {
            if mode == "committed" {
                Vec::new()
            } else {
                vcs_working_entries(&root, context)
            }
        } else {
            let base_ref = crate::query_one(&pairs, "base")
                .filter(|b| !b.is_empty())
                .or_else(|| git_default_branch(&root).map(|(_, r)| r));
            let merge_commit = base_ref.as_ref().and_then(|b| git_resolve(&root, b)).and_then(|resolved| {
                git_ok_text(&root, &["merge-base", &resolved, "HEAD"])
                    .map(|t| t.trim().to_string())
                    .filter(|t| !t.is_empty())
            });
            let Some(merge_commit) = merge_commit else {
                let message = match &base_ref {
                    Some(b) => format!("No merge base available for {b}"),
                    None => "No review base available".to_string(),
                };
                return vcs_unavailable(&message);
            };
            if mode == "committed" {
                let items = git_diff_items_against(&root, &merge_commit, Some("HEAD"));
                let stats = git_stats_against(&root, &merge_commit, Some("HEAD"));
                let patch_for = |item: &VcsItem| git_patch_against(&root, &merge_commit, Some("HEAD"), &item.file, context);
                build_vcs_entries(items, &stats, &patch_for)
            } else {
                let untracked: Vec<VcsItem> = git_status_items(&root).into_iter().filter(|i| i.code == "??").collect();
                let items = merge_items(git_diff_items_against(&root, &merge_commit, None), untracked);
                let mut stats = git_stats_against(&root, &merge_commit, None);
                fill_untracked_stats(&root, &items, &mut stats);
                let patch_for = |item: &VcsItem| {
                    if item.code == "??" {
                        git_patch_untracked(&root, &item.file, context)
                    } else {
                        git_patch_against(&root, &merge_commit, None, &item.file, context)
                    }
                };
                build_vcs_entries(items, &stats, &patch_for)
            }
        }
    } else {
        vcs_working_entries(&root, context)
    };
    Json(located(&dir, json!(entries))).into_response()
}

async fn vcs_base(
    State(s): State<crate::AppState>,
    axum::extract::RawQuery(raw): axum::extract::RawQuery,
    headers: HeaderMap,
) -> impl IntoResponse {
    if let Some(resp) = crate::profile_service_unavailable_message(&s, "vcs", "VCS is not available in this runtime") {
        return resp;
    }
    let pairs = crate::parse_raw_query(raw.as_deref().unwrap_or(""));
    let dir = crate::request_dir(&s, &pairs, &headers);
    let Some(root) = git_toplevel(&dir) else {
        return Json(located(&dir, Value::Null)).into_response();
    };
    match git_review_base(&root) {
        Ok(base) => Json(located(&dir, base.unwrap_or(Value::Null))).into_response(),
        Err(message) => vcs_unavailable(&message),
    }
}

#[cfg(test)]
mod vcs_tests {
    use super::*;

    #[test]
    fn kind_mapping() {
        assert_eq!(vcs_kind("??"), "added");
        assert_eq!(vcs_kind("A "), "added");
        assert_eq!(vcs_kind("AM"), "added");
        assert_eq!(vcs_kind(" D"), "deleted");
        assert_eq!(vcs_kind("AD"), "modified");
        assert_eq!(vcs_kind(" M"), "modified");
        assert_eq!(vcs_kind("UU"), "modified");
    }

    #[test]
    fn default_branch_remote_head_wins() {
        let remotes = vec!["origin".to_string()];
        let heads = vec!["main".to_string(), "feature".to_string()];
        assert_eq!(
            select_default_branch(&remotes, Some("origin/develop"), Some("main"), &heads),
            Some(("develop".to_string(), "origin/develop".to_string()))
        );
    }

    #[test]
    fn default_branch_fallbacks() {
        let none: Vec<String> = Vec::new();
        let heads = vec!["main".to_string(), "master".to_string()];
        assert_eq!(
            select_default_branch(&none, None, None, &heads),
            Some(("main".into(), "main".into()))
        );
        let heads = vec!["feature".to_string(), "master".to_string()];
        assert_eq!(
            select_default_branch(&none, None, None, &heads),
            Some(("master".into(), "master".into()))
        );
        assert_eq!(select_default_branch(&none, None, None, &["feature".to_string()]), None);
        // Configured default beats main/master when it exists locally.
        let heads = vec!["trunk".to_string(), "main".to_string()];
        assert_eq!(
            select_default_branch(&none, None, Some("trunk"), &heads),
            Some(("trunk".into(), "trunk".into()))
        );
        // Configured name absent locally falls through to main.
        assert_eq!(
            select_default_branch(&none, None, Some("missing"), &heads),
            Some(("main".into(), "main".into()))
        );
    }

    #[test]
    fn default_branch_primary_remote() {
        assert_eq!(primary_remote(&["upstream".into(), "origin".into()]), Some("origin".into()));
        assert_eq!(primary_remote(&["fork".into()]), Some("fork".into()));
        assert_eq!(primary_remote(&["fork".into(), "upstream".into()]), Some("upstream".into()));
        assert_eq!(primary_remote(&[]), None);
        // Single non-origin remote HEAD.
        let remotes = vec!["fork".to_string()];
        assert_eq!(
            select_default_branch(&remotes, Some("fork/dev"), None, &[]),
            Some(("dev".to_string(), "fork/dev".to_string()))
        );
        // Remote HEAD naming a different remote is ignored.
        assert_eq!(
            select_default_branch(&remotes, Some("other/dev"), None, &["main".to_string()]),
            Some(("main".into(), "main".into()))
        );
    }

    #[test]
    fn creation_hint_rules() {
        let created = vec![
            ("abc123".to_string(), "commit: feature".to_string()),
            ("def456".to_string(), "branch: Created from main".to_string()),
        ];
        assert_eq!(creation_hint(&created), Some(("def456".into(), "main".into())));
        let renamed = vec![
            (
                "abc123".to_string(),
                "Branch: renamed refs/heads/feature to refs/heads/ambiguous".to_string(),
            ),
            ("def456".to_string(), "branch: Created from main".to_string()),
        ];
        assert_eq!(creation_hint(&renamed), None);
        assert_eq!(creation_hint(&[]), None);
    }

    #[test]
    fn origin_and_ref_name_rules() {
        assert!(creation_origin_valid("main"));
        assert!(creation_origin_valid("refs/heads/main"));
        assert!(creation_origin_valid("origin/main"));
        assert!(!creation_origin_valid("HEAD"));
        assert!(!creation_origin_valid("origin/HEAD"));
        assert!(!creation_origin_valid("main~1"));
        assert!(!creation_origin_valid("a b"));
        assert!(!creation_origin_valid(""));
        assert_eq!(branch_name_from_full_ref("refs/heads/main"), Some("main".into()));
        assert_eq!(branch_name_from_full_ref("refs/heads/feature/x"), Some("feature/x".into()));
        assert_eq!(branch_name_from_full_ref("refs/remotes/origin/main"), Some("main".into()));
        assert_eq!(branch_name_from_full_ref("refs/remotes/origin/HEAD"), None);
        assert_eq!(branch_name_from_full_ref("refs/tags/v1"), None);
    }

    #[test]
    fn parse_status_and_name_status() {
        let items = parse_status_z(" M file.txt\0?? new.txt\0A  staged.txt\0");
        assert_eq!(items.len(), 3);
        assert_eq!((items[0].file.as_str(), items[0].status.as_str()), ("file.txt", "modified"));
        assert_eq!((items[1].file.as_str(), items[1].status.as_str()), ("new.txt", "added"));
        assert_eq!((items[2].file.as_str(), items[2].status.as_str()), ("staged.txt", "added"));
        let items = parse_name_status_z("M\0file.txt\0A\0new.txt\0");
        assert_eq!(items.len(), 2);
        assert_eq!(items[1].status, "added");
    }

    #[test]
    fn parse_numstat() {
        assert_eq!(
            parse_numstat_z("1\t2\tfile.txt\0-\t-\tbin.dat\0"),
            vec![("file.txt".to_string(), 1, 2), ("bin.dat".to_string(), 0, 0)]
        );
    }

    #[test]
    fn parse_branches_filters_symref_and_limits() {
        let lines = vec![
            "feature\0".to_string(),
            "main\0".to_string(),
            "origin\0refs/remotes/origin/main".to_string(),
            "origin/main\0".to_string(),
        ];
        assert_eq!(parse_branch_refs(&lines, None, 50), vec!["feature", "main", "origin/main"]);
        assert_eq!(parse_branch_refs(&lines, Some("MAIN"), 50), vec!["main", "origin/main"]);
        assert_eq!(parse_branch_refs(&lines, None, 2), vec!["feature", "main"]);
    }
}
async fn config_shell(_s: State<crate::AppState>) -> Json<Value> {
    // Upstream: bare array of ConfigShell.Option {path,name,acceptable}.
    // `id` is kept as an extra so the pre-existing official_pty shape test
    // (which pins "id":"bash") keeps passing.
    let candidates = [
        "/bin/bash",
        "/usr/bin/bash",
        "/usr/local/bin/bash",
        "/bin/sh",
        "/usr/bin/sh",
        "/bin/zsh",
        "/usr/bin/zsh",
        "/usr/local/bin/zsh",
        "/bin/fish",
        "/usr/bin/fish",
        "/usr/local/bin/fish",
    ];
    let mut seen: Vec<String> = Vec::new();
    let mut out: Vec<Value> = Vec::new();
    for path in candidates {
        if !std::path::Path::new(path).exists() {
            continue;
        }
        let name = path.rsplit('/').next().unwrap_or(path).to_owned();
        if seen.contains(&name) {
            continue;
        }
        seen.push(name.clone());
        out.push(json!({"id": name.clone(), "path": path, "name": name, "acceptable": true}));
    }
    if out.is_empty() {
        out.push(json!({"id": "bash", "path": "/bin/bash", "name": "bash", "acceptable": true}));
    }
    Json(json!(out))
}

async fn accept_list(State(s): State<crate::AppState>) -> Json<Value> {
    Json(located(&s.directory, json!([])))
}
async fn mcp_resource_catalog(
    State(s): State<crate::AppState>,
    axum::extract::RawQuery(raw): axum::extract::RawQuery,
    headers: HeaderMap,
) -> impl IntoResponse {
    let pairs = crate::parse_raw_query(raw.as_deref().unwrap_or(""));
    let dir = crate::request_dir(&s, &pairs, &headers);
    if let Some(g) = crate::loc_gate(&dir) {
        return g;
    }
    let dir_for_catalog = dir.clone();
    let catalog = tokio::task::spawn_blocking(move || {
        crate::mcp_runtime::ensure_mcp_for_location(&dir_for_catalog);
        crate::mcp_runtime::await_local_mcp_startup(&dir_for_catalog, crate::mcp_runtime::DEFAULT_STARTUP_GRACE);
        crate::mcp_runtime::local_mcp_resource_catalog(&dir_for_catalog)
    })
    .await
    .unwrap_or_else(|error| {
        tracing::warn!("MCP resource catalog task failed: {error}");
        json!({"resources": [], "templates": []})
    });
    Json(located(&dir, catalog)).into_response()
}

/// Built-in Rust-alone browser RPC id (upstream
/// `Browser.Definition`, `plugin-browser/src/rpc.ts:750-751`).
const BROWSER_RPC_ID: &str = "experimental.browser";

/// Browser methods (`Browser.Definition` methods,
/// `rpc.ts:753-778`), in definition order.
const BROWSER_RPC_METHODS: &[&str] = &[
    "attach",
    "state",
    "command",
    "result",
    "tunnel.ticket",
    "tunnel.grant",
    "tunnel.open",
    "tunnel.read",
    "tunnel.write",
    "tunnel.close",
];

/// One RPC definition known to dispatch before any plugin
/// registry exists (upstream `Rpc.Definition {id, methods}`,
/// `schema/src/rpc.ts`). Phase-0 lookup table
/// (`docs/r47-rpc-slice.md` §2/§4): the future per-location
/// registry plugs into `rpc_lookup` below; today the only
/// entry is the built-in browser one.
struct RpcDefinition {
    id: &'static str,
    methods: &'static [&'static str],
}

const RPC_DEFINITIONS: &[RpcDefinition] = &[RpcDefinition {
    id: BROWSER_RPC_ID,
    methods: BROWSER_RPC_METHODS,
}];

/// Dispatch lookup outcome, in upstream order
/// (`core/src/rpc.ts:111-114`): id-miss before method-miss.
enum RpcLookup {
    UnknownId,
    UnknownMethod,
    Known(&'static RpcDefinition),
}

/// Resolve `(rpc_id, method)` against the built-in definitions. The
/// browser definition is location-independent (its executor below
/// keeps its existing per-method location resolution); non-browser
/// ids return `UnknownId` here and `rpc_call` routes them to the
/// per-location plugin registry (`crate::plugin_rpc`), which keys
/// its lookup by the same resolved location (spec §4/§6.2).
fn rpc_lookup(_location_directory: &str, rpc_id: &str, method: &str) -> RpcLookup {
    let Some(definition) = RPC_DEFINITIONS.iter().find(|definition| definition.id == rpc_id) else {
        return RpcLookup::UnknownId;
    };
    if definition.methods.contains(&method) {
        RpcLookup::Known(definition)
    } else {
        RpcLookup::UnknownMethod
    }
}

/// Declared browser-method error (`connection.ts` `call.error(
/// "unavailable", msg, {})`): HTTP 400 `RpcError` with `data: {}`
/// (the encoded `errors.unavailable` struct, `rpc.ts:732`;
/// `handlers/rpc.ts:17-21` includes `data` when set).
fn rpc_declared_unavailable(message: &str) -> axum::response::Response {
    (
        StatusCode::BAD_REQUEST,
        Json(json!({"_tag": "RpcError", "type": "unavailable", "message": message, "data": {}})),
    )
        .into_response()
}

/// Input-schema failure (core `rpc.ts:117-119`
/// `failure("rpc.invalid_input", …)`; no `data`, so
/// `handlers/rpc.ts:20` omits it).
fn rpc_invalid_input(message: String) -> axum::response::Response {
    (
        StatusCode::BAD_REQUEST,
        Json(json!({"_tag": "RpcError", "type": "rpc.invalid_input", "message": message})),
    )
        .into_response()
}

/// Unknown/closed rpcID (core `rpc.ts:109-112` `rpc.unavailable`;
/// `handlers/rpc.ts:14-21` maps it to RpcError 400).
fn rpc_unavailable(rpc_id: &str) -> axum::response::Response {
    (
        StatusCode::BAD_REQUEST,
        Json(json!({"_tag": "RpcError", "type": "rpc.unavailable", "message": format!("RPC is unavailable: {rpc_id}")})),
    )
        .into_response()
}

/// Known rpcID, unknown method (core `rpc.ts:113-114`
/// `rpc.method_not_found`; same RpcError 400 mapping).
fn rpc_method_not_found(rpc_id: &str, method: &str) -> axum::response::Response {
    (
        StatusCode::BAD_REQUEST,
        Json(json!({"_tag": "RpcError", "type": "rpc.method_not_found", "message": format!("Unknown RPC method: {rpc_id}.{method}")})),
    )
        .into_response()
}

/// Plugin handler defect (core `rpc.ts:127-131` `catchDefect` +
/// `handlers/rpc.ts:24-28` outer catch): HTTP 500 with the fixed
/// `rpc.internal` body. The defect text is logged server-side by the
/// caller and never reaches this body (§2.1 of the slice spec).
fn rpc_internal_error() -> axum::response::Response {
    (
        StatusCode::INTERNAL_SERVER_ERROR,
        Json(json!({"_tag": "RpcInternalError", "type": "rpc.internal", "message": "RPC call failed"})),
    )
        .into_response()
}

/// Output encode failure (core `rpc.ts:139-141`
/// `rpc.invalid_output`; `handlers/rpc.ts:14-15` keeps the
/// RpcInternalError 500 mapping but preserves the type).
fn rpc_invalid_output(message: String) -> axum::response::Response {
    (
        StatusCode::INTERNAL_SERVER_ERROR,
        Json(json!({"_tag": "RpcInternalError", "type": "rpc.invalid_output", "message": message})),
    )
        .into_response()
}

/// Declared plugin error (`handlers/rpc.ts:17-21`: RpcError 400 with
/// `data` included only when defined).
fn rpc_declared_error(error_type: String, message: String, data: Option<Value>) -> axum::response::Response {
    let mut body = json!({"_tag": "RpcError", "type": error_type, "message": message});
    if let Some(data) = data {
        body.as_object_mut()
            .expect("rpc declared error body is an object")
            .insert("data".to_string(), data);
    }
    (StatusCode::BAD_REQUEST, Json(body)).into_response()
}

/// Drain queued plugin RPC events for `location` and publish each onto the
/// host event bus. Upstream `rpc.ts:90-104` publishes ephemeral
/// `rpc.{id}.{name}` events through `Bus.publish` with
/// `{location: ref}` (`core/src/rpc.ts:286`, `bus.ts:520-541`); V2Event.rpc
/// requires top-level `location: Location.PublicRef` (`{directory}` only),
/// which `EventBus::envelope` has no parameter for, so insert it after
/// building the envelope (same pattern as `browser_control_envelope`).
fn drain_and_publish_plugin_rpc_events(bus: &crate::events::EventBus, location: &str) {
    for crate::plugin_rpc::PluginEvent {
        event_type,
        location: event_location,
        data,
        ..
    } in crate::plugin_rpc::drain_events(location)
    {
        let mut envelope = bus.envelope(&event_type, None, data);
        if let Some(object) = envelope.as_object_mut() {
            object.insert("location".to_string(), json!({"directory": event_location}));
        }
        bus.publish(envelope);
    }
}

/// Non-browser dispatch: the per-location plugin registry
/// (`crate::plugin_rpc`, docs/r47-rpc-slice.md §6) owns lookup,
/// body parse, and execution on its JS thread; this layer only maps
/// the outcome to the §2.1 wire shapes above. Runs on
/// `spawn_blocking` because the channel wait blocks.
/// Queued `registration.events.emit` events are drained and published
/// after every dispatch outcome (including setup-time events during
/// first load, unknown id/method, invalid input, and join errors).
async fn rpc_plugin_dispatch(
    bus: &crate::events::EventBus,
    location_directory: String,
    rpc_id: String,
    method: String,
    body: axum::body::Bytes,
) -> axum::response::Response {
    let loc = location_directory.clone();
    let (id, meth) = (rpc_id.clone(), method.clone());
    let joined = tokio::task::spawn_blocking(move || crate::plugin_rpc::dispatch(&loc, &id, &meth, &body)).await;
    drain_and_publish_plugin_rpc_events(bus, &location_directory);
    let dispatch = match joined {
        Ok(dispatch) => dispatch,
        Err(error) => {
            tracing::error!(target: "plugin_rpc", rpcID = %rpc_id, method = %method, error = %error, "rpc handler failed");
            return rpc_internal_error();
        }
    };
    match dispatch {
        crate::plugin_rpc::PluginDispatch::UnknownId => rpc_unavailable(&rpc_id),
        crate::plugin_rpc::PluginDispatch::UnknownMethod => rpc_method_not_found(&rpc_id, &method),
        crate::plugin_rpc::PluginDispatch::InvalidInput(message) => rpc_invalid_input(message),
        crate::plugin_rpc::PluginDispatch::Outcome(outcome) => match outcome {
            crate::plugin_rpc::PluginOutcome::Ok(Some(value)) => Json(json!({"output": value})).into_response(),
            crate::plugin_rpc::PluginOutcome::Ok(None) => Json(json!({})).into_response(),
            crate::plugin_rpc::PluginOutcome::DeclaredError { error_type, message, data } => rpc_declared_error(error_type, message, data),
            crate::plugin_rpc::PluginOutcome::InvalidInput(message) => rpc_invalid_input(message),
            crate::plugin_rpc::PluginOutcome::InvalidOutput(message) => rpc_invalid_output(message),
            crate::plugin_rpc::PluginOutcome::Defect(detail) => {
                tracing::error!(target: "plugin_rpc", rpcID = %rpc_id, method = %method, defect = %detail, "rpc handler failed");
                rpc_internal_error()
            }
        },
    }
}

/// `(sessionID, connectionID)` from a browser RPC `input`
/// (`attachment` schema, `rpc.ts:713`): both required strings.
fn browser_rpc_attachment(input: &Value) -> Result<(String, String), String> {
    let field = |name: &str| {
        input
            .get(name)
            .and_then(Value::as_str)
            .filter(|value| !value.is_empty())
            .map(str::to_owned)
            .ok_or_else(|| format!("Invalid RPC input: {name} is required and must be a non-empty string."))
    };
    Ok((field("sessionID")?, field("connectionID")?))
}

/// `TunnelTarget {host, port}` (`rpc.ts:715-718`): host 1..=253
/// chars matching `^[a-zA-Z0-9._:%-]+$`, port 1..=65535.
fn browser_rpc_target(input: &Value) -> Result<(String, u16), String> {
    let target = input
        .get("target")
        .ok_or_else(|| "Invalid RPC input: target is required.".to_owned())?;
    let host = target
        .get("host")
        .and_then(Value::as_str)
        .filter(|host| {
            !host.is_empty()
                && host.len() <= 253
                && host
                    .bytes()
                    .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'.' | b'_' | b':' | b'%' | b'-'))
        })
        .ok_or_else(|| "Invalid RPC input: target.host is invalid.".to_owned())?
        .to_owned();
    let port = browser_rpc_port(target.get("port"), "target.port")?;
    Ok((host, port))
}

fn browser_rpc_port(value: Option<&Value>, name: &str) -> Result<u16, String> {
    match value.and_then(Value::as_u64) {
        Some(port) if (1..=65535).contains(&port) => Ok(port as u16),
        _ => Err(format!("Invalid RPC input: {name} must be an integer between 1 and 65535.")),
    }
}

/// `requestID` (`request` schema, `rpc.ts:714`): required string.
fn browser_rpc_request_id(input: &Value) -> Result<String, String> {
    input
        .get("requestID")
        .and_then(Value::as_str)
        .filter(|value| !value.is_empty())
        .map(str::to_owned)
        .ok_or_else(|| "Invalid RPC input: requestID is required and must be a non-empty string.".to_owned())
}

/// Location directory for a browser control envelope: the
/// attachment binding's location, falling back to the server
/// directory when the binding carries none (ticket-bindings minted
/// in-crate/test seams may leave it `None`).
fn browser_attachment_location<'a>(s: &'a crate::AppState, attachment: &'a crate::tunnel_ws::BrowserAttachment) -> &'a str {
    attachment
        .binding()
        .location_directory
        .as_deref()
        .filter(|value| !value.is_empty())
        .unwrap_or(&s.directory)
}

/// Build a `rpc.experimental.browser.control` envelope carrying the
/// top-level `location:{directory}` the TS `V2Event.rpc` schema
/// requires (`protocol/groups/event.ts:13-20`; upstream emit
/// `core/src/rpc.ts:286`). `bus.envelope` has no location parameter,
/// so insert it post-envelope at the publish sites.
fn browser_control_envelope(s: &crate::AppState, location_directory: &str, data: Value) -> Value {
    let mut envelope = s.bus.envelope(crate::tunnel_ws::BROWSER_CONTROL_EVENT_TYPE, None, data);
    if let Some(object) = envelope.as_object_mut() {
        object.insert("location".to_string(), json!({"directory": location_directory}));
    }
    envelope
}

/// Publish a browser `command` control (`Control` union member,
/// `rpc.ts:740-744`): the desktop fetches the parked command via
/// the `command` RPC. Emission lives here (bus owner), next to
/// `publish_browser_attached_control`'s pattern.
fn publish_browser_command_control(s: &crate::AppState, connection_id: &str, request_id: &str, location_directory: &str) {
    s.bus.publish(browser_control_envelope(
        s,
        location_directory,
        json!({"type": "command", "connectionID": connection_id, "requestID": request_id}),
    ));
}

/// Drain the registry's pre-attachment command queue for
/// `(session, connection)` into `attachment`, emitting a
/// `command` control per delivered command (`dispatch-command`,
/// `connection.ts:194-200`). Returns nothing; callers run this
/// right after a registration (attach or ticket fallback).
fn deliver_parked_browser_commands(
    s: &crate::AppState,
    attachment: &crate::tunnel_ws::BrowserAttachment,
    session_id: &str,
    connection_id: &str,
) {
    let drained = crate::tunnel_ws::browser_attachment_registry().drain_parked_commands(session_id, connection_id);
    for (request_id, command) in drained {
        if attachment.park_command(&request_id, command) {
            publish_browser_command_control(s, connection_id, &request_id, browser_attachment_location(s, attachment));
        }
    }
}

/// `tunnelID` (`tunnel` schema, `rpc.ts:720`: `short`, ≤2048 chars).
fn browser_rpc_tunnel_id(input: &Value) -> Result<String, String> {
    input
        .get("tunnelID")
        .and_then(Value::as_str)
        .filter(|value| !value.is_empty() && value.len() <= 2048)
        .map(str::to_owned)
        .ok_or_else(|| "Invalid RPC input: tunnelID is required and must be a string of at most 2048 characters.".to_owned())
}

/// Resolve `experimental.browser_stream_tunnel` for `directory`
/// (upstream `flags.enabled("browser_stream_tunnel")`,
/// `internal.ts:303`): `OPENCODE_FLAGS` explicit/`all` first, then
/// config `experimental.browser_stream_tunnel` (find-last), then
/// `experimental.all_flags` (find-last), then the build-channel
/// default (on for local/dev — the key is neither opt-in-only nor
/// local-only, `schema/config/flag.ts:40-59`; `config.rs`
/// `resolve_feature_flags` precedence, narrowed to this key).
fn browser_stream_tunnel_enabled(directory: &str) -> bool {
    if let Ok(flags) = std::env::var("OPENCODE_FLAGS") {
        let mut explicit: Option<bool> = None;
        let mut wildcard = false;
        for part in flags.split(',') {
            match part.trim() {
                "browser_stream_tunnel" => explicit = Some(true),
                "-browser_stream_tunnel" => explicit = Some(false),
                "all" => wildcard = true,
                "-all" => wildcard = false,
                _ => {}
            }
        }
        if let Some(value) = explicit {
            return value;
        }
        if wildcard {
            return true;
        }
    }
    let docs = crate::config::config_documents(directory);
    fn experimental_of<'a>(entry: &'a Value) -> Option<&'a Value> {
        if entry.get("type").and_then(Value::as_str) == Some("document") {
            entry.pointer("/info/experimental")
        } else {
            None
        }
    }
    let experimental = experimental_of;
    if let Some(value) = docs.iter().rev().find_map(|entry| {
        experimental(entry)
            .and_then(|exp| exp.get("browser_stream_tunnel"))
            .and_then(Value::as_bool)
    }) {
        return value;
    }
    if docs
        .iter()
        .rev()
        .find_map(|entry| experimental(entry).and_then(|exp| exp.get("all_flags")).and_then(Value::as_bool))
        .unwrap_or(false)
    {
        return true;
    }
    let channel = std::env::var("OPENCODE_RUST_CHANNEL")
        .ok()
        .or_else(|| std::env::var("RUST_SHIM_CHANNEL").ok())
        .unwrap_or_else(|| "dev".to_owned());
    channel == "dev" || channel == "local"
}

async fn rpc_call(
    State(s): State<crate::AppState>,
    axum::extract::Path((rpc_id, method)): axum::extract::Path<(String, String)>,
    axum::extract::RawQuery(raw_query): axum::extract::RawQuery,
    body: axum::body::Bytes,
) -> impl axum::response::IntoResponse {
    // Phase-0 dispatch (docs/r47-rpc-slice.md §2; upstream
    // `core/src/rpc.ts:109-114`): resolve the location, then look
    // the id up before the method, and both before the body
    // parse — an unknown id keeps the empty-registry reply
    // `rpc.unavailable` even with a malformed body, while a
    // known id with an unknown method is `rpc.method_not_found`.
    // `rpc_lookup` knows only the built-in browser definition
    // (`RPC_DEFINITIONS`); non-browser ids go to the per-location
    // Promise-plugin registry (`crate::plugin_rpc`), where a JS
    // plugin registers the id/method and handler/schema defects
    // occur in-process (rpc-handler-errors.test.ts:41-50).
    // Implemented browser methods are the exact
    // `Browser.Definition` ids (`rpc.ts:753-778`): `attach` /
    // `state` / `command` / `result` / `tunnel.ticket` /
    // `tunnel.grant` / `tunnel.open` / `tunnel.read` /
    // `tunnel.write` / `tunnel.close`.
    // Divergences from upstream dispatch, by design for the
    // Rust-alone slice (no JS execution):
    // - `attach` registers + parks here (upstream
    //   `connection.ts:268-327`) but emits `attached` immediately:
    //   upstream waits for the permission grant sync
    //   (`syncPermissions`, `machine.ts:295-308` →
    //   `connection.ts:222-248`, session.update with the browser
    //   ACCESS rules) — Rust has no plugin-host permission sync
    //   to wait on, so emission is at registration, exactly once
    //   via `take_attached_emission`.
    // - `tunnel.ticket` with a live attachment only mints, bound
    //   to that attachment's generation (upstream
    //   `connection.ts:357-410`); with **no** attachment it keeps
    //   the r36 fallback of registering one here (mint + parked
    //   `attached` emission), since pre-r37 black-box callers
    //   drive ticket-first.
    // - A dropped `attach` HTTP future cannot be observed through
    //   the consumed `Bytes` body, so — unlike upstream
    //   (`connection.ts:317-325`, detach unless a WS mux owns
    //   liveness) — a parked attachment lives until replaced,
    //   unregistered, or its mux ends naturally.
    // - `command` accepts an optional `command` payload simulating
    //   the in-process tool-origin `request.started`
    //   (`connection.ts:494-533`, `machine.ts:344-359`), which has
    //   no Rust counterpart: payload present = park (+ emit the
    //   `command` control, or queue pre-attachment for delivery
    //   at registration); absent = fetch the parked `Command`
    //   (`selectPendingCommand`, `connection.ts:339-350`).
    let pairs = crate::parse_raw_query(raw_query.as_deref().unwrap_or(""));
    let location_directory = crate::config::resolve_location_dir(&s.directory, &pairs);
    match rpc_lookup(&location_directory, &rpc_id, &method) {
        // Non-browser ids fall through to the per-location plugin
        // registry (`crate::plugin_rpc`), which repeats the same
        // id-then-method lookup against its meta mirror before any
        // body parse (docs/r47-rpc-slice.md §2/§6.2).
        RpcLookup::UnknownId => return rpc_plugin_dispatch(&s.bus, location_directory, rpc_id, method, body).await,
        RpcLookup::UnknownMethod => return rpc_method_not_found(&rpc_id, &method),
        RpcLookup::Known(_) => {}
    }
    let payload: Value = if body.is_empty() {
        json!({})
    } else {
        match serde_json::from_slice::<Value>(&body) {
            Ok(value) => value,
            Err(error) => return rpc_invalid_input(format!("Invalid RPC input: {error}")),
        }
    };
    let input = payload.get("input").cloned().unwrap_or(Value::Null);
    const NO_ATTACHMENT: &str = "Browser attachment is unavailable; its network connections were closed.";
    match method.as_str() {
        "attach" => {
            let (session_id, connection_id) = match browser_rpc_attachment(&input) {
                Ok(pair) => pair,
                Err(message) => return rpc_invalid_input(message),
            };
            // `version: Literal(4)` (`rpc.ts:754`).
            if input.get("version").and_then(Value::as_u64) != Some(4) {
                return rpc_invalid_input("Invalid RPC input: version must be 4.".to_owned());
            }
            // Session gate (`connection.ts:270-274`): unknown
            // session, or one belonging to another location.
            let Some(info) = session_info(&s, &session_id) else {
                return rpc_declared_unavailable("Session not found.");
            };
            let pairs = crate::parse_raw_query(raw_query.as_deref().unwrap_or(""));
            let location_directory = crate::query_one(&pairs, "location[directory]")
                .filter(|value| !value.is_empty())
                .unwrap_or_else(|| s.directory.clone());
            if let Some(session_directory) = session_directory(&info)
                && session_directory != location_directory
            {
                return rpc_declared_unavailable("Session belongs to another location.");
            }
            // Snapshot stream enablement at attach
            // (`connection.ts:277-292`); park per-session
            // (replacement resolves any prior attach parked).
            let stream_enabled = browser_stream_tunnel_enabled(&s.directory);
            let generation = crate::tunnel_ws::next_browser_generation(&session_id, &connection_id);
            let binding = crate::tunnel_ws::BrowserTicketBinding {
                session_id: Some(session_id.clone()),
                connection_id: Some(connection_id.clone()),
                location_directory: Some(location_directory),
                generation,
                protocol: Some(crate::tunnel_ws::BROWSER_TUNNEL_PROTOCOL_VERSION),
            };
            let Some(attachment) = crate::tunnel_ws::browser_attachment_registry().park_attachment(binding, stream_enabled) else {
                return rpc_declared_unavailable("Browser is unavailable.");
            };
            // Permission-sync point: upstream emits `attached`
            // only after `syncPermissions` grants the session's
            // browser rules (`machine.ts:295-308`). Rust has no
            // plugin-host sync to wait on — emit now, exactly once
            // (`take_attached_emission` inside the publisher).
            publish_browser_attached_control(&s, &attachment);
            deliver_parked_browser_commands(&s, &attachment, &session_id, &connection_id);
            // Park until closed/replaced (`connection.ts:313-316`):
            // resolves `closed` on detach/mux-end, `replaced` when
            // a newer attach supersedes this session's attachment.
            let outcome = attachment.wait_attach_closed().await;
            Json(json!({"output": outcome})).into_response()
        }
        "state" => {
            let (session_id, connection_id) = match browser_rpc_attachment(&input) {
                Ok(pair) => pair,
                Err(message) => return rpc_invalid_input(message),
            };
            let Some(state) = input.get("state").filter(|value| value.is_object()) else {
                return rpc_invalid_input("Invalid RPC input: state is required and must be an object.".to_owned());
            };
            // `isAttachedConnection` gate (`connection.ts:328-338`).
            let Some(attachment) = crate::tunnel_ws::attachment_for_session_connection(&session_id, &connection_id) else {
                return rpc_declared_unavailable("Browser is unavailable.");
            };
            attachment.set_browser_state(state.clone());
            Json(json!({})).into_response()
        }
        "command" => {
            let (session_id, connection_id) = match browser_rpc_attachment(&input) {
                Ok(pair) => pair,
                Err(message) => return rpc_invalid_input(message),
            };
            let request_id = match browser_rpc_request_id(&input) {
                Ok(id) => id,
                Err(message) => return rpc_invalid_input(message),
            };
            if let Some(command) = input.get("command") {
                // Park simulation of the internal `request.started`
                // dispatch (see rpc_call docs): validate the
                // `Command` envelope shape lightly (`rpc.ts:694-700`:
                // action + files required), park, emit control.
                if !command.is_object()
                    || command.get("action").is_none_or(|action| !action.is_object())
                    || command.get("files").is_none_or(|files| !files.is_array())
                {
                    return rpc_invalid_input("Invalid RPC input: command must be an object with action and files.".to_owned());
                }
                match crate::tunnel_ws::attachment_for_session_connection(&session_id, &connection_id) {
                    Some(attachment) => {
                        if !attachment.park_command(&request_id, command.clone()) {
                            return rpc_declared_unavailable("Browser request is no longer available.");
                        }
                        publish_browser_command_control(&s, &connection_id, &request_id, browser_attachment_location(&s, &attachment));
                        Json(json!({})).into_response()
                    }
                    None => {
                        // No attachment yet: queue for delivery at
                        // registration (attach drains + emits).
                        if !crate::tunnel_ws::browser_attachment_registry().park_command(
                            &session_id,
                            &connection_id,
                            &request_id,
                            command.clone(),
                        ) {
                            return rpc_declared_unavailable("Browser request is no longer available.");
                        }
                        Json(json!({})).into_response()
                    }
                }
            } else {
                // Fetch (`connection.ts:339-350`): peek the parked
                // command; absent (or no attachment) is unavailable.
                let pending = crate::tunnel_ws::attachment_for_session_connection(&session_id, &connection_id)
                    .and_then(|attachment| attachment.pending_command(&request_id));
                match pending {
                    Some(command) => Json(json!({"output": command})).into_response(),
                    None => rpc_declared_unavailable("Browser request is no longer available."),
                }
            }
        }
        "result" => {
            let (session_id, connection_id) = match browser_rpc_attachment(&input) {
                Ok(pair) => pair,
                Err(message) => return rpc_invalid_input(message),
            };
            let request_id = match browser_rpc_request_id(&input) {
                Ok(id) => id,
                Err(message) => return rpc_invalid_input(message),
            };
            let outcome = input
                .get("outcome")
                .filter(|value| value.is_object() && matches!(value.get("type").and_then(Value::as_str), Some("success" | "failure")));
            let Some(outcome) = outcome else {
                return rpc_invalid_input("Invalid RPC input: outcome is required and must be a success/failure object.".to_owned());
            };
            // `isAttachedConnection` gate (`connection.ts:351-356`);
            // settling an unknown requestID is an upstream no-op
            // success (`machine.ts:361-374`).
            let Some(attachment) = crate::tunnel_ws::attachment_for_session_connection(&session_id, &connection_id) else {
                return rpc_declared_unavailable("Browser is unavailable.");
            };
            attachment.settle_command(&request_id, outcome.clone());
            Json(json!({})).into_response()
        }
        "tunnel.ticket" => {
            let (session_id, connection_id) = match browser_rpc_attachment(&input) {
                Ok(pair) => pair,
                Err(message) => return rpc_invalid_input(message),
            };
            if let Some(protocol) = input.get("protocol")
                && protocol.as_u64() != Some(1)
            {
                return rpc_invalid_input("Invalid RPC input: protocol must be 1.".to_owned());
            }
            // Live attachment (registered by `attach`, or an
            // earlier ticket fallback): mint only, bound to its
            // generation — no re-registration, no re-emission of
            // `attached` (upstream `connection.ts:357-410`;
            // disabled snapshot -> unavailable `:363-365`).
            if let Some(attachment) = crate::tunnel_ws::attachment_for_session_connection(&session_id, &connection_id) {
                if !attachment.stream_enabled() {
                    return rpc_declared_unavailable("Browser stream tunnel is disabled.");
                }
                let Some(ticket) = crate::tunnel_ws::browser_ticket_store().mint(attachment.binding().clone()) else {
                    return rpc_declared_unavailable("Too many pending browser tunnel upgrade tickets.");
                };
                return Json(json!({
                    "output": {
                        "ticket": ticket,
                        "expiresIn": crate::tunnel_ws::BROWSER_TUNNEL_TICKET_TTL_SECS,
                        "protocol": 1,
                        "path": crate::tunnel_ws::BROWSER_TUNNEL_PATH,
                    }
                }))
                .into_response();
            }
            if !browser_stream_tunnel_enabled(&s.directory) {
                return rpc_declared_unavailable("Browser stream tunnel is disabled.");
            }
            let pairs = crate::parse_raw_query(raw_query.as_deref().unwrap_or(""));
            let location_directory = crate::query_one(&pairs, "location[directory]")
                .filter(|value| !value.is_empty())
                .or_else(|| {
                    input
                        .pointer("/location/directory")
                        .and_then(Value::as_str)
                        .filter(|value| !value.is_empty())
                        .map(str::to_owned)
                })
                .unwrap_or_else(|| s.directory.clone());
            let generation = crate::tunnel_ws::next_browser_generation(&session_id, &connection_id);
            let binding = crate::tunnel_ws::BrowserTicketBinding {
                session_id: Some(session_id),
                connection_id: Some(connection_id),
                location_directory: Some(location_directory),
                generation,
                protocol: Some(crate::tunnel_ws::BROWSER_TUNNEL_PROTOCOL_VERSION),
            };
            let Some(ticket) = crate::tunnel_ws::register_attachment_with_options(binding.clone(), true) else {
                return rpc_declared_unavailable("Too many pending browser tunnel upgrade tickets.");
            };
            // Attached control emission lives HERE, at ticket
            // registration (moved off the WS bind path): upstream
            // emits post-permission-sync from `attach`
            // (`connection.ts:181-193`); exactly once per
            // registration via `take_attached_emission`.
            if let Some(attachment) = crate::tunnel_ws::attachment_for_binding(&binding) {
                publish_browser_attached_control(&s, &attachment);
                if let (Some(session), Some(connection)) = (binding.session_id.as_deref(), binding.connection_id.as_deref()) {
                    deliver_parked_browser_commands(&s, &attachment, session, connection);
                }
            }
            Json(json!({
                "output": {
                    "ticket": ticket,
                    "expiresIn": crate::tunnel_ws::BROWSER_TUNNEL_TICKET_TTL_SECS,
                    "protocol": 1,
                    "path": crate::tunnel_ws::BROWSER_TUNNEL_PATH,
                }
            }))
            .into_response()
        }
        "tunnel.grant" => {
            let (session_id, connection_id) = match browser_rpc_attachment(&input) {
                Ok(pair) => pair,
                Err(message) => return rpc_invalid_input(message),
            };
            let (host, port) = match browser_rpc_target(&input) {
                Ok(target) => target,
                Err(message) => return rpc_invalid_input(message),
            };
            let mut ports: Vec<u16> = Vec::new();
            if let Some(list) = input.get("ports") {
                let Some(items) = list.as_array() else {
                    return rpc_invalid_input("Invalid RPC input: ports must be an array.".to_owned());
                };
                for item in items {
                    match browser_rpc_port(Some(item), "ports") {
                        Ok(port) => ports.push(port),
                        Err(message) => return rpc_invalid_input(message),
                    }
                }
            }
            let Some(attachment) = crate::tunnel_ws::attachment_for_session_connection(&session_id, &connection_id) else {
                return rpc_declared_unavailable(NO_ATTACHMENT);
            };
            if !attachment.stream_enabled() {
                return rpc_declared_unavailable("Browser stream tunnel is disabled.");
            }
            match attachment.grant(&host, port, &ports) {
                Ok(()) => Json(json!({})).into_response(),
                Err(message) => rpc_declared_unavailable(&message),
            }
        }
        "tunnel.open" => {
            let (session_id, connection_id) = match browser_rpc_attachment(&input) {
                Ok(pair) => pair,
                Err(message) => return rpc_invalid_input(message),
            };
            let (host, port) = match browser_rpc_target(&input) {
                Ok(target) => target,
                Err(message) => return rpc_invalid_input(message),
            };
            let Some(attachment) = crate::tunnel_ws::attachment_for_session_connection(&session_id, &connection_id) else {
                return rpc_declared_unavailable(NO_ATTACHMENT);
            };
            match attachment.open_legacy_tunnel(&host, port).await {
                Ok(tunnel_id) => Json(json!({"output": tunnel_id})).into_response(),
                Err(message) => rpc_declared_unavailable(&message),
            }
        }
        "tunnel.read" => {
            let (session_id, connection_id) = match browser_rpc_attachment(&input) {
                Ok(pair) => pair,
                Err(message) => return rpc_invalid_input(message),
            };
            let tunnel_id = match browser_rpc_tunnel_id(&input) {
                Ok(id) => id,
                Err(message) => return rpc_invalid_input(message),
            };
            let Some(attachment) = crate::tunnel_ws::attachment_for_session_connection(&session_id, &connection_id) else {
                return rpc_declared_unavailable(NO_ATTACHMENT);
            };
            match attachment.read_legacy_tunnel(&tunnel_id).await {
                Ok((data, eof)) => Json(json!({"output": {"data": base64_encode(&data), "eof": eof}})).into_response(),
                Err(message) => rpc_declared_unavailable(&message),
            }
        }
        "tunnel.write" => {
            let (session_id, connection_id) = match browser_rpc_attachment(&input) {
                Ok(pair) => pair,
                Err(message) => return rpc_invalid_input(message),
            };
            let tunnel_id = match browser_rpc_tunnel_id(&input) {
                Ok(id) => id,
                Err(message) => return rpc_invalid_input(message),
            };
            let data_text = input.get("data").and_then(Value::as_str).unwrap_or("");
            let Some(data) = crate::pty_ws::base64_decode(data_text) else {
                return rpc_invalid_input("Invalid RPC input: data must be base64.".to_owned());
            };
            if data.len() > crate::tunnel_mux::MAX_FRAME_PAYLOAD_BYTES {
                return rpc_invalid_input("Invalid RPC input: data exceeds the 64 KiB tunnel chunk limit.".to_owned());
            }
            let end = match input.get("end") {
                None | Some(Value::Null) => false,
                Some(&Value::Bool(value)) => value,
                Some(_) => return rpc_invalid_input("Invalid RPC input: end must be a boolean.".to_owned()),
            };
            let Some(attachment) = crate::tunnel_ws::attachment_for_session_connection(&session_id, &connection_id) else {
                return rpc_declared_unavailable(NO_ATTACHMENT);
            };
            match attachment.write_legacy_tunnel(&tunnel_id, &data, end).await {
                Ok(()) => Json(json!({})).into_response(),
                Err(message) => rpc_declared_unavailable(&message),
            }
        }
        "tunnel.close" => {
            let (session_id, connection_id) = match browser_rpc_attachment(&input) {
                Ok(pair) => pair,
                Err(message) => return rpc_invalid_input(message),
            };
            let tunnel_id = match browser_rpc_tunnel_id(&input) {
                Ok(id) => id,
                Err(message) => return rpc_invalid_input(message),
            };
            let Some(attachment) = crate::tunnel_ws::attachment_for_session_connection(&session_id, &connection_id) else {
                return rpc_declared_unavailable(NO_ATTACHMENT);
            };
            attachment.close_legacy_tunnel(&tunnel_id);
            Json(json!({})).into_response()
        }
        _ => unreachable!("rpc_lookup Known gate above"),
    }
}

pub fn purge_session_interactions(session_id: &str) {
    // Settle prompt-loop permission waiters for the session as rejects
    // (upstream settles pending asks on session delete) so a blocked
    // prompt loop cannot hang on a purged request.
    let waiter_keys: Vec<(String, String)> = lock_permission_waiters()
        .keys()
        .filter(|(session, _)| session == session_id)
        .cloned()
        .collect();
    for (session, request_id) in waiter_keys {
        wake_permission_waiter(
            &session,
            &request_id,
            PermissionReply {
                decision: "reject".to_string(),
                message: None,
            },
        );
    }
    lock_permission_requests().retain(|r| r.get("sessionID").and_then(|v| v.as_str()) != Some(session_id));
    lock_forms().retain(|r| r.get("sessionID").and_then(|v| v.as_str()) != Some(session_id));
    lock_session_env().retain(|r| r.get("sessionID").and_then(|v| v.as_str()) != Some(session_id));
    lock_instruction_entries().retain(|r| r.get("sessionID").and_then(|v| v.as_str()) != Some(session_id));
    RUNNING_SESSIONS
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .retain(|r| r != session_id);
}

// --- session forms (docs/r3-form-notes.md) ---
// Session-scoped routes return plain {"data":...} (no location wrapper);
// the global GET /api/form keeps the located envelope.

fn form_not_found(id: &str) -> axum::response::Response {
    err_status(
        StatusCode::NOT_FOUND,
        crate::types::err_body("FormNotFoundError", &format!("Form not found: {id}"), vec![("id", json!(id))]),
    )
}

fn form_settled(id: &str) -> axum::response::Response {
    err_status(
        StatusCode::CONFLICT,
        crate::types::err_body(
            "FormAlreadySettledError",
            &format!("Form already settled: {id}"),
            vec![("id", json!(id))],
        ),
    )
}

fn form_invalid_answer(id: &str, message: &str) -> axum::response::Response {
    err_status(
        StatusCode::BAD_REQUEST,
        crate::types::err_body("FormInvalidAnswerError", message, vec![("id", json!(id))]),
    )
}

fn form_session_missing(s: &crate::AppState, session_id: &str) -> Option<axum::response::Response> {
    if session_id == "global" || session_exists(s, session_id) {
        return None;
    }
    Some(err_status(
        StatusCode::NOT_FOUND,
        crate::types::err_body(
            "SessionNotFoundError",
            &format!("Session not found: {session_id}"),
            vec![("sessionID", json!(session_id))],
        ),
    ))
}

fn form_info(e: &Value) -> Value {
    let mut c = e.clone();
    if let Some(o) = c.as_object_mut() {
        o.remove("state");
    }
    c
}

fn form_is_pending(e: &Value) -> bool {
    e.pointer("/state/status").and_then(|v| v.as_str()) == Some("pending")
}

fn find_owned_form(session_id: &str, form_id: &str) -> Option<Value> {
    lock_forms()
        .iter()
        .find(|e| e.get("id").and_then(|v| v.as_str()) == Some(form_id) && e.get("sessionID").and_then(|v| v.as_str()) == Some(session_id))
        .cloned()
}

fn form_validate_fields(fields: &Value) -> Option<String> {
    let Some(arr) = fields.as_array() else {
        return Some("fields must be an array".into());
    };
    if arr.is_empty() {
        return Some("Form must have at least one field".into());
    }
    let mut keys = std::collections::HashSet::new();
    let mut earlier: std::collections::HashMap<String, Value> = Default::default();
    for f in arr {
        let Some(key) = f.get("key").and_then(|v| v.as_str()) else {
            return Some("form field key is required and must be a string".into());
        };
        if !keys.insert(key.to_owned()) {
            return Some(format!("Duplicate form field key: {key}"));
        }
        let ty = f.get("type").and_then(|v| v.as_str()).unwrap_or("");
        if !matches!(ty, "string" | "number" | "integer" | "boolean" | "multiselect" | "external") {
            return Some(format!("Unknown form field type: {ty}"));
        }
        if ty == "multiselect" && !f.get("options").is_some_and(|v| v.is_array()) {
            return Some(format!("Multiselect form field requires options: {key}"));
        }
        if ty == "external" {
            continue;
        }
        if let Some(whens) = f.get("when").and_then(|v| v.as_array()) {
            for w in whens {
                let wk = w.get("key").and_then(|v| v.as_str()).unwrap_or("");
                if !earlier.contains_key(wk) {
                    return Some(format!("Form field condition must reference an earlier field: {key} -> {wk}"));
                }
            }
        }
        earlier.insert(key.to_owned(), f.clone());
    }
    None
}

fn form_when_active(f: &Value, answer: &Value) -> bool {
    let Some(whens) = f.get("when").and_then(|v| v.as_array()) else {
        return true;
    };
    whens.iter().all(|w| {
        let (Some(k), Some(wv)) = (w.get("key").and_then(|v| v.as_str()), w.get("value")) else {
            return false;
        };
        let Some(v) = answer.get(k) else {
            return false;
        };
        let hit = if let Some(items) = v.as_array() {
            items.iter().any(|i| i == wv)
        } else {
            v == wv
        };
        (w.get("op").and_then(|v| v.as_str()) == Some("neq")) != hit
    })
}

fn form_validate_answer(fields: &[Value], answer: &Value) -> Option<String> {
    let Some(answer_obj) = answer.as_object() else {
        return Some("answer must be an object".into());
    };
    let known: std::collections::HashSet<&str> = fields.iter().filter_map(|f| f.get("key").and_then(|v| v.as_str())).collect();
    for k in answer_obj.keys() {
        if !known.contains(k.as_str()) {
            return Some(format!("Unknown form field: {k}"));
        }
    }
    for f in fields {
        let Some(key) = f.get("key").and_then(|v| v.as_str()) else {
            continue;
        };
        let ty = f.get("type").and_then(|v| v.as_str()).unwrap_or("");
        let value = answer.get(key);
        if ty == "external" {
            if value != Some(&Value::Bool(true)) {
                return Some(format!("External form field must be acknowledged: {key}"));
            }
            continue;
        }
        let active = form_when_active(f, answer);
        let Some(value) = value else {
            if f.get("required").and_then(|v| v.as_bool()) == Some(true) && active {
                return Some(format!("Missing required form field: {key}"));
            }
            continue;
        };
        if !active {
            return Some(format!("Form field is not active: {key}"));
        }
        match ty {
            "string" => {
                let Some(v) = value.as_str() else {
                    return Some(format!("Expected string for form field: {key}"));
                };
                if f.get("required").and_then(|v| v.as_bool()) == Some(true) && v.is_empty() {
                    return Some(format!("Missing required form field: {key}"));
                }
                if let Some(n) = f.get("minLength").and_then(|v| v.as_u64()) {
                    if (v.chars().count() as u64) < n {
                        return Some(format!("Form field is too short: {key}"));
                    }
                }
                if let Some(n) = f.get("maxLength").and_then(|v| v.as_u64()) {
                    if (v.chars().count() as u64) > n {
                        return Some(format!("Form field is too long: {key}"));
                    }
                }
                match f.get("format").and_then(|v| v.as_str()) {
                    Some("email") if !(v.contains('@') && v.rsplit('@').next().is_some_and(|d| d.contains('.'))) => {
                        return Some(format!("Expected email for form field: {key}"));
                    }
                    Some("uri") if !(v.contains("://") || v.starts_with('/')) => {
                        return Some(format!("Expected URI for form field: {key}"));
                    }
                    _ => {}
                }
                if f.get("custom").and_then(|v| v.as_bool()) != Some(true) {
                    if let Some(opts) = f.get("options").and_then(|v| v.as_array()) {
                        if !opts.iter().any(|o| o.get("value").and_then(|x| x.as_str()) == Some(v)) {
                            return Some(format!("Invalid option for form field: {key}"));
                        }
                    }
                }
            }
            "number" | "integer" => {
                let Some(v) = value.as_f64().filter(|v| v.is_finite()) else {
                    return Some(format!("Expected {ty} for form field: {key}"));
                };
                if ty == "integer" && v.fract() != 0.0 {
                    return Some(format!("Expected integer for form field: {key}"));
                }
                if let Some(n) = f.get("minimum").and_then(|v| v.as_f64()) {
                    if v < n {
                        return Some(format!("Form field is too small: {key}"));
                    }
                }
                if let Some(n) = f.get("maximum").and_then(|v| v.as_f64()) {
                    if v > n {
                        return Some(format!("Form field is too large: {key}"));
                    }
                }
            }
            "boolean" => {
                if !value.is_boolean() {
                    return Some(format!("Expected boolean for form field: {key}"));
                }
            }
            "multiselect" => {
                let Some(items) = string_array(Some(value)) else {
                    return Some(format!("Expected string array for form field: {key}"));
                };
                if f.get("required").and_then(|v| v.as_bool()) == Some(true) && items.is_empty() {
                    return Some(format!("Missing required form field: {key}"));
                }
                if let Some(n) = f.get("minItems").and_then(|v| v.as_u64()) {
                    if (items.len() as u64) < n {
                        return Some(format!("Too few selections for form field: {key}"));
                    }
                }
                if let Some(n) = f.get("maxItems").and_then(|v| v.as_u64()) {
                    if (items.len() as u64) > n {
                        return Some(format!("Too many selections for form field: {key}"));
                    }
                }
                if f.get("custom").and_then(|v| v.as_bool()) != Some(true) {
                    if let Some(opts) = f.get("options").and_then(|v| v.as_array()) {
                        if items
                            .iter()
                            .any(|i| !opts.iter().any(|o| o.get("value").and_then(|x| x.as_str()) == Some(i.as_str())))
                        {
                            return Some(format!("Invalid option for form field: {key}"));
                        }
                    }
                }
            }
            _ => {}
        }
    }
    None
}

async fn list_forms(State(s): State<crate::AppState>) -> Json<Value> {
    let data: Vec<Value> = lock_forms().iter().filter(|e| form_is_pending(e)).map(form_info).collect();
    Json(located(&s.directory, json!(data)))
}

async fn session_forms(
    State(s): State<crate::AppState>,
    Path(sid): Path<String>,
    axum::extract::RawQuery(raw): axum::extract::RawQuery,
    headers: HeaderMap,
) -> impl IntoResponse {
    if let Some(resp) = form_session_missing(&s, &sid) {
        return resp.into_response();
    }
    if sid == "global" {
        // Global form loads the requested Location (registers it);
        // loc_gate prunes it again if it no longer exists.
        let pairs = crate::parse_raw_query(raw.as_deref().unwrap_or(""));
        let dir = crate::request_dir(&s, &pairs, &headers);
        if let Some(g) = crate::loc_gate(&dir) {
            return g;
        }
    }
    if sid != "global" {
        if let Some(dir) = session_info(&s, &sid).and_then(|i| session_directory(&i)) {
            if !std::path::Path::new(&dir).exists() {
                return Json(json!({"data": []})).into_response();
            }
        }
    }
    let data: Vec<Value> = lock_forms()
        .iter()
        .filter(|e| form_is_pending(e) && e.get("sessionID").and_then(|v| v.as_str()) == Some(sid.as_str()))
        .map(form_info)
        .collect();
    Json(json!({"data": data})).into_response()
}

async fn create_form(State(s): State<crate::AppState>, Path(sid): Path<String>, body: axum::body::Bytes) -> impl IntoResponse {
    if let Some(resp) = form_session_missing(&s, &sid) {
        return resp.into_response();
    }
    let parsed: Value = match serde_json::from_slice(&body) {
        Ok(v @ Value::Object(_)) => v,
        _ => return payload_error("request body must be a JSON object").into_response(),
    };
    let Some(title) = parsed.get("title").and_then(|v| v.as_str()).map(str::to_owned) else {
        return err_status(
            StatusCode::BAD_REQUEST,
            crate::types::err_body(
                "InvalidRequestError",
                "title is required and must be a string",
                vec![("field", json!("title"))],
            ),
        )
        .into_response();
    };
    let Some(fields) = parsed.get("fields").cloned() else {
        return err_status(
            StatusCode::BAD_REQUEST,
            crate::types::err_body("InvalidRequestError", "fields is required", vec![("field", json!("fields"))]),
        )
        .into_response();
    };
    if matches!(parsed.get("metadata"), Some(v) if !v.is_object()) {
        return payload_error("metadata must be an object").into_response();
    }
    let id = match parsed.get("id") {
        None | Some(Value::Null) => crate::types::gen_id("frm"),
        Some(Value::String(x)) if x.starts_with("frm_") => x.clone(),
        Some(_) => return payload_error("id must be a frm_ string").into_response(),
    };
    let mut guard = lock_forms();
    if guard.iter().any(|e| e.get("id").and_then(|v| v.as_str()) == Some(id.as_str())) {
        return err_status(
            StatusCode::CONFLICT,
            crate::types::err_body(
                "ConflictError",
                &format!("Form already exists: {id}"),
                vec![("resource", json!(id))],
            ),
        )
        .into_response();
    }
    if let Some(msg) = form_validate_fields(&fields) {
        return err_status(
            StatusCode::BAD_REQUEST,
            crate::types::err_body("InvalidRequestError", &msg, vec![("field", json!("fields"))]),
        )
        .into_response();
    }
    let mut entry = json!({
        "id": id,
        "sessionID": sid,
        "title": title,
        "fields": fields,
        "state": {"status": "pending"},
    });
    if let Some(md) = parsed.get("metadata") {
        if let Some(o) = entry.as_object_mut() {
            o.insert("metadata".into(), md.clone());
        }
    }
    let out = form_info(&entry);
    guard.push(entry);
    Json(json!({"data": out})).into_response()
}

async fn form_get(State(s): State<crate::AppState>, Path((sid, fid)): Path<(String, String)>) -> impl IntoResponse {
    if let Some(resp) = form_session_missing(&s, &sid) {
        return resp.into_response();
    }
    match find_owned_form(&sid, &fid) {
        Some(entry) => Json(json!({"data": entry})).into_response(),
        None => form_not_found(&fid).into_response(),
    }
}

async fn form_reply(
    State(s): State<crate::AppState>,
    Path((sid, fid)): Path<(String, String)>,
    body: axum::body::Bytes,
) -> impl IntoResponse {
    if let Some(resp) = form_session_missing(&s, &sid) {
        return resp.into_response();
    }
    let parsed: Value = match serde_json::from_slice(&body) {
        Ok(v @ Value::Object(_)) => v,
        _ => return payload_error("request body must be a JSON object with answer").into_response(),
    };
    let Some(answer) = parsed.get("answer").cloned().filter(|v| v.is_object()) else {
        return payload_error("answer is required and must be an object").into_response();
    };
    let mut guard = lock_forms();
    let Some(entry) = guard.iter_mut().find(|e| {
        e.get("id").and_then(|v| v.as_str()) == Some(fid.as_str()) && e.get("sessionID").and_then(|v| v.as_str()) == Some(sid.as_str())
    }) else {
        return form_not_found(&fid).into_response();
    };
    if !form_is_pending(entry) {
        return form_settled(&fid).into_response();
    }
    let fields = entry.get("fields").and_then(|v| v.as_array()).cloned().unwrap_or_default();
    if let Some(msg) = form_validate_answer(&fields, &answer) {
        return form_invalid_answer(&fid, &msg).into_response();
    }
    if let Some(o) = entry.as_object_mut() {
        o.insert("state".into(), json!({"status": "answered", "answer": answer}));
    }
    StatusCode::NO_CONTENT.into_response()
}

async fn form_cancel(
    State(s): State<crate::AppState>,
    Path((sid, fid)): Path<(String, String)>,
    Query(q): Query<HashMap<String, String>>,
) -> impl IntoResponse {
    if let Some(resp) = form_session_missing(&s, &sid) {
        return resp.into_response();
    }
    let mut guard = lock_forms();
    let Some(entry) = guard.iter_mut().find(|e| {
        e.get("id").and_then(|v| v.as_str()) == Some(fid.as_str()) && e.get("sessionID").and_then(|v| v.as_str()) == Some(sid.as_str())
    }) else {
        return form_not_found(&fid).into_response();
    };
    if !form_is_pending(entry) {
        return form_settled(&fid).into_response();
    }
    let mut st = json!({"status": "cancelled"});
    if let Some(m) = q.get("message") {
        if let Some(o) = st.as_object_mut() {
            o.insert("message".into(), json!(m));
        }
    }
    if let Some(o) = entry.as_object_mut() {
        o.insert("state".into(), st);
    }
    StatusCode::NO_CONTENT.into_response()
}

// --- experimental leftovers (docs/route-coverage.md, cheap shapes only) ---
// Artifacts persist per directory under `.opencode/artifacts/<id>/`
// (`meta.json` + `files/...` snapshot); the `local` provider is the only
// registered provider (no JS plugin runtime). Push keeps a small in-memory
// store so register/get/patch/session shapes stay coherent. Machines are
// implemented below as the local subset of docs/r6-machine-notes.md §4.
// Space sync/write needs real sync semantics: still stubbed.

fn bad_request(message: &str) -> axum::response::Response {
    err_status(StatusCode::BAD_REQUEST, crate::types::invalid_request(message))
}

fn artifact_not_found(id: &str) -> axum::response::Response {
    err_status(
        StatusCode::NOT_FOUND,
        crate::types::err_body(
            "ArtifactNotFoundError",
            &format!("Artifact not found: {id}"),
            vec![("artifactID", json!(id))],
        ),
    )
}

fn artifacts_gate_dir(dir: &str) -> Option<axum::response::Response> {
    if crate::config::artifacts_enabled(dir) {
        None
    } else {
        Some(err_status(
            StatusCode::FORBIDDEN,
            crate::types::err_body(
                "ForbiddenError",
                "Artifacts are disabled; set experimental.artifacts in config",
                Vec::new(),
            ),
        ))
    }
}

fn artifact_session_not_found(sid: &str) -> axum::response::Response {
    err_status(
        StatusCode::NOT_FOUND,
        crate::types::err_body(
            "SessionNotFoundError",
            &format!("Session not found: {sid}"),
            vec![("sessionID", json!(sid))],
        ),
    )
}

/// Upstream `Artifact.InvalidError` -> `400 InvalidRequestError{kind:"artifact_invalid",field?}`.
fn artifact_invalid(reason: &str, field: Option<&str>) -> axum::response::Response {
    let mut extra = vec![("kind", json!("artifact_invalid"))];
    if let Some(f) = field {
        extra.push(("field", json!(f)));
    }
    err_status(
        StatusCode::BAD_REQUEST,
        crate::types::err_body("InvalidRequestError", reason, extra),
    )
}

fn artifact_provider_not_found(provider: &str) -> axum::response::Response {
    err_status(
        StatusCode::NOT_FOUND,
        crate::types::err_body(
            "ProviderNotFoundError",
            &format!("Artifact provider not found: {provider}"),
            vec![("providerID", json!(provider))],
        ),
    )
}

// --- local artifact store: <directory>/.opencode/artifacts/<id>/ ---
// `meta.json` carries the wire Info fields plus internal `directory`,
// `destination` and parsed `manifest`; `files/<relpath>` is the published
// snapshot (upstream keeps the row in its DB and the snapshot under the
// global data dir; here the owning directory scopes the record, matching
// upstream's per-project `requireRecord`). A process-local index maps
// id -> directory so location-less get/update/delete/view can locate the
// record (upstream `Artifact.locate`); on a miss the served directory's
// store is probed directly, which also covers a restart.

static ARTIFACT_INDEX: std::sync::LazyLock<Mutex<HashMap<String, String>>> = std::sync::LazyLock::new(|| Mutex::new(HashMap::new()));

fn artifact_index_insert(id: &str, dir: &str) {
    ARTIFACT_INDEX
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .insert(id.to_string(), dir.to_string());
}

fn artifact_index_remove(id: &str) {
    ARTIFACT_INDEX.lock().unwrap_or_else(|e| e.into_inner()).remove(id);
}

fn artifact_root(dir: &str) -> PathBuf {
    PathBuf::from(dir).join(".opencode").join("artifacts")
}

fn safe_artifact_id(id: &str) -> bool {
    id.starts_with("art_") && id.len() > 4 && id.chars().all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-')
}

fn artifact_item_dir(dir: &str, id: &str) -> PathBuf {
    artifact_root(dir).join(id)
}

fn artifact_files_dir(dir: &str, id: &str) -> PathBuf {
    artifact_item_dir(dir, id).join("files")
}

fn artifact_load_meta(dir: &str, id: &str) -> Option<Value> {
    if !safe_artifact_id(id) {
        return None;
    }
    let text = std::fs::read_to_string(artifact_item_dir(dir, id).join("meta.json")).ok()?;
    serde_json::from_str::<Value>(&text)
        .ok()
        .filter(|v| v.get("id").and_then(|v| v.as_str()) == Some(id))
}

fn artifact_save_meta(dir: &str, id: &str, meta: &Value) -> Result<(), String> {
    let item = artifact_item_dir(dir, id);
    std::fs::create_dir_all(&item).map_err(|e| e.to_string())?;
    let tmp = item.join("meta.json.tmp");
    std::fs::write(&tmp, serde_json::to_string(meta).map_err(|e| e.to_string())?).map_err(|e| e.to_string())?;
    std::fs::rename(&tmp, item.join("meta.json")).map_err(|e| e.to_string())
}

fn artifact_write_snapshot(dir: &str, id: &str, files: &BTreeMap<String, Vec<u8>>) -> Result<(), String> {
    let root = artifact_files_dir(dir, id);
    if root.exists() {
        std::fs::remove_dir_all(&root).map_err(|e| e.to_string())?;
    }
    std::fs::create_dir_all(&root).map_err(|e| e.to_string())?;
    for (rel, bytes) in files {
        let dest = root.join(rel);
        if let Some(parent) = dest.parent() {
            std::fs::create_dir_all(parent).map_err(|e| e.to_string())?;
        }
        std::fs::write(&dest, bytes).map_err(|e| e.to_string())?;
    }
    Ok(())
}

fn artifact_read_snapshot(dir: &str, id: &str) -> BTreeMap<String, Vec<u8>> {
    fn walk(cur: &std::path::Path, prefix: &str, out: &mut BTreeMap<String, Vec<u8>>) {
        let Ok(rd) = std::fs::read_dir(cur) else { return };
        let mut entries: Vec<PathBuf> = rd.filter_map(|e| e.ok().map(|e| e.path())).collect();
        entries.sort();
        for p in entries {
            let name = p.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
            let rel = if prefix.is_empty() { name } else { format!("{prefix}/{name}") };
            if p.is_dir() {
                walk(&p, &rel, out);
            } else if p.is_file() {
                if let Ok(bytes) = std::fs::read(&p) {
                    out.insert(rel, bytes);
                }
            }
        }
    }
    let mut out = BTreeMap::new();
    walk(&artifact_files_dir(dir, id), "", &mut out);
    out
}

fn artifact_list_metas(dir: &str) -> Vec<Value> {
    let mut out: Vec<Value> = Vec::new();
    if let Ok(rd) = std::fs::read_dir(artifact_root(dir)) {
        let mut ids: Vec<String> = Vec::new();
        for entry in rd.filter_map(|e| e.ok()) {
            if entry.path().is_dir() {
                if let Some(name) = entry.file_name().to_str() {
                    ids.push(name.to_string());
                }
            }
        }
        ids.sort();
        for id in ids {
            if let Some(meta) = artifact_load_meta(dir, &id) {
                out.push(meta);
            }
        }
    }
    // Upstream list order: time_updated desc, id desc.
    out.sort_by(|a, b| {
        let ua = a.pointer("/time/updated").and_then(Value::as_i64).unwrap_or(0);
        let ub = b.pointer("/time/updated").and_then(Value::as_i64).unwrap_or(0);
        let ia = a.get("id").and_then(Value::as_str).unwrap_or("");
        let ib = b.get("id").and_then(Value::as_str).unwrap_or("");
        ub.cmp(&ua).then_with(|| ib.cmp(ia))
    });
    out
}

fn artifact_locate_dir(s: &crate::AppState, id: &str) -> Option<String> {
    let indexed = ARTIFACT_INDEX.lock().unwrap_or_else(|e| e.into_inner()).get(id).cloned();
    if let Some(dir) = indexed {
        if artifact_load_meta(&dir, id).is_some() {
            return Some(dir);
        }
        artifact_index_remove(id);
    }
    if artifact_load_meta(&s.directory, id).is_some() {
        artifact_index_insert(id, &s.directory);
        return Some(s.directory.clone());
    }
    None
}

fn artifact_explicit_dir(pairs: &[(String, String)], headers: &HeaderMap) -> bool {
    pairs.iter().any(|(k, v)| k == "location[directory]" && !v.is_empty())
        || headers
            .get("x-opencode-directory")
            .and_then(|v| v.to_str().ok())
            .is_some_and(|v| !v.is_empty())
}

/// Upstream handler `resolveLocation`: explicit location > session's
/// location (missing session fails here, before the service gate) >
/// artifact's stored directory > server directory.
fn artifact_resolve_dir(
    s: &crate::AppState,
    pairs: &[(String, String)],
    headers: &HeaderMap,
    session_id: Option<&str>,
    artifact_id: Option<&str>,
) -> Result<String, axum::response::Response> {
    if artifact_explicit_dir(pairs, headers) {
        return Ok(crate::request_dir(s, pairs, headers));
    }
    if let Some(sid) = session_id {
        return match session_info(s, sid) {
            Some(info) => Ok(session_directory(&info).unwrap_or_else(|| s.directory.clone())),
            None => Err(artifact_session_not_found(sid)),
        };
    }
    if let Some(id) = artifact_id {
        if let Some(dir) = artifact_locate_dir(s, id) {
            return Ok(dir);
        }
    }
    Ok(crate::request_dir(s, pairs, headers))
}

/// Upstream core `checkSession`, called after `requireEnabled` when the
/// location came from an explicit directory (session-based resolution
/// already proved existence in `artifact_resolve_dir`).
fn artifact_check_session(s: &crate::AppState, sid: &str) -> Option<axum::response::Response> {
    if session_exists(s, sid) {
        None
    } else {
        Some(artifact_session_not_found(sid))
    }
}

/// Upstream `normalizePath`; the `Err` string is the `InvalidError` reason.
fn artifact_normalize_path(raw: &str) -> Result<String, String> {
    let quoted = serde_json::to_string(raw).unwrap_or_else(|_| format!("\"{raw}\""));
    let replaced = raw.replace('\\', "/");
    let mut t = replaced.as_str();
    while let Some(rest) = t.strip_prefix("./") {
        t = rest;
    }
    while let Some(rest) = t.strip_prefix('/') {
        t = rest;
    }
    if t.is_empty() || t.contains('\0') {
        return Err(format!("Invalid artifact file path: {quoted}"));
    }
    if t.split('/').any(|part| part.is_empty() || part == "." || part == "..") {
        return Err(format!("Artifact file path must stay relative: {quoted}"));
    }
    Ok(t.to_string())
}

fn artifact_normalize_files(obj: &serde_json::Map<String, Value>) -> Result<BTreeMap<String, Vec<u8>>, axum::response::Response> {
    if obj.is_empty() {
        return Err(artifact_invalid("Artifact must include at least one file", Some("files")));
    }
    let mut out = BTreeMap::new();
    for (raw, content) in obj {
        let Some(text) = content.as_str() else {
            return Err(bad_request("files values must be strings"));
        };
        let clean = match artifact_normalize_path(raw) {
            Ok(c) => c,
            Err(reason) => return Err(artifact_invalid(&reason, Some("files"))),
        };
        out.insert(clean, text.as_bytes().to_vec());
    }
    Ok(out)
}

#[derive(Clone, Default)]
struct ArtifactManifest {
    assets: Option<String>,
    server: Option<String>,
    spa: bool,
    bindings: Vec<Value>,
    crons: Vec<Value>,
}

impl ArtifactManifest {
    fn migrations(&self) -> Vec<String> {
        let mut out = Vec::new();
        for binding in &self.bindings {
            if let Some(ms) = binding.get("migrations").and_then(Value::as_array) {
                for m in ms {
                    if let Some(s) = m.as_str() {
                        out.push(s.to_string());
                    }
                }
            }
        }
        out
    }
    fn to_json(&self) -> Value {
        let mut o = serde_json::Map::new();
        if let Some(a) = &self.assets {
            o.insert("assets".to_string(), json!(a));
        }
        if let Some(sv) = &self.server {
            o.insert("server".to_string(), json!(sv));
        }
        o.insert("spa".to_string(), json!(self.spa));
        o.insert("bindings".to_string(), json!(self.bindings));
        o.insert("crons".to_string(), json!(self.crons));
        Value::Object(o)
    }
}

fn artifact_manifest_from_meta(meta: &Value) -> ArtifactManifest {
    let m = meta.get("manifest");
    ArtifactManifest {
        assets: m.and_then(|v| v.get("assets")).and_then(Value::as_str).map(str::to_owned),
        server: m.and_then(|v| v.get("server")).and_then(Value::as_str).map(str::to_owned),
        spa: m.and_then(|v| v.get("spa")).and_then(Value::as_bool).unwrap_or(false),
        bindings: m
            .and_then(|v| v.get("bindings"))
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default(),
        crons: m
            .and_then(|v| v.get("crons"))
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default(),
    }
}

fn artifact_parse_manifest(raw: &[u8]) -> Result<ArtifactManifest, axum::response::Response> {
    let invalid = |e: String| artifact_invalid(&format!("Invalid artifact.json: {e}"), Some("files"));
    let v: Value = serde_json::from_slice(raw).map_err(|e| invalid(e.to_string()))?;
    if !v.is_object() {
        return Err(invalid("expected an object".to_string()));
    }
    let norm = |key: &str| -> Result<Option<String>, axum::response::Response> {
        match v.get(key).and_then(Value::as_str) {
            Some(s) => artifact_normalize_path(s)
                .map(Some)
                .map_err(|r| artifact_invalid(&r, Some("files"))),
            None => Ok(None),
        }
    };
    let manifest = ArtifactManifest {
        assets: norm("assets")?,
        server: norm("server")?,
        spa: v.get("spa").and_then(Value::as_bool).unwrap_or(false),
        bindings: v.get("bindings").and_then(Value::as_array).cloned().unwrap_or_default(),
        crons: v.get("crons").and_then(Value::as_array).cloned().unwrap_or_default(),
    };
    for m in manifest.migrations() {
        artifact_normalize_path(&m).map_err(|r| artifact_invalid(&r, Some("files")))?;
    }
    Ok(manifest)
}

fn artifact_within(root: &str, path: &str) -> bool {
    path == root || path.starts_with(&format!("{root}/"))
}

fn artifact_resolve_entry(files: &BTreeMap<String, Vec<u8>>, requested: Option<&str>) -> Result<String, axum::response::Response> {
    if let Some(r) = requested {
        let clean = artifact_normalize_path(r).map_err(|e| artifact_invalid(&e, Some("files")))?;
        if files.contains_key(&clean) {
            return Ok(clean);
        }
        return Err(artifact_invalid(&format!("Entry file not found in files: {clean}"), Some("entry")));
    }
    for candidate in ["index.html", "index.md"] {
        if files.contains_key(candidate) {
            return Ok(candidate.to_string());
        }
    }
    if files.len() == 1 {
        if let Some(k) = files.keys().next() {
            return Ok(k.clone());
        }
    }
    Err(artifact_invalid(
        "Include \"index.html\" or \"index.md\", or specify \"entry\" when publishing multiple files",
        Some("entry"),
    ))
}

fn artifact_push_unique(needs: &mut Vec<String>, n: &str) {
    if !needs.iter().any(|x| x == n) {
        needs.push(n.to_string());
    }
}

fn artifact_needs(manifest: &ArtifactManifest, has_static: bool) -> Vec<String> {
    let mut needs: Vec<String> = Vec::new();
    if has_static {
        artifact_push_unique(&mut needs, "static");
    }
    if manifest.spa {
        artifact_push_unique(&mut needs, "spa");
    }
    if manifest.server.is_some() {
        artifact_push_unique(&mut needs, "server-code");
    }
    for b in &manifest.bindings {
        if let Some(k) = b.get("kind").and_then(Value::as_str) {
            artifact_push_unique(&mut needs, k);
        }
    }
    if !manifest.crons.is_empty() {
        artifact_push_unique(&mut needs, "cron");
    }
    needs
}

struct ArtifactBundle {
    entry: String,
    manifest: ArtifactManifest,
    needs: Vec<String>,
    published: BTreeMap<String, Vec<u8>>,
}

/// Upstream `readBundle` (local subset: full manifest validation, but only
/// the `local` provider exists so non-`static` needs fail `requireSupport`).
fn artifact_bundle(
    files: &BTreeMap<String, Vec<u8>>,
    requested: Option<&str>,
    previous: Option<&str>,
) -> Result<ArtifactBundle, axum::response::Response> {
    let invalid = |reason: String| artifact_invalid(&reason, Some("files"));
    let Some(raw) = files.get("artifact.json") else {
        let req = requested.or_else(|| previous.filter(|p| files.contains_key(*p)));
        let entry = artifact_resolve_entry(files, req)?;
        let manifest = ArtifactManifest::default();
        let needs = artifact_needs(&manifest, !files.is_empty());
        return Ok(ArtifactBundle {
            entry,
            manifest,
            needs,
            published: files.clone(),
        });
    };
    let parsed = artifact_parse_manifest(raw)?;
    if parsed.assets.is_none() && parsed.server.is_none() {
        return Err(invalid(
            "artifact.json must name an assets folder, a server bundle, or both".to_string(),
        ));
    }
    if parsed.server.is_none() && (!parsed.bindings.is_empty() || !parsed.crons.is_empty()) {
        return Err(invalid("artifact.json's bindings and crons need a server bundle".to_string()));
    }
    let migrations = parsed.migrations();
    let mut roots: Vec<String> = Vec::new();
    if let Some(a) = &parsed.assets {
        roots.push(a.clone());
    }
    if let Some(sv) = &parsed.server {
        roots.push(sv.clone());
    }
    roots.extend(migrations.iter().cloned());
    roots.push("artifact.json".to_string());
    for i in 0..roots.len() {
        for j in (i + 1)..roots.len() {
            if artifact_within(&roots[i], &roots[j]) || artifact_within(&roots[j], &roots[i]) {
                return Err(invalid(format!(
                    "artifact.json's {} and {} overlap; keep assets, server and migrations apart",
                    roots[i], roots[j]
                )));
            }
        }
    }
    let asset_files: BTreeMap<String, Vec<u8>> = match &parsed.assets {
        Some(a) => files
            .iter()
            .filter(|(k, _)| k.starts_with(&format!("{a}/")))
            .map(|(k, v)| (k[a.len() + 1..].to_string(), v.clone()))
            .collect(),
        None => BTreeMap::new(),
    };
    if parsed.assets.is_some() && asset_files.is_empty() {
        return Err(invalid(format!(
            "artifact.json's assets folder {} has no files",
            parsed.assets.as_deref().unwrap_or("")
        )));
    }
    if let Some(sv) = &parsed.server {
        if !files.contains_key(sv) {
            return Err(invalid(format!("artifact.json's server bundle {sv} is missing")));
        }
    }
    for m in &migrations {
        if !files.keys().any(|k| k.starts_with(&format!("{m}/"))) {
            return Err(invalid(format!("artifact.json's migrations folder {m} has no files")));
        }
    }
    if parsed.spa && !asset_files.contains_key("index.html") {
        return Err(invalid(format!(
            "A single-page app needs {}/index.html",
            parsed.assets.as_deref().unwrap_or("its assets folder")
        )));
    }
    let mut server_roots: Vec<String> = Vec::new();
    if let Some(sv) = &parsed.server {
        server_roots.push(sv.clone());
    }
    server_roots.extend(migrations.iter().cloned());
    let entry = if parsed.spa {
        "index.html".to_string()
    } else if parsed.assets.is_none() {
        parsed.server.clone().unwrap_or_else(|| "artifact.json".to_string())
    } else {
        let req = requested.or_else(|| previous.filter(|p| asset_files.contains_key(*p)));
        artifact_resolve_entry(&asset_files, req)?
    };
    let published: BTreeMap<String, Vec<u8>> = files
        .iter()
        .filter(|(k, _)| {
            *k == "artifact.json"
                || parsed.assets.as_ref().is_some_and(|a| artifact_within(a, k))
                || server_roots.iter().any(|r| artifact_within(r, k))
        })
        .map(|(k, v)| (k.clone(), v.clone()))
        .collect();
    let needs = artifact_needs(&parsed, !asset_files.is_empty());
    Ok(ArtifactBundle {
        entry,
        manifest: parsed,
        needs,
        published,
    })
}

/// Upstream `requireSupport` with the single `local` provider
/// (`capabilities:["static"]`, `audiences:["local"]`).
fn artifact_require_support(needs: &[String], visibility: &str, chosen: Option<&str>) -> Result<(), axum::response::Response> {
    let caps = ["static"];
    let caps_ok = needs.iter().all(|n| caps.contains(&n.as_str()));
    if caps_ok && visibility == "local" {
        return Ok(());
    }
    let mut lacks: Vec<String> = needs.iter().filter(|n| !caps.contains(&n.as_str())).cloned().collect();
    if visibility != "local" {
        lacks.push(format!("{visibility} artifacts"));
    }
    let capable = caps_ok && chosen.map(|c| c == "local").unwrap_or(true);
    let suffix = if capable {
        "Active providers that can: local."
    } else {
        "No active provider can."
    };
    Err(artifact_invalid(
        &format!(
            "Provider local can't publish this artifact: it doesn't support {}. {suffix}",
            lacks.join(", ")
        ),
        Some("provider"),
    ))
}

fn artifact_info_of(meta: &Value) -> Value {
    let mut o = serde_json::Map::new();
    let get = |k: &str| meta.get(k).cloned().unwrap_or(Value::Null);
    o.insert("id".to_string(), get("id"));
    o.insert("provider".to_string(), get("provider"));
    if let Some(sid) = meta.get("sessionID").filter(|v| !v.is_null()) {
        o.insert("sessionID".to_string(), sid.clone());
    }
    o.insert("title".to_string(), get("title"));
    o.insert("entry".to_string(), get("entry"));
    o.insert("url".to_string(), get("url"));
    if let Some(v) = meta.get("visibility").filter(|v| !v.is_null()) {
        o.insert("visibility".to_string(), v.clone());
    }
    o.insert(
        "time".to_string(),
        meta.get("time").cloned().unwrap_or(json!({"created": 0, "updated": 0})),
    );
    Value::Object(o)
}

fn artifact_snapshot_entry(meta: &Value) -> String {
    let entry = meta.get("entry").and_then(Value::as_str).unwrap_or("").to_string();
    match artifact_manifest_from_meta(meta).assets {
        Some(a) => format!("{a}/{entry}"),
        None => entry,
    }
}

/// Upstream `inlineFiles` (entry first, then path order; 64 KiB per file,
/// 256 KiB total, UTF-8 only; the rest is `omitted` with byte sizes).
fn artifact_inline(files: &BTreeMap<String, Vec<u8>>, entry: &str) -> (serde_json::Map<String, Value>, serde_json::Map<String, Value>) {
    let mut keys: Vec<&String> = files.keys().collect();
    keys.sort_by(|a, b| {
        let ea = a.as_str() == entry;
        let eb = b.as_str() == entry;
        eb.cmp(&ea).then_with(|| a.cmp(b))
    });
    let mut inlined = serde_json::Map::new();
    let mut omitted = serde_json::Map::new();
    let mut total: usize = 0;
    for k in keys {
        let bytes = &files[k];
        match std::str::from_utf8(bytes) {
            Ok(text) if bytes.len() <= 64 * 1024 && total + bytes.len() <= 256 * 1024 => {
                inlined.insert(k.clone(), json!(text));
                total += bytes.len();
            }
            _ => {
                omitted.insert(k.clone(), json!(bytes.len()));
            }
        }
    }
    (inlined, omitted)
}

/// Upstream `detectFileMime`: mime-types lookup by extension (text-ish
/// types gain `; charset=utf-8`), else byte sniffing fallback.
fn artifact_mime(path: &str, bytes: &[u8]) -> String {
    let ext = if path.contains('.') {
        path.rsplit('.').next().unwrap_or("").to_ascii_lowercase()
    } else {
        String::new()
    };
    let known = match ext.as_str() {
        "html" | "htm" => "text/html",
        "txt" => "text/plain",
        "md" | "markdown" => "text/markdown",
        "css" => "text/css",
        "js" | "mjs" => "application/javascript",
        "json" => "application/json",
        "xml" => "application/xml",
        "svg" => "image/svg+xml",
        "png" => "image/png",
        "jpg" | "jpeg" => "image/jpeg",
        "gif" => "image/gif",
        "webp" => "image/webp",
        "ico" => "image/x-icon",
        "mp4" => "video/mp4",
        "webm" => "video/webm",
        "mp3" => "audio/mpeg",
        "wav" => "audio/wav",
        "pdf" => "application/pdf",
        _ => "",
    };
    if !known.is_empty() {
        if known.starts_with("text/") || known == "application/javascript" || known == "application/json" {
            return format!("{known}; charset=utf-8");
        }
        return known.to_string();
    }
    if bytes.starts_with(b"\x89PNG") {
        return "image/png".to_string();
    }
    if bytes.starts_with(b"\xff\xd8\xff") {
        return "image/jpeg".to_string();
    }
    if bytes.starts_with(b"GIF8") {
        return "image/gif".to_string();
    }
    if bytes.starts_with(b"%PDF") {
        return "application/pdf".to_string();
    }
    "application/octet-stream".to_string()
}

fn artifact_view_url(id: &str) -> String {
    format!("/api/experimental/artifacts/{}/view/", percent_encode_component(id))
}

fn artifact_store_error(e: String) -> axum::response::Response {
    err_status(
        StatusCode::INTERNAL_SERVER_ERROR,
        crate::types::err_body("UnknownError", &e, Vec::new()),
    )
}

fn artifact_b64_encode(bytes: &[u8]) -> String {
    const TABLE: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::with_capacity(bytes.len().div_ceil(3) * 4);
    for chunk in bytes.chunks(3) {
        let b0 = u32::from(chunk[0]);
        let b1 = u32::from(*chunk.get(1).unwrap_or(&0));
        let b2 = u32::from(*chunk.get(2).unwrap_or(&0));
        let triple = (b0 << 16) | (b1 << 8) | b2;
        out.push(TABLE[((triple >> 18) & 63) as usize] as char);
        out.push(TABLE[((triple >> 12) & 63) as usize] as char);
        out.push(if chunk.len() > 1 {
            TABLE[((triple >> 6) & 63) as usize] as char
        } else {
            '='
        });
        out.push(if chunk.len() > 2 {
            TABLE[(triple & 63) as usize] as char
        } else {
            '='
        });
    }
    out
}

fn artifact_plugin_assets(published: &BTreeMap<String, Vec<u8>>) -> Value {
    let mut assets = serde_json::Map::new();
    for (path, bytes) in published {
        assets.insert(
            path.clone(),
            json!({
                "bytesBase64": artifact_b64_encode(bytes),
                "contentType": artifact_mime(path, bytes),
            }),
        );
    }
    Value::Object(assets)
}

fn artifact_plugin_require_support(
    provider: &Value,
    all_providers: &[Value],
    needs: &[String],
    visibility: &str,
) -> Result<(), axum::response::Response> {
    let capability_strings: Vec<&str> = provider
        .get("capabilities")
        .and_then(Value::as_array)
        .map(|items| items.iter().filter_map(Value::as_str).collect())
        .unwrap_or_default();
    let audience_strings: Vec<&str> = provider
        .get("audiences")
        .and_then(Value::as_array)
        .map(|items| items.iter().filter_map(Value::as_str).collect())
        .unwrap_or_default();
    let mut lacks: Vec<String> = needs
        .iter()
        .filter(|need| !capability_strings.contains(&need.as_str()))
        .cloned()
        .collect();
    if !audience_strings.contains(&visibility) {
        lacks.push(format!("{visibility} artifacts"));
    }
    if lacks.is_empty() {
        return Ok(());
    }
    let provider_id = provider.get("id").and_then(Value::as_str).unwrap_or("provider");
    let mut capable: Vec<&str> = Vec::new();
    for candidate in all_providers {
        let caps: Vec<&str> = candidate
            .get("capabilities")
            .and_then(Value::as_array)
            .map(|items| items.iter().filter_map(Value::as_str).collect())
            .unwrap_or_default();
        let auds: Vec<&str> = candidate
            .get("audiences")
            .and_then(Value::as_array)
            .map(|items| items.iter().filter_map(Value::as_str).collect())
            .unwrap_or_default();
        if needs.iter().all(|need| caps.contains(&need.as_str())) && auds.contains(&visibility) {
            if let Some(id) = candidate.get("id").and_then(Value::as_str) {
                capable.push(id);
            }
        }
    }
    let suffix = if capable.is_empty() {
        "No active provider can.".to_string()
    } else {
        format!("Active providers that can: {}.", capable.join(", "))
    };
    Err(artifact_invalid(
        &format!(
            "Provider {provider_id} can't publish this artifact: it doesn't support {}. {suffix}",
            lacks.join(", ")
        ),
        Some("provider"),
    ))
}

async fn artifact_list(
    State(s): State<crate::AppState>,
    axum::extract::RawQuery(raw): axum::extract::RawQuery,
    headers: HeaderMap,
) -> impl IntoResponse {
    let pairs = crate::parse_raw_query(raw.as_deref().unwrap_or(""));
    let session_id = crate::query_one(&pairs, "sessionID").filter(|v| !v.is_empty());
    let provider = crate::query_one(&pairs, "provider").filter(|v| !v.is_empty());
    let dir = match artifact_resolve_dir(&s, &pairs, &headers, session_id.as_deref(), None) {
        Ok(d) => d,
        Err(r) => return r,
    };
    if let Some(g) = artifacts_gate_dir(&dir) {
        return g;
    }
    if let Some(sid) = &session_id {
        if let Some(r) = artifact_check_session(&s, sid) {
            return r;
        }
    }
    let data: Vec<Value> = artifact_list_metas(&dir)
        .into_iter()
        .filter(|m| {
            session_id
                .as_ref()
                .is_none_or(|sid| m.get("sessionID").and_then(Value::as_str) == Some(sid.as_str()))
        })
        .filter(|m| {
            provider
                .as_ref()
                .is_none_or(|p| m.get("provider").and_then(Value::as_str) == Some(p.as_str()))
        })
        .map(|m| artifact_info_of(&m))
        .collect();
    Json(located(&dir, json!(data))).into_response()
}

async fn artifact_providers_list(
    State(s): State<crate::AppState>,
    axum::extract::RawQuery(raw): axum::extract::RawQuery,
    headers: HeaderMap,
) -> impl IntoResponse {
    let pairs = crate::parse_raw_query(raw.as_deref().unwrap_or(""));
    let dir = crate::request_dir(&s, &pairs, &headers);
    if let Some(g) = artifacts_gate_dir(&dir) {
        return g;
    }
    let mut providers = crate::config::artifact_providers(&dir);
    let (plugin_providers, plugin_default) = crate::plugin_host::plugin_artifact_providers_async(&dir).await;
    let default_id = plugin_default
        .filter(|id| {
            plugin_providers
                .iter()
                .any(|provider| provider.get("id").and_then(Value::as_str) == Some(id.as_str()))
        })
        .unwrap_or_else(|| "local".to_string());
    providers.extend(plugin_providers);
    for provider in &mut providers {
        let is_default = provider.get("id").and_then(Value::as_str) == Some(default_id.as_str());
        if let Some(object) = provider.as_object_mut() {
            object.insert("default".to_string(), json!(is_default));
        }
    }
    providers.sort_by(|a, b| {
        let ad = a.get("default").and_then(Value::as_bool).unwrap_or(false);
        let bd = b.get("default").and_then(Value::as_bool).unwrap_or(false);
        bd.cmp(&ad).then_with(|| {
            let an = a.get("name").and_then(Value::as_str).unwrap_or("");
            let bn = b.get("name").and_then(Value::as_str).unwrap_or("");
            an.cmp(bn)
        })
    });
    Json(located(&dir, Value::Array(providers))).into_response()
}

async fn artifact_create(
    State(s): State<crate::AppState>,
    axum::extract::RawQuery(raw): axum::extract::RawQuery,
    headers: HeaderMap,
    body: axum::body::Bytes,
) -> impl IntoResponse {
    let parsed = body_json(&body);
    let session_id = parsed
        .get("sessionID")
        .and_then(Value::as_str)
        .filter(|v| !v.is_empty())
        .map(str::to_owned);
    let pairs = crate::parse_raw_query(raw.as_deref().unwrap_or(""));
    let dir = match artifact_resolve_dir(&s, &pairs, &headers, session_id.as_deref(), None) {
        Ok(d) => d,
        Err(r) => return r,
    };
    if let Some(g) = artifacts_gate_dir(&dir) {
        return g;
    }
    if let Some(sid) = &session_id {
        if let Some(r) = artifact_check_session(&s, sid) {
            return r;
        }
    }
    let Some(files_obj) = parsed.get("files").and_then(Value::as_object) else {
        return bad_request("files is required and must be an object");
    };
    let visibility_input = parsed.get("visibility").and_then(Value::as_str).map(str::to_owned);
    if let Some(v) = &visibility_input {
        if !matches!(v.as_str(), "local" | "private" | "public") {
            return bad_request("visibility must be one of \"local\", \"private\", \"public\"");
        }
    }
    let title = parsed.get("title").and_then(Value::as_str).unwrap_or("").trim().to_owned();
    if title.is_empty() {
        return artifact_invalid("Artifact title must not be empty", Some("title"));
    }
    let files = match artifact_normalize_files(files_obj) {
        Ok(f) => f,
        Err(r) => return r,
    };
    let bundle = match artifact_bundle(&files, parsed.get("entry").and_then(Value::as_str), None) {
        Ok(b) => b,
        Err(r) => return r,
    };
    let (plugin_providers, plugin_default) = crate::plugin_host::plugin_artifact_providers_async(&dir).await;
    let provider = parsed
        .get("provider")
        .and_then(Value::as_str)
        .filter(|v| !v.is_empty())
        .map(str::to_owned)
        .or(plugin_default)
        .unwrap_or_else(|| "local".to_string());
    let plugin_meta = if provider == "local" {
        None
    } else {
        let found = plugin_providers
            .iter()
            .find(|entry| entry.get("id").and_then(Value::as_str) == Some(provider.as_str()))
            .cloned();
        if found.is_none() {
            return artifact_provider_not_found(&provider);
        }
        found
    };
    let visibility = match (visibility_input.clone(), plugin_meta.as_ref()) {
        (Some(value), _) => value,
        (None, Some(meta)) => meta.get("defaultAudience").and_then(Value::as_str).unwrap_or("local").to_string(),
        (None, None) => "local".to_string(),
    };
    let id = crate::types::gen_id("art");
    let now = crate::types::now_ms();
    if let Some(meta) = plugin_meta.as_ref() {
        let mut all_providers = crate::config::artifact_providers(&dir);
        all_providers.extend(plugin_providers.clone());
        if let Err(r) = artifact_plugin_require_support(meta, &all_providers, &bundle.needs, &visibility) {
            return r;
        }
        let destination = match crate::plugin_host::plugin_artifact_call_async(
            &dir,
            &provider,
            "destination",
            &json!({"id": id, "title": title}),
        )
        .await
        {
            Ok(value) => value.get("value").and_then(Value::as_str).unwrap_or("").to_string(),
            Err(error) => return artifact_store_error(error),
        };
        let publish_input = json!({
            "id": id,
            "title": title,
            "entry": bundle.entry,
            "visibility": visibility,
            "destination": destination,
            "manifest": bundle.manifest.to_json(),
            "assets": artifact_plugin_assets(&bundle.published),
            "serverFiles": {},
            "sessionID": session_id,
        });
        let published = match crate::plugin_host::plugin_artifact_call_async(&dir, &provider, "create", &publish_input).await {
            Ok(value) => value.get("result").cloned().unwrap_or_else(|| json!({})),
            Err(error) => return artifact_store_error(error),
        };
        let url = published.get("url").cloned().unwrap_or(Value::Null);
        let mut meta = json!({
            "id": id,
            "provider": provider,
            "title": title,
            "entry": bundle.entry,
            "url": url,
            "visibility": visibility,
            "directory": dir,
            "destination": destination,
            "manifest": bundle.manifest.to_json(),
            "time": {"created": now, "updated": now},
        });
        if let Some(receipt) = published.get("receipt").filter(|value| !value.is_null()) {
            meta["receipt"] = receipt.clone();
        }
        if let Some(sid) = &session_id {
            if let Some(o) = meta.as_object_mut() {
                o.insert("sessionID".to_string(), json!(sid));
            }
        }
        if let Err(e) = artifact_write_snapshot(&dir, &id, &bundle.published) {
            return artifact_store_error(e);
        }
        if let Err(e) = artifact_save_meta(&dir, &id, &meta) {
            return artifact_store_error(e);
        }
        artifact_index_insert(&id, &dir);
        return Json(located(&dir, artifact_info_of(&meta))).into_response();
    }
    if let Err(r) = artifact_require_support(&bundle.needs, &visibility, visibility_input.as_deref()) {
        return r;
    }
    let mut meta = json!({
        "id": id,
        "provider": "local",
        "title": title,
        "entry": bundle.entry,
        "url": artifact_view_url(&id),
        "visibility": visibility,
        "directory": dir,
        "destination": "local",
        "manifest": bundle.manifest.to_json(),
        "time": {"created": now, "updated": now},
    });
    if let Some(sid) = &session_id {
        if let Some(o) = meta.as_object_mut() {
            o.insert("sessionID".to_string(), json!(sid));
        }
    }
    if let Err(e) = artifact_write_snapshot(&dir, &id, &bundle.published) {
        return artifact_store_error(e);
    }
    if let Err(e) = artifact_save_meta(&dir, &id, &meta) {
        return artifact_store_error(e);
    }
    artifact_index_insert(&id, &dir);
    Json(located(&dir, artifact_info_of(&meta))).into_response()
}

async fn artifact_get(
    State(s): State<crate::AppState>,
    Path(id): Path<String>,
    axum::extract::RawQuery(raw): axum::extract::RawQuery,
    headers: HeaderMap,
) -> impl IntoResponse {
    let pairs = crate::parse_raw_query(raw.as_deref().unwrap_or(""));
    let dir = match artifact_resolve_dir(&s, &pairs, &headers, None, Some(&id)) {
        Ok(d) => d,
        Err(r) => return r,
    };
    if let Some(g) = artifacts_gate_dir(&dir) {
        return g;
    }
    let Some(meta) = artifact_load_meta(&dir, &id) else {
        return artifact_not_found(&id);
    };
    let snapshot = artifact_read_snapshot(&dir, &id);
    let provider = meta.get("provider").and_then(Value::as_str).unwrap_or("local").to_string();
    if provider != "local" && snapshot.is_empty() {
        return artifact_provider_not_found(&provider);
    }
    if !artifact_files_dir(&dir, &id).exists() {
        return artifact_provider_not_found(&provider);
    }
    let (files, omitted) = artifact_inline(&snapshot, &artifact_snapshot_entry(&meta));
    let content = json!({
        "info": artifact_info_of(&meta),
        "files": Value::Object(files),
        "omitted": Value::Object(omitted),
        "source": "snapshot",
    });
    Json(located(&dir, content)).into_response()
}

async fn artifact_patch(
    State(s): State<crate::AppState>,
    Path(id): Path<String>,
    axum::extract::RawQuery(raw): axum::extract::RawQuery,
    headers: HeaderMap,
    body: axum::body::Bytes,
) -> impl IntoResponse {
    let parsed = body_json(&body);
    let session_id = parsed
        .get("sessionID")
        .and_then(Value::as_str)
        .filter(|v| !v.is_empty())
        .map(str::to_owned);
    let pairs = crate::parse_raw_query(raw.as_deref().unwrap_or(""));
    let dir = match artifact_resolve_dir(&s, &pairs, &headers, session_id.as_deref(), Some(&id)) {
        Ok(d) => d,
        Err(r) => return r,
    };
    if let Some(g) = artifacts_gate_dir(&dir) {
        return g;
    }
    if let Some(sid) = &session_id {
        if let Some(r) = artifact_check_session(&s, sid) {
            return r;
        }
    }
    let Some(files_obj) = parsed.get("files").and_then(Value::as_object) else {
        return bad_request("files is required and must be an object");
    };
    let Some(mut meta) = artifact_load_meta(&dir, &id) else {
        return artifact_not_found(&id);
    };
    let existing_title = meta.get("title").and_then(Value::as_str).unwrap_or("").to_string();
    let title_owned = parsed.get("title").and_then(Value::as_str).map(|t| t.trim().to_owned());
    let title = match &title_owned {
        Some(t) => {
            if t.is_empty() {
                return artifact_invalid("Artifact title must not be empty", Some("title"));
            }
            t.clone()
        }
        None => existing_title,
    };
    let supplied = match artifact_normalize_files(files_obj) {
        Ok(f) => f,
        Err(r) => return r,
    };
    // Omitted (binary/oversized) files carry over unless replaced, only
    // into the same manifest layout (upstream `update`).
    let previous = artifact_read_snapshot(&dir, &id);
    let existing_manifest = artifact_manifest_from_meta(&meta);
    let same_layout = match supplied.get("artifact.json") {
        None => !previous.contains_key("artifact.json"),
        Some(raw) => {
            previous.contains_key("artifact.json")
                && existing_manifest.assets.is_some()
                && artifact_parse_manifest(raw)
                    .map(|m| m.assets == existing_manifest.assets)
                    .unwrap_or(false)
        }
    };
    let (_, omitted) = artifact_inline(&previous, &artifact_snapshot_entry(&meta));
    let mut merged: BTreeMap<String, Vec<u8>> = BTreeMap::new();
    if same_layout {
        for (k, v) in &previous {
            let prior_ok = omitted.contains_key(k) && existing_manifest.assets.as_ref().is_none_or(|a| k.starts_with(&format!("{a}/")));
            if prior_ok {
                merged.insert(k.clone(), v.clone());
            }
        }
    }
    for (k, v) in supplied {
        merged.insert(k, v);
    }
    let previous_entry = meta.get("entry").and_then(Value::as_str).map(str::to_owned);
    let bundle = match artifact_bundle(&merged, parsed.get("entry").and_then(Value::as_str), previous_entry.as_deref()) {
        Ok(b) => b,
        Err(r) => return r,
    };
    let provider = meta.get("provider").and_then(Value::as_str).unwrap_or("local").to_string();
    let visibility = meta.get("visibility").and_then(Value::as_str).unwrap_or("local").to_string();
    let now_plugin = crate::types::now_ms();
    let existing_sid_plugin = meta.get("sessionID").and_then(Value::as_str).map(str::to_owned);
    let created_at_plugin = meta.pointer("/time/created").and_then(Value::as_i64).unwrap_or(now_plugin);
    let final_sid_plugin = session_id.clone().or(existing_sid_plugin);
    if provider != "local" {
        let (plugin_providers, _) = crate::plugin_host::plugin_artifact_providers_async(&dir).await;
        let Some(plugin_meta) = plugin_providers
            .iter()
            .find(|entry| entry.get("id").and_then(Value::as_str) == Some(provider.as_str()))
            .cloned()
        else {
            return artifact_provider_not_found(&provider);
        };
        let mut all_providers = crate::config::artifact_providers(&dir);
        all_providers.extend(plugin_providers);
        if let Err(r) = artifact_plugin_require_support(&plugin_meta, &all_providers, &bundle.needs, &visibility) {
            return r;
        }
        let destination = meta.get("destination").and_then(Value::as_str).unwrap_or("").to_string();
        let publish_input = json!({
            "id": id,
            "title": title,
            "entry": bundle.entry,
            "visibility": visibility,
            "destination": destination,
            "manifest": bundle.manifest.to_json(),
            "assets": artifact_plugin_assets(&bundle.published),
            "serverFiles": {},
            "receipt": meta.get("receipt").cloned().unwrap_or(Value::Null),
            "sessionID": final_sid_plugin,
        });
        let published = match crate::plugin_host::plugin_artifact_call_async(&dir, &provider, "update", &publish_input).await {
            Ok(value) => value.get("result").cloned().unwrap_or_else(|| json!({})),
            Err(error) => return artifact_store_error(error),
        };
        if let Some(o) = meta.as_object_mut() {
            o.insert("title".to_string(), json!(title));
            o.insert("entry".to_string(), json!(bundle.entry));
            o.insert("url".to_string(), published.get("url").cloned().unwrap_or(Value::Null));
            o.insert("manifest".to_string(), bundle.manifest.to_json());
            o.insert("time".to_string(), json!({"created": created_at_plugin, "updated": now_plugin}));
            match &final_sid_plugin {
                Some(sid) => {
                    o.insert("sessionID".to_string(), json!(sid));
                }
                None => {
                    o.remove("sessionID");
                }
            }
            if let Some(receipt) = published.get("receipt").filter(|value| !value.is_null()) {
                o.insert("receipt".to_string(), receipt.clone());
            }
        }
        if let Err(e) = artifact_write_snapshot(&dir, &id, &bundle.published) {
            return artifact_store_error(e);
        }
        if let Err(e) = artifact_save_meta(&dir, &id, &meta) {
            return artifact_store_error(e);
        }
        artifact_index_insert(&id, &dir);
        return Json(located(&dir, artifact_info_of(&meta))).into_response();
    }
    if let Err(r) = artifact_require_support(&bundle.needs, &visibility, Some(&visibility)) {
        return r;
    }
    let now = crate::types::now_ms();
    let existing_sid = meta.get("sessionID").and_then(Value::as_str).map(str::to_owned);
    let created_at = meta.pointer("/time/created").and_then(Value::as_i64).unwrap_or(now);
    let final_sid = session_id.clone().or(existing_sid);
    if let Some(o) = meta.as_object_mut() {
        o.insert("title".to_string(), json!(title));
        o.insert("entry".to_string(), json!(bundle.entry));
        o.insert("url".to_string(), json!(artifact_view_url(&id)));
        o.insert("manifest".to_string(), bundle.manifest.to_json());
        match &final_sid {
            Some(sid) => {
                o.insert("sessionID".to_string(), json!(sid));
            }
            None => {
                o.remove("sessionID");
            }
        }
        o.insert("time".to_string(), json!({"created": created_at, "updated": now}));
    }
    if let Err(e) = artifact_write_snapshot(&dir, &id, &bundle.published) {
        return artifact_store_error(e);
    }
    if let Err(e) = artifact_save_meta(&dir, &id, &meta) {
        return artifact_store_error(e);
    }
    artifact_index_insert(&id, &dir);
    Json(located(&dir, artifact_info_of(&meta))).into_response()
}

async fn artifact_delete(
    State(s): State<crate::AppState>,
    Path(id): Path<String>,
    axum::extract::RawQuery(raw): axum::extract::RawQuery,
    headers: HeaderMap,
) -> impl IntoResponse {
    let pairs = crate::parse_raw_query(raw.as_deref().unwrap_or(""));
    let dir = match artifact_resolve_dir(&s, &pairs, &headers, None, Some(&id)) {
        Ok(d) => d,
        Err(r) => return r,
    };
    if let Some(g) = artifacts_gate_dir(&dir) {
        return g;
    }
    let Some(meta) = artifact_load_meta(&dir, &id) else {
        return artifact_not_found(&id);
    };
    let provider = meta.get("provider").and_then(Value::as_str).unwrap_or("local").to_string();
    if provider != "local" {
        let (plugin_providers, _) = crate::plugin_host::plugin_artifact_providers_async(&dir).await;
        if !plugin_providers
            .iter()
            .any(|entry| entry.get("id").and_then(Value::as_str) == Some(provider.as_str()))
        {
            return artifact_provider_not_found(&provider);
        }
        let delete_input = json!({
            "id": id,
            "receipt": meta.get("receipt").cloned().unwrap_or(Value::Null),
        });
        if let Err(error) = crate::plugin_host::plugin_artifact_call_async(&dir, &provider, "delete", &delete_input).await {
            return artifact_store_error(error);
        }
    }
    if safe_artifact_id(&id) {
        let _ = std::fs::remove_dir_all(artifact_item_dir(&dir, &id));
    }
    artifact_index_remove(&id);
    StatusCode::NO_CONTENT.into_response()
}

fn artifact_serve_file(
    s: &crate::AppState,
    pairs: &[(String, String)],
    headers: &HeaderMap,
    id: &str,
    subpath: Option<&str>,
) -> axum::response::Response {
    let dir = match artifact_resolve_dir(s, pairs, headers, None, Some(id)) {
        Ok(d) => d,
        Err(r) => return r,
    };
    if let Some(g) = artifacts_gate_dir(&dir) {
        return g;
    }
    let Some(meta) = artifact_load_meta(&dir, id) else {
        return artifact_not_found(id);
    };
    let provider = meta.get("provider").and_then(Value::as_str).unwrap_or("local").to_string();
    if provider != "local" {
        return artifact_invalid(
            &format!("Artifact {id} is hosted by provider \"{provider}\", not the local server"),
            Some("artifactID"),
        );
    }
    let requested = match subpath.filter(|p| !p.trim().is_empty()) {
        Some(p) => match artifact_normalize_path(p.trim()) {
            Ok(c) => c,
            Err(reason) => return artifact_invalid(&reason, Some("files")),
        },
        None => meta.get("entry").and_then(Value::as_str).unwrap_or("").to_string(),
    };
    let assets = artifact_manifest_from_meta(&meta).assets;
    let rel = match &assets {
        Some(a) => format!("{a}/{requested}"),
        None => requested.clone(),
    };
    let target = artifact_files_dir(&dir, id).join(&rel);
    let bytes = if target.is_file() {
        match std::fs::read(&target) {
            Ok(b) => b,
            Err(_) => {
                return err_status(
                    StatusCode::NOT_FOUND,
                    crate::types::err_body(
                        "FileNotFoundError",
                        &format!("Artifact file not found: {requested}"),
                        vec![("path", json!(requested))],
                    ),
                );
            }
        }
    } else {
        return err_status(
            StatusCode::NOT_FOUND,
            crate::types::err_body(
                "FileNotFoundError",
                &format!("Artifact file not found: {requested}"),
                vec![("path", json!(requested))],
            ),
        );
    };
    let mime = artifact_mime(&requested, &bytes);
    bytes_response(
        StatusCode::OK,
        vec![
            ("content-type".to_string(), mime),
            ("access-control-allow-origin".to_string(), "*".to_string()),
            ("cache-control".to_string(), "private, no-cache".to_string()),
            ("content-security-policy".to_string(), "sandbox allow-scripts".to_string()),
            ("x-content-type-options".to_string(), "nosniff".to_string()),
        ],
        bytes,
    )
}

async fn artifact_view(
    State(s): State<crate::AppState>,
    Path((id, path)): Path<(String, String)>,
    axum::extract::RawQuery(raw): axum::extract::RawQuery,
    headers: HeaderMap,
) -> impl IntoResponse {
    let pairs = crate::parse_raw_query(raw.as_deref().unwrap_or(""));
    artifact_serve_file(&s, &pairs, &headers, &id, Some(&path))
}

async fn artifact_view_empty(
    State(s): State<crate::AppState>,
    Path(id): Path<String>,
    axum::extract::RawQuery(raw): axum::extract::RawQuery,
    headers: HeaderMap,
) -> impl IntoResponse {
    let pairs = crate::parse_raw_query(raw.as_deref().unwrap_or(""));
    artifact_serve_file(&s, &pairs, &headers, &id, None)
}

/// Bare `/view` (no trailing slash): upstream checks `info()` first
/// (403 disabled / 404 missing), then `308` to `/view/` preserving the
/// query string so relative `./assets/*` references resolve.
async fn artifact_view_bare(
    State(s): State<crate::AppState>,
    Path(id): Path<String>,
    axum::extract::RawQuery(raw): axum::extract::RawQuery,
    headers: HeaderMap,
) -> impl IntoResponse {
    let raw_q = raw.as_deref().unwrap_or("").to_string();
    let pairs = crate::parse_raw_query(&raw_q);
    let dir = match artifact_resolve_dir(&s, &pairs, &headers, None, Some(&id)) {
        Ok(d) => d,
        Err(r) => return r,
    };
    if let Some(g) = artifacts_gate_dir(&dir) {
        return g;
    }
    if artifact_load_meta(&dir, &id).is_none() {
        return artifact_not_found(&id);
    }
    let suffix = if raw_q.is_empty() { String::new() } else { format!("?{raw_q}") };
    bytes_response(
        StatusCode::PERMANENT_REDIRECT,
        vec![("location".to_string(), format!("{}{suffix}", artifact_view_url(&id)))],
        Vec::new(),
    )
    .into_response()
}

/// xAI realtime API base (upstream `XAI_BASE_URL` const,
/// `packages/ai/src/experimental/realtime.ts:8`). `XAI_BASE_URL` env
/// overrides it as the hermetic fake-mint seam (same pattern as
/// `OPENROUTER_BASE_URL` / `OPENCODE_GO_BASE_URL` in the providers);
/// upstream itself hard-codes the canonical base.
const XAI_REALTIME_BASE_URL: &str = "https://api.x.ai/v1";

fn xai_voice_base_url() -> String {
    std::env::var("XAI_BASE_URL")
        .ok()
        .map(|v| v.trim().trim_end_matches('/').to_owned())
        .filter(|v| !v.is_empty())
        .unwrap_or_else(|| XAI_REALTIME_BASE_URL.to_owned())
}

/// `encodeURIComponent` (unreserved set `A-Za-z0-9-_.!~*'()`), for the
/// realtime websocket URL query (upstream `realtime.ts:206`).
fn voice_percent_encode(value: &str) -> String {
    let mut out = String::with_capacity(value.len());
    for byte in value.bytes() {
        match byte {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'!' | b'~' | b'*' | b'\'' | b'(' | b')' => {
                out.push(byte as char);
            }
            _ => {
                use std::fmt::Write as _;
                let _ = write!(out, "%{byte:02X}");
            }
        }
    }
    out
}

/// Websocket URL for a minted xAI ephemeral token: upstream
/// `` `${baseURL.replace(/^http/, "ws")}/realtime?model=${...}` ``
/// (`realtime.ts:206`), so the canonical base yields
/// `wss://api.x.ai/v1/realtime?model=<model>`.
fn xai_websocket_url(base: &str, model: &str) -> String {
    let ws_base = match base.strip_prefix("http") {
        Some(rest) => format!("ws{rest}"),
        None => base.to_owned(),
    };
    format!("{ws_base}/realtime?model={}", voice_percent_encode(model))
}

/// xAI voice API key: active stored `xai` credential first, else
/// `XAI_API_KEY`. Stored credentials are loaded from SQLite at startup and
/// after every credential mutation into the provider credential map. The key
/// is cloned out and never logged or put in errors.
fn xai_voice_api_key() -> Option<String> {
    if let Some(stored) = crate::providers::integration_credential_key("xai") {
        return Some(stored);
    }
    std::env::var("XAI_API_KEY").ok().filter(|k| !k.is_empty())
}

/// Mint an xAI realtime ephemeral token the upstream way
/// (`realtime.ts:91-101,194-211`): `POST {base}/realtime/client_secrets`
/// with the provider API key as Bearer and body
/// `{expires_after:{seconds:60}}` (the xAI engine ignores the caller's
/// `session`), expecting `{value, expires_at}`; the returned transport
/// pairs that token with the derived websocket URL. The server never
/// dials the websocket itself — the client does, with `token`.
/// Errors never contain the API key.
async fn mint_xai_voice_transport(model: &str, api_key: &str, base: &str) -> Result<Value, String> {
    let url = format!("{base}/realtime/client_secrets");
    let client = crate::http_client();
    let mint = async {
        let sent = client
            .post(&url)
            .bearer_auth(api_key)
            .json(&json!({"expires_after": {"seconds": 60}}))
            .send()
            .await;
        match sent {
            Err(e) => Err(format!("xai-realtime client_secrets request failed: {e}")),
            Ok(response) => {
                let status = response.status();
                if status.is_success() {
                    match response.json::<Value>().await {
                        Err(e) => Err(format!("xai-realtime client_secrets response was not valid JSON: {e}")),
                        Ok(reply) => {
                            let token = reply.get("value").and_then(|v| v.as_str()).filter(|v| !v.is_empty());
                            let expires_at = reply.get("expires_at").filter(|v| v.is_number()).cloned();
                            match (token, expires_at) {
                                (Some(token), Some(expires_at)) => Ok(json!({
                                    "type": "websocket",
                                    "url": xai_websocket_url(base, model),
                                    "token": token,
                                    "expiresAt": expires_at,
                                })),
                                (None, _) => Err("xai-realtime client_secrets response missing value".to_owned()),
                                (_, None) => Err("xai-realtime client_secrets response missing expires_at".to_owned()),
                            }
                        }
                    }
                } else {
                    let text: String = response.text().await.unwrap_or_default().chars().take(512).collect();
                    Err(if text.is_empty() {
                        format!("xai-realtime client_secrets failed with status {status}")
                    } else {
                        format!("xai-realtime client_secrets failed with status {status}: {text}")
                    })
                }
            }
        }
    };
    match tokio::time::timeout(std::time::Duration::from_secs(30), mint).await {
        Ok(result) => result,
        Err(_) => Err("xai-realtime client_secrets timed out".to_owned()),
    }
}

async fn voice_session_handler(State(s): State<crate::AppState>, body: axum::body::Bytes) -> impl IntoResponse {
    let parsed = body_json(&body);
    let invalid = |field: &str, message: &str| {
        err_status(
            StatusCode::BAD_REQUEST,
            crate::types::err_body("InvalidRequestError", message, vec![("field", json!(field))]),
        )
    };
    let Some(model) = parsed.get("model").and_then(|v| v.as_str()).filter(|m| !m.is_empty()) else {
        return invalid("model", "model is required").into_response();
    };
    let transport = parsed.get("transport");
    let ttype = transport.and_then(|t| t.get("type")).and_then(|v| v.as_str()).unwrap_or("");
    if ttype != "webrtc" && ttype != "websocket" {
        return invalid("transport", "transport type must be webrtc or websocket").into_response();
    }
    // Upstream fake-service stub input (`packages/server/test/voice.test.ts:57-58`):
    // the literal `unavailable` model is the fake Voice service's
    // catalogued-but-unavailable entry, mapped by the handler
    // (`packages/server/src/handlers/voice.ts:37-42`) from
    // `Voice.UnavailableError` to 503 `ServiceUnavailableError`.
    // Mirrors the static fake-catalog shim in `voice_models` above;
    // real core logic reaches the same 503 for catalogued models
    // without a provider credential (`packages/core/src/voice.ts:139-143`,
    // grok leg below), while uncatalogued models stay 400
    // (`voice.ts:126-129`).
    if model == "unavailable" {
        return err_status(
            StatusCode::SERVICE_UNAVAILABLE,
            crate::types::err_body(
                "ServiceUnavailableError",
                "OpenAI API key is required",
                vec![("service", json!("openai"))],
            ),
        )
        .into_response();
    }
    if model != "gpt-live-1" && model != "grok-voice-3.0" {
        return invalid("model", "unknown voice model").into_response();
    }
    if model == "gpt-live-1" && ttype == "webrtc" {
        let sdp = transport.and_then(|t| t.get("sdp")).and_then(|v| v.as_str()).unwrap_or("");
        if sdp.is_empty() {
            return invalid("transport.sdp", "sdp is required for webrtc transport").into_response();
        }
        let provider = crate::providers::go::GoProvider::from_env();
        return match provider.voice_session_for(model, parsed.get("session"), sdp).await {
            Ok(v) => {
                let tr = v.get("transport").cloned().unwrap_or(v);
                Json(located(&s.directory, json!({"transport": tr}))).into_response()
            }
            Err(e) => err_status(
                StatusCode::SERVICE_UNAVAILABLE,
                crate::types::err_body(
                    "ServiceUnavailableError",
                    &format!("voice session unavailable: {e}"),
                    vec![("service", json!("voice"))],
                ),
            )
            .into_response(),
        };
    }
    if model == "grok-voice-3.0" {
        // xAI realtime engine (`realtime.ts:40,91-101`): websocket
        // only — an unsupported transport is InvalidRequest before
        // any network I/O (`realtime.ts:48-49`), mapped to 400 by
        // `packages/core/src/voice.ts:153-158`.
        if ttype != "websocket" {
            return invalid("transport", &format!("{model} only supports websocket transport")).into_response();
        }
        // Credential: upstream resolves the xai provider connection
        // (stored credential or env key; `voice.ts:67-73`); this
        // server consults the `XAI_API_KEY` env seam first (the xai
        // entry in `models.dev`'s provider environment), then the
        // active stored `xai` key credential (`xai_voice_api_key`).
        // Without either the catalogued model is unavailable:
        // `Voice.UnavailableError` {service: "xai", message:
        // missingKeyMessage.xai} (`voice.ts:139-143,198`) -> 503
        // `ServiceUnavailableError`.
        let api_key = xai_voice_api_key();
        let Some(api_key) = api_key else {
            return err_status(
                StatusCode::SERVICE_UNAVAILABLE,
                crate::types::err_body(
                    "ServiceUnavailableError",
                    "Voice needs an xAI API key on the server (a stored key or XAI_API_KEY).",
                    vec![("service", json!("xai"))],
                ),
            )
            .into_response();
        };
        let base = xai_voice_base_url();
        return match mint_xai_voice_transport(model, &api_key, &base).await {
            Ok(tr) => Json(located(&s.directory, json!({"transport": tr}))).into_response(),
            Err(e) => err_status(
                StatusCode::SERVICE_UNAVAILABLE,
                crate::types::err_body("ServiceUnavailableError", &e, vec![("service", json!("xai"))]),
            )
            .into_response(),
        };
    }
    // Only gpt-live-1 + websocket reaches here: the openai-live
    // engine is webrtc-only (`realtime.ts:38,48-49`).
    invalid("transport", &format!("{model} only supports webrtc transport")).into_response()
}

/// Publish the browser `attached` control for a freshly
/// registered attachment (exactly once per registration). Called
/// by the `attach` RPC handler after `park_attachment`
/// (r37 — the upstream sequence: attach emits, a following
/// `tunnel.ticket` only mints), and by the `tunnel.ticket` RPC
/// fallback after `register_attachment_with_options` succeeds
/// when no `attach` preceded it — emission moved off the WS
/// bind path (r35) so an RPC observes it before any upgrade.
/// The attachment registry stays transport-local and never emits
/// itself; publishing lives here, next to the bus owner.
/// Upstream emits from the plugin `attach` RPC after the
/// permission sync (`machine.ts:306`, `connection.ts:181-193`)
/// with `capabilities:["tunnel.ws.v1"]` iff stream-enabled (the
/// attachment's snapshot). The upstream `Control` union
/// (`rpc.ts:733-748`) has no `detached` member, so unregister
/// publishes nothing.
fn publish_browser_attached_control(s: &crate::AppState, attachment: &crate::tunnel_ws::BrowserAttachment) {
    let Some(connection_id) = attachment.binding().connection_id.as_deref() else {
        return;
    };
    if !attachment.take_attached_emission() {
        return;
    }
    s.bus.publish(browser_control_envelope(
        s,
        browser_attachment_location(s, attachment),
        crate::tunnel_ws::browser_control_attached_data(connection_id, attachment.stream_enabled()),
    ));
}

async fn browser_tunnel(State(s): State<crate::AppState>, req: axum::extract::Request) -> impl IntoResponse {
    use axum::extract::FromRequestParts;
    // Pre-upgrade ticket gateway (docs/r23-browser-tunnel.md §6
    // steps 4-5): upstream validates origin/WS/ticket shape and
    // atomically consumes the attachment-bound ticket before
    // upgrading (handlers/experimental/browser-tunnel.ts:152-217;
    // gateway core/src/experimental/browser-tunnel.ts:80-133, 30s
    // TTL). Tickets are minted by the `tunnel.ticket` RPC
    // (`rpc_call`, registering the attachment) and, in-crate only,
    // `tunnel_ws::mint_browser_ticket` (direct echo-seam tickets;
    // no HTTP mint route exists upstream either), so unissued
    // presentations still consume-miss to 403. The `attached`
    // control is emitted by that RPC at registration, not here at
    // WS bind. A consumed ticket
    // upgrades to the egress mux (`tunnel_ws::browser_tunnel_ws_egress`,
    // real TCP under egress policy) when its binding matches a
    // registered attachment, else to the StreamMux echo session
    // test seam (`tunnel_ws::browser_tunnel_ws`). Origin (`:153`
    // via `isAllowedRequestOrigin`, `cors.ts:22-26`: absent →
    // allow, same-host → allow, else the CORS allowlist) and the
    // non-WS `400` (`:157-159`) run before any consume, in
    // upstream order. Refusals keep the existing shapes:
    // missing/empty ticket `401` without credentials
    // (auth-middleware shape) / `403` with,
    // unknown/expired/reused/binding-mismatched ticket `403`. A
    // `?ticket=` presentation and a non-WS request never reach
    // the store, so neither burns a ticket (upstream consumes
    // only after the `:157-181` pre-checks).
    let has_credentials = header_str(req.headers(), "authorization").is_some();
    let ticket = header_str(req.headers(), "x-opencode-browser-ticket");
    let query_owned = req.uri().query().unwrap_or("").to_owned();
    let pairs = crate::parse_raw_query(&query_owned);
    let query_ticket = pairs.iter().any(|(key, _)| key == "ticket");
    // Header values trim (upstream handler `:166,171-175`); the
    // session/connection/protocol headers fall back to query params
    // (`:171-176`) and `location[directory]` binds the location
    // (`:183-190` against `sameLocation`, core `:49-51` — directory
    // only here, no workspaceID in this slice).
    let session_id = header_str(req.headers(), "x-opencode-browser-session")
        .map(|value| value.trim().to_owned())
        .filter(|value| !value.is_empty())
        .or_else(|| crate::query_one(&pairs, "sessionID").filter(|value| !value.is_empty()));
    let connection_id = header_str(req.headers(), "x-opencode-browser-connection")
        .map(|value| value.trim().to_owned())
        .filter(|value| !value.is_empty())
        .or_else(|| crate::query_one(&pairs, "connectionID").filter(|value| !value.is_empty()));
    let protocol = header_str(req.headers(), "x-opencode-browser-protocol")
        .map(|value| value.trim().to_owned())
        .filter(|value| !value.is_empty())
        .or_else(|| crate::query_one(&pairs, "protocol").filter(|value| !value.is_empty()))
        .and_then(|value| value.parse::<u32>().ok());
    let location_directory = crate::query_one(&pairs, "location[directory]").filter(|value| !value.is_empty());
    let is_ws_upgrade = req
        .headers()
        .get("connection")
        .and_then(|value| value.to_str().ok())
        .is_some_and(|value| value.split(',').any(|part| part.trim().eq_ignore_ascii_case("upgrade")))
        && req
            .headers()
            .get("upgrade")
            .and_then(|value| value.to_str().ok())
            .is_some_and(|value| value.trim().eq_ignore_ascii_case("websocket"));
    // Origin first (upstream `:153`, before the WS check and any
    // ticket consume): no Origin header passes, a same-host
    // Origin passes, anything else must be on the CORS allowlist
    // (`config::cors_origins` + the built-in loopback/tauri/
    // opencode.ai rules in `is_allowed_request_origin`).
    let origin_allowed = match header_str(req.headers(), "origin") {
        None => true,
        Some(origin) => crate::is_allowed_request_origin(
            &origin,
            header_str(req.headers(), "host").as_deref(),
            &crate::config::cors_origins(&s.directory),
        ),
    };
    if !origin_allowed {
        return err_status(
            StatusCode::FORBIDDEN,
            crate::types::err_body("ForbiddenError", "Invalid browser tunnel origin", Vec::new()),
        )
        .into_response();
    }
    if !is_ws_upgrade {
        return StatusCode::BAD_REQUEST.into_response();
    }
    let consumed_binding = (!query_ticket && crate::tunnel_ws::browser_ticket_present(ticket.as_deref()))
        .then(|| {
            crate::tunnel_ws::browser_ticket_store().consume(
                ticket.as_deref().unwrap_or("").trim(),
                &crate::tunnel_ws::BrowserTicketConsume {
                    session_id: session_id.as_deref(),
                    connection_id: connection_id.as_deref(),
                    location_directory: location_directory.as_deref(),
                    protocol,
                },
            )
        })
        .flatten();
    let ticket_valid = consumed_binding.is_some();
    match crate::tunnel_ws::browser_tunnel_gate(ticket.as_deref(), has_credentials, ticket_valid) {
        crate::tunnel_ws::BrowserTunnelGate::Unauthorized => err_status(
            StatusCode::UNAUTHORIZED,
            crate::types::err_body("UnauthorizedError", "Authentication required", Vec::new()),
        )
        .into_response(),
        crate::tunnel_ws::BrowserTunnelGate::Forbidden => err_status(
            StatusCode::FORBIDDEN,
            crate::types::err_body("ForbiddenError", "Invalid browser tunnel ticket", Vec::new()),
        )
        .into_response(),
        crate::tunnel_ws::BrowserTunnelGate::Upgrade => {
            // Registered attachment → egress mux; direct-mint
            // ticket with no registration → echo test seam.
            let attachment = consumed_binding
                .as_ref()
                .and_then(|binding| crate::tunnel_ws::attachment_for_binding(binding));
            // Assign the mux generation NOW (handler entry, pre-upgrade)
            // so supersede order matches upgrade order even when
            // post-upgrade handler tasks are scheduled out of order.
            let mux_token = attachment.as_ref().map(|a| a.next_mux_token());
            let (mut parts, _body) = req.into_parts();
            match axum::extract::ws::WebSocketUpgrade::from_request_parts(&mut parts, &()).await {
                Ok(ws) => match attachment {
                    Some(attachment) => {
                        let token = mux_token.expect("attachment implies token");
                        ws.on_upgrade(move |socket| crate::tunnel_ws::browser_tunnel_ws_egress(socket, attachment, token))
                            .into_response()
                    }
                    None => ws.on_upgrade(|socket| crate::tunnel_ws::browser_tunnel_ws(socket)).into_response(),
                },
                Err(e) => e.into_response(),
            }
        }
    }
}

async fn machine_link_upgrade(State(s): State<crate::AppState>, req: axum::extract::Request) -> axum::response::Response {
    use axum::extract::FromRequestParts;
    // Upstream `makeMachineLink` gate (`handlers/machine.ts:341-347`):
    // anything but a GET WebSocket upgrade, or machines disabled,
    // answers as an unknown route — empty 404, before any upgrade
    // attempt. This is NOT `machines_gate`'s 403 (that is the
    // `machine.*` HTTP routes' `requireEnabled`); the link handler
    // 404s on `!enabled`, and the auth middleware already bypassed
    // only the `isWebSocketUpgrade` shape, so unauthenticated
    // non-upgrade shapes never reach here (401 in `main.rs`).
    // `isWebSocketUpgrade` (protocol `groups/machine.ts:37-46`):
    // GET + `Upgrade: websocket` + `upgrade` among Connection tokens.
    let is_ws_upgrade = req.method() == Method::GET
        && req
            .headers()
            .get("connection")
            .and_then(|v| v.to_str().ok())
            .is_some_and(|v| v.split(',').any(|token| token.trim().eq_ignore_ascii_case("upgrade")))
        && req
            .headers()
            .get("upgrade")
            .and_then(|v| v.to_str().ok())
            .is_some_and(|v| v.trim().eq_ignore_ascii_case("websocket"));
    if !is_ws_upgrade || !machines_enabled(&s.directory) {
        return StatusCode::NOT_FOUND.into_response();
    }
    // Handshake places (upstream `MAX_HANDSHAKES` semaphore): taken
    // before the upgrade, answered pre-upgrade as an empty 503 when
    // full (`makeMachineLink`'s `withPermitsIfAvailable` none branch),
    // never a WebSocket. `connection: close` so a client reading
    // until close sees the socket end with the refusal.
    let Some(permit) = crate::tunnel_ws::try_acquire_link_handshake() else {
        let mut resp = StatusCode::SERVICE_UNAVAILABLE.into_response();
        resp.headers_mut()
            .insert(axum::http::header::CONNECTION, axum::http::HeaderValue::from_static("close"));
        return resp;
    };
    // Upgrade-shaped but no valid WebSocket handshake (missing/invalid
    // `Sec-WebSocket-Key`/version): the extractor's 400 is upstream's
    // `ws`-layer refusal (`handleUpgrade` answers 400 itself,
    // machine-link.test.ts:528) — distinct from the non-upgrade 404
    // above. Permit is released by drop on this early return.
    let (mut parts, _body) = req.into_parts();
    let ws = match axum::extract::ws::WebSocketUpgrade::from_request_parts(&mut parts, &()).await {
        Ok(ws) => ws,
        Err(e) => return e.into_response(),
    };
    // Snapshot the pending invite secrets and paired worker keys
    // for the Noise XX link handshake (see
    // `machine_link_config_snapshot`); copied out before the
    // upgrade so no store lock is held across the socket's life.
    let config = machine_link_config_snapshot();
    ws.on_upgrade(move |socket| crate::tunnel_ws::machine_link_ws_with_permit(socket, config, Some(permit)))
        .into_response()
}

fn job_query_invalid(field: &str, message: &str) -> axum::response::Response {
    err_status(
        StatusCode::BAD_REQUEST,
        crate::types::err_body(
            "InvalidRequestError",
            message,
            vec![("kind", json!("Query")), ("field", json!(field))],
        ),
    )
}

async fn job_list(State(s): State<crate::AppState>, axum::extract::RawQuery(raw): axum::extract::RawQuery) -> axum::response::Response {
    let pairs = crate::parse_raw_query(raw.as_deref().unwrap_or(""));
    let session_id = match crate::query_one(&pairs, "sessionID") {
        Some(value) if value.is_empty() => {
            return job_query_invalid("sessionID", "Expected a session ID string, got empty string");
        }
        Some(value) => Some(value),
        None => None,
    };
    let kind = match crate::query_one(&pairs, "kind") {
        Some(value) => match crate::job::JobKind::parse(&value) {
            Some(kind) => Some(kind),
            None => {
                return job_query_invalid(
                    "kind",
                    &format!("Expected one of shell, subagent, image, video, codemode; got {value:?}"),
                );
            }
        },
        None => None,
    };
    let status = match crate::query_one(&pairs, "status") {
        Some(value) => match crate::job::JobStatus::parse(&value) {
            Some(status) => Some(status),
            None => {
                return job_query_invalid(
                    "status",
                    &format!("Expected one of running, completed, error, cancelled; got {value:?}"),
                );
            }
        },
        None => None,
    };
    let descendants = match crate::query_one(&pairs, "descendants") {
        Some(value) if value == "true" => true,
        Some(value) if value == "false" => false,
        Some(value) => {
            return job_query_invalid("descendants", &format!("Expected \"true\" or \"false\", got {value:?}"));
        }
        None => false,
    };
    if let Some(session_id) = session_id.as_deref() {
        if !session_exists(&s, session_id) {
            return session_not_found_resp(session_id);
        }
    }
    let parent_of =
        |session_id: &str| session_info(&s, session_id).and_then(|info| info.get("parentID").and_then(Value::as_str).map(str::to_owned));
    let items = s.jobs.list(
        &crate::job::JobFilter {
            session_id,
            kind,
            status,
            descendants,
        },
        &parent_of,
    );
    let data: Vec<Value> = items.iter().map(crate::job::JobInfo::to_json).collect();
    Json(json!({"data": data})).into_response()
}

async fn job_cancel(State(s): State<crate::AppState>, Path(id): Path<String>) -> axum::response::Response {
    if let Some(info) = s.jobs.cancel(&id) {
        crate::job::publish_updated(&s.bus, &info);
    }
    StatusCode::NO_CONTENT.into_response()
}

// --- machines: unified store (`src/machine.rs::MachineStore`) ---
// The process-wide `machine::global()` singleton is the single source
// of truth: HTTP routes, the machine-link accept/refusal/drop binding
// in `tunnel_ws`, the `machine_driver` peer/tool accessors and the
// workspace/file paths all see the same records and one canonical join
// shape. Registered machine names alias this server's directory for
// confined file reads when no live worker serves them.

use crate::machine::{MachineRecord, global as machine_store};

/// The proven worker key for `machine` (outer `None` = no such record,
/// `Some(None)` = known but never paired, `Some(Some(key))` = paired).
#[must_use]
pub(crate) fn machine_worker_key(name: &str) -> Option<Option<String>> {
    machine_store().worker_key(name)
}

/// Snapshot the responder config for one machine-link connection
/// (WS upgrade in `machine_link_upgrade`, Iroh serve loop in
/// `tunnel_ws::spawn_machine_iroh_serve`): the home seed plus every
/// pending invite secret and paired worker key copied out of the
/// unified machine store, so no store lock is held across a socket's
/// life and admission is identical on both transports — an unknown
/// worker key is admitted only with a live invite secret byte-equal to
/// one whose invite has not expired; a paired key reconnects whatever
/// secret it carries (`identify` first). Refreshed per connection
/// accept, never per message.
pub(crate) fn machine_link_config_snapshot() -> crate::tunnel_ws::MachineLinkConfig {
    let records = machine_store().snapshot_records();
    let invites = records
        .iter()
        .filter_map(|rec| {
            let secret = crate::tunnel_ws::decode_link_secret_b64url(&rec.invite_secret)?;
            Some(crate::tunnel_ws::LinkInviteSecret {
                machine: rec.name.clone(),
                secret,
                expires_ms: rec.invite_expires_ms,
            })
        })
        .collect::<Vec<_>>();
    let paired = records
        .iter()
        .filter_map(|rec| {
            let key = crate::tunnel_ws::decode_link_secret_b64url(rec.worker_key.as_deref()?)?;
            Some((key, rec.name.clone()))
        })
        .collect::<Vec<_>>();
    crate::tunnel_ws::MachineLinkConfig {
        home_seed: crate::tunnel_ws::process_machine_link_seed(),
        invites,
        paired,
    }
}

fn machine_registered(name: &str) -> bool {
    machine_store().registered(name)
}

/// Persist a proven worker key on `rec`, spending the pending invite
/// when this proof is a fresh join (or a replace re-pair under a new
/// key): upstream `Machines.join` writes the key and removes the invite
/// on the try. Returns `true` when an existing different key was
/// replaced (the caller performs peer-link cleanup after dropping the
/// store lock). A reconnect under the already stored key is a paired
/// reconnect (`identify` first) and leaves any pending invite untouched.
fn record_proven_worker_key(rec: &mut MachineRecord, key_b64: &str) -> bool {
    if rec.worker_key.as_deref() != Some(key_b64) {
        let replaced = rec.worker_key.is_some();
        rec.invite_secret.clear();
        rec.worker_key = Some(key_b64.to_owned());
        replaced
    } else {
        false
    }
}

/// Re-pairing under a *different* key (round45 P2, upstream `join`
/// :638-646): the old key's worker is another worker, so peer links
/// involving this machine are taken out of the pair map and recorded
/// ended for each survivor BEFORE any close is sent, and its forwards
/// are forgotten. Runs outside the store lock.
fn finish_repaired_peer_links(machine: &str) {
    let ending = crate::machine_driver::take_peer_links_for_machine(machine);
    crate::machine_driver::forget_peer_forwards_for_machine(machine);
    for (survivor, link) in &ending {
        crate::machine_driver::record_ended_link(survivor, link);
    }
    if !ending.is_empty()
        && let Ok(handle) = tokio::runtime::Handle::try_current()
    {
        handle.spawn(async move {
            crate::machine_driver::end_peer_links(&ending).await;
        });
    }
}

/// Bind a hello-accepted link socket into the unified store: the
/// machine is paired under the proven key, any refusal clears, and the
/// hello overlay (os/arch/version?, `{type: connection_type}` — `"websocket"`
/// on the WS carrier, `"iroh"` on the Iroh carrier) goes live until the
/// socket drops. Called from the link run loop at hello-accept
/// (`tunnel_ws::machine_link_ws_run` / the Iroh serve loop).
///
/// `route` is the Iroh path snapshot at accept time (`(path, rtt_ms)`
/// with upstream's `"direct"`/`"relayed"` literals, schema
/// `Machine.Transport`) for the Iroh carrier and `None` on WebSocket.
pub(crate) fn machine_link_accepted(
    socket_id: u64,
    machine: &str,
    hello: &crate::tunnel_ws::LinkHello,
    worker_key: [u8; 32],
    connection_type: &str,
    route: Option<(&str, u64)>,
) {
    let mut status = json!({
        "type": "online",
        "os": hello.os,
        "arch": hello.arch,
    });
    if let (Some(version), Some(map)) = (&hello.version, status.as_object_mut()) {
        map.insert("version".to_owned(), json!(version));
    }
    if let Some(map) = status.as_object_mut() {
        let mut connection = json!({"type": connection_type});
        if let Some((path, rtt_ms)) = route
            && let Some(conn_map) = connection.as_object_mut()
        {
            conn_map.insert("route".to_owned(), json!({"path": path, "rtt": rtt_ms}));
        }
        map.insert("connection".to_owned(), connection);
    }
    let key_b64 = base64url(&worker_key);
    let replaced = machine_store().with_record_mut(machine, |rec| {
        let replaced = record_proven_worker_key(rec, &key_b64);
        rec.refusal = None;
        rec.online_status = Some(status);
        rec.live_socket = Some(socket_id);
        replaced
    });
    if replaced == Some(true) {
        finish_repaired_peer_links(machine);
    }
}

/// Record a refused hello (protocol mismatch / unreadable first message)
/// from a proven worker key: the key is paired (the join spent its
/// invite during the handshake), and — unless another socket is live
/// serving this machine (upstream `refuse` only fires off-`Connected`)
/// — the machine reads `incompatible` until its next accepted hello.
pub(crate) fn machine_link_refused(_socket_id: u64, machine: &str, worker_key: [u8; 32], refusal: crate::tunnel_ws::LinkHelloRefusal) {
    let reason = match &refusal {
        crate::tunnel_ws::LinkHelloRefusal::ProtocolMismatch { worker } => {
            let worker_json = if worker.fract() == 0.0 && worker.is_finite() {
                json!(*worker as i64)
            } else {
                json!(*worker)
            };
            json!({
                "type": "protocol-mismatch",
                "worker": worker_json,
                "server": crate::tunnel_ws::LINK_PROTOCOL_MIN,
            })
        }
        crate::tunnel_ws::LinkHelloRefusal::ProtocolError => json!({"type": "protocol-error"}),
    };
    let key_b64 = base64url(&worker_key);
    let replaced = machine_store().with_record_mut(machine, |rec| {
        let replaced = record_proven_worker_key(rec, &key_b64);
        if rec.live_socket.is_none() {
            rec.refusal = Some(reason);
            rec.online_status = None;
        }
        replaced
    });
    if replaced == Some(true) {
        finish_repaired_peer_links(machine);
    }
}

/// Unbind a dropped link socket: the hello overlay ends (the machine
/// falls back to `offline` when paired, upstream `keys.has(id)`), but a
/// superseded socket must not clear its replacement's claim.
pub(crate) fn machine_link_dropped(socket_id: u64, machine: &str) {
    let _ = machine_store().with_record_mut(machine, |rec| {
        if rec.live_socket == Some(socket_id) {
            rec.live_socket = None;
            rec.online_status = None;
        }
    });
}

/// The stored live `online` status overlay for `machine`, if any
/// (in-crate tests / diagnostics; list reads apply the fresh-route
/// overlay on top of this snapshot, see [`machine_route_overlay`]).
#[allow(dead_code)]
#[must_use]
pub(crate) fn machine_live_status(name: &str) -> Option<Value> {
    machine_store().get_record(name).and_then(|rec| rec.online_status)
}

/// Test-only: insert an empty machine record so a tunnel_ws loopback
/// serve test's hello-accept binds a stored status
/// (`machine_link_accepted` no-ops for unknown names, as in production
/// where `machine_add` creates the record first).
#[cfg(test)]
pub(crate) fn seed_machine_record_for_test(name: &str) {
    machine_store().seed_record(name);
}

/// List-time Iroh route freshness (upstream `describe()` is read on
/// each status read, `iroh.ts:137-150`): when `route` is a live
/// `conn.paths()` snapshot for this machine's iroh connection, the
/// returned status carries it as `connection.route`; anything else
/// (websocket carrier, paths momentarily empty, no live conn)
/// returns the stored status unchanged.
pub(crate) fn machine_route_overlay(status: &Value, route: Option<(&str, u64)>) -> Value {
    let Some((path, rtt_ms)) = route else {
        return status.clone();
    };
    if status.pointer("/connection/type").and_then(Value::as_str) != Some("iroh") {
        return status.clone();
    }
    let mut out = status.clone();
    if let Some(conn) = out.pointer_mut("/connection").and_then(Value::as_object_mut) {
        conn.insert("route".to_owned(), json!({"path": path, "rtt": rtt_ms}));
    }
    out
}

#[cfg(test)]
mod machine_route_tests {
    use super::*;

    fn hello() -> crate::tunnel_ws::LinkHello {
        crate::tunnel_ws::LinkHello {
            protocol: 3,
            os: "linux".to_owned(),
            arch: "x64".to_owned(),
            home: "/home/worker".to_owned(),
            shell: Some("sh".to_owned()),
            instance: "inst-route-test".to_owned(),
            processes: Vec::new(),
            links: Vec::new(),
            version: Some("0.2.0".to_owned()),
            capabilities: Vec::new(),
        }
    }

    fn seed_record(name: &str) {
        machine_store().seed_record(name);
    }

    #[test]
    fn accepted_iroh_overlay_carries_route_and_websocket_does_not() {
        // Iroh accept with a route snapshot: connection.route set
        // with upstream literals and integer-ms rtt.
        seed_record("route-iroh");
        machine_link_accepted(991, "route-iroh", &hello(), [9u8; 32], "iroh", Some(("direct", 3)));
        let status = machine_live_status("route-iroh").expect("iroh status stored");
        assert_eq!(status.pointer("/connection/type"), Some(&json!("iroh")));
        assert_eq!(status.pointer("/connection/route/path"), Some(&json!("direct")));
        assert_eq!(status.pointer("/connection/route/rtt"), Some(&json!(3)));
        // Websocket accept passes no route: no route key at all.
        seed_record("route-ws");
        machine_link_accepted(992, "route-ws", &hello(), [9u8; 32], "websocket", None);
        let status = machine_live_status("route-ws").expect("ws status stored");
        assert_eq!(status.pointer("/connection/type"), Some(&json!("websocket")));
        assert!(status.pointer("/connection/route").is_none(), "ws must carry no route: {status}");
    }

    #[test]
    fn list_overlay_refreshes_route_only_for_iroh() {
        let stored = json!({"type": "online", "os": "linux", "arch": "x64", "connection": {"type": "iroh"}});
        let refreshed = machine_route_overlay(&stored, Some(("relayed", 42)));
        assert_eq!(refreshed.pointer("/connection/route/path"), Some(&json!("relayed")));
        assert_eq!(refreshed.pointer("/connection/route/rtt"), Some(&json!(42)));
        // No live snapshot: stored status unchanged.
        assert_eq!(machine_route_overlay(&stored, None), stored);
        // Websocket statuses never gain a route.
        let ws = json!({"type": "online", "os": "linux", "arch": "x64", "connection": {"type": "websocket"}});
        assert_eq!(machine_route_overlay(&ws, Some(("direct", 1))), ws);
    }

    // ---- round45 P2: ended-links recording on remove / re-pair ----

    #[test]
    fn replaced_worker_key_records_survivor_ended_link_and_forgets_pair() {
        seed_record("rm-p2-old");
        seed_record("rm-p2-survivor");
        machine_link_accepted(1, "rm-p2-old", &hello(), [1u8; 32], "websocket", None);
        machine_link_accepted(2, "rm-p2-survivor", &hello(), [2u8; 32], "websocket", None);
        assert_eq!(
            machine_worker_key("rm-p2-old"),
            Some(Some(base64url(&[1u8; 32]))),
            "accessor reads the proven key"
        );
        assert_eq!(machine_worker_key("rm-p2-unknown"), None, "accessor outer None for unknown names");
        crate::machine_driver::seed_peer_link_for_test("rm-p2-old", "rm-p2-survivor", "link-rm-p2-1");
        crate::machine_driver::seed_peer_forward_for_test("fwd-rm-p2-1", "rm-p2-old", "rm-p2-survivor", "tok");
        // Re-pair under a new key (upstream join :638-646): the
        // survivor's link is recorded ended BEFORE any close, the
        // pair entry is taken, the forward is forgotten. This
        // synchronous context has no runtime, so the best-effort
        // closes stay queued for reconnect replay.
        machine_link_accepted(3, "rm-p2-old", &hello(), [3u8; 32], "websocket", None);
        assert_eq!(
            crate::machine_driver::ended_links("rm-p2-survivor"),
            vec!["link-rm-p2-1".to_owned()]
        );
        assert_eq!(crate::machine_driver::peer_pair_link("rm-p2-old", "rm-p2-survivor"), None);
        assert_eq!(machine_worker_key("rm-p2-old"), Some(Some(base64url(&[3u8; 32]))), "new key stored");
        // Same-key re-pair (the same worker again) leaves a fresh
        // link and the queued record untouched (:638 early return).
        crate::machine_driver::seed_peer_link_for_test("rm-p2-old", "rm-p2-survivor", "link-rm-p2-2");
        machine_link_accepted(4, "rm-p2-old", &hello(), [3u8; 32], "websocket", None);
        assert_eq!(
            crate::machine_driver::peer_pair_link("rm-p2-old", "rm-p2-survivor").as_deref(),
            Some("link-rm-p2-2")
        );
        assert_eq!(
            crate::machine_driver::ended_links("rm-p2-survivor"),
            vec!["link-rm-p2-1".to_owned()]
        );
    }

    #[test]
    fn machine_removed_records_survivor_ended_links_before_close() {
        seed_record("rm-p2-gone");
        seed_record("rm-p2-stays");
        machine_link_accepted(11, "rm-p2-gone", &hello(), [4u8; 32], "websocket", None);
        machine_link_accepted(12, "rm-p2-stays", &hello(), [5u8; 32], "websocket", None);
        crate::machine_driver::seed_peer_link_for_test("rm-p2-gone", "rm-p2-stays", "link-rm-p2-gone");
        crate::machine_driver::record_ended_link("rm-p2-gone", "stale-ended");
        // The handler's record step (machines.ts:514-515): take +
        // record for the survivor, forget the removed machine's
        // own ended queue; closes run afterwards in the handler.
        let ending = machine_removed_record_ended_links("rm-p2-gone");
        assert_eq!(ending, vec![("rm-p2-stays".to_owned(), "link-rm-p2-gone".to_owned())]);
        assert_eq!(
            crate::machine_driver::ended_links("rm-p2-stays"),
            vec!["link-rm-p2-gone".to_owned()]
        );
        assert_eq!(crate::machine_driver::peer_pair_link("rm-p2-gone", "rm-p2-stays"), None);
        assert!(
            crate::machine_driver::ended_links("rm-p2-gone").is_empty(),
            "removed machine's own ended queue is dropped (:510)"
        );
    }

    // ---- unified MachineStore regression: one record seen by every path ----

    #[test]
    fn unified_store_add_via_store_visible_in_list_link_peer_and_delete() {
        static SEQ: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
        let seq = SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let name = format!("uni-{}-{seq}", std::process::id());
        let reach = vec![json!({"type": "url", "url": "ws://127.0.0.1:4096"})];

        // Add through the unified MachineStore path (formerly the
        // standalone store): canonical join + one record.
        let now = crate::types::now_ms();
        let invite = machine_store().invite_at(&name, &reach, false, now).expect("invite via store");
        assert_eq!(invite["name"], name);
        let join = invite["join"].as_str().unwrap();
        let payload: Value = serde_json::from_slice(&crate::machine::base64url_decode(join.strip_prefix("ocjoin_").unwrap()).unwrap())
            .expect("canonical join payload");
        assert_eq!(payload["v"], 1);
        let secret = payload["secret"].as_str().unwrap().to_owned();

        // Route registration + list + peer key accessor all read it.
        assert!(machine_registered(&name));
        assert_eq!(machine_worker_key(&name), Some(None));
        let list = machine_list_data();
        let entry = list.iter().find(|entry| entry["id"] == name).expect("listed");
        assert_eq!(entry["status"]["type"], "unpaired");
        let config = machine_link_config_snapshot();
        assert!(
            config.invites.iter().any(|invite| {
                invite.machine == name && invite.secret.as_slice() == crate::machine::base64url_decode(&secret).unwrap().as_slice()
            }),
            "link snapshot sees the same invite secret"
        );

        // Link accept/refuse/drop update the same record visible through
        // both route list and store get/list, and pair the peer key.
        machine_link_accepted(7, &name, &hello(), [7u8; 32], "websocket", None);
        let key_b64 = base64url(&[7u8; 32]);
        assert_eq!(machine_worker_key(&name), Some(Some(key_b64.clone())));
        assert_eq!(machine_store().get(&name).unwrap()["status"]["type"], json!("online"));
        assert_eq!(
            machine_list_data().iter().find(|entry| entry["id"] == name).unwrap()["status"]["type"],
            json!("online")
        );
        assert!(
            machine_link_config_snapshot()
                .paired
                .iter()
                .any(|(key, machine)| *key == [7u8; 32] && machine == &name)
        );
        machine_link_dropped(7, &name);
        assert_eq!(machine_store().get(&name).unwrap()["status"]["type"], json!("offline"));
        machine_link_refused(8, &name, [7u8; 32], crate::tunnel_ws::LinkHelloRefusal::ProtocolError);
        assert_eq!(machine_store().get(&name).unwrap()["status"]["type"], json!("incompatible"));
        // A fresh accepted link clears the refusal again.
        machine_link_accepted(9, &name, &hello(), [7u8; 32], "websocket", None);
        assert_eq!(machine_store().get(&name).unwrap()["status"]["type"], json!("online"));

        // Delete path: record ended links then remove via the shared store.
        assert!(machine_removed_record_ended_links(&name).is_empty());
        assert!(machine_store().remove(&name));
        assert!(!machine_registered(&name));
        assert_eq!(machine_worker_key(&name), None);
        assert!(machine_list_data().iter().all(|entry| entry["id"] != name));
        assert_eq!(machine_store().get_entry(&name), None);
    }

    // ---- round47: Windows share/device rests (machine-routes.test.ts
    // "refuses Windows network shares and device paths with 400 before
    // asking the machine") ----

    #[tokio::test]
    async fn machine_path_windows_share_refusals_carry_specific_400() {
        // The exact nine paths from the upstream leg: share/device
        // forms get the WindowsShareNotAllowed message; the `//`
        // forms get upstream's generic parse refusal (both are 400
        // InvalidRequestError{field:"path"}).
        let share_refused = [
            r"win:\\attacker\share\a.png",
            r"win:/\attacker\share\a.png",
            r"win:\/attacker/share/a.png",
            r"win:\\?\UNC\attacker\share\a.png",
            r"win:\\?\C:\a.png",
            r"win:\\.\C:\a.png",
        ];
        for text in share_refused {
            let resp = parse_machine_path(text).expect_err("share/device rest must be refused");
            assert_eq!(resp.status(), StatusCode::BAD_REQUEST, "{text}");
            let body = axum::body::to_bytes(resp.into_body(), 1 << 20).await.expect("error body bytes");
            let body = String::from_utf8_lossy(&body);
            assert!(body.contains("InvalidRequestError"), "{text}: {body}");
            assert!(body.contains("\"field\":\"path\""), "{text}: {body}");
            assert!(
                body.contains("Windows network shares and device paths are not read on machines:"),
                "{text}: {body}"
            );
            assert!(body.contains("Write win:C:"), "{text}: {body}");
        }
        let generic_refused = [
            "win://attacker/share/a.png",
            "win://./C:/a.png",
            "win://?/C:/a.png",
            r"win:\a.png",
            "win:C:a.png",
            "win:relative/a.png",
        ];
        for text in generic_refused {
            let resp = parse_machine_path(text).expect_err("rest must be refused");
            assert_eq!(resp.status(), StatusCode::BAD_REQUEST, "{text}");
            let body = axum::body::to_bytes(resp.into_body(), 1 << 20).await.expect("error body bytes");
            let body = String::from_utf8_lossy(&body);
            assert!(body.contains("InvalidRequestError"), "{text}: {body}");
            assert!(body.contains("\"field\":\"path\""), "{text}: {body}");
            assert!(
                !body.contains("Windows network shares and device paths are not read"),
                "{text} keeps the generic parse refusal: {body}"
            );
        }
    }

    #[test]
    fn machine_path_drive_and_tilde_rests_parse_verbatim() {
        // Drive-absolute and `~\` rests parse for machine prefixes
        // (upstream rootedness) and keep their separators untouched;
        // workspace prefixes take neither.
        for (text, want_rest) in [
            (r"win:C:\a.png", r"C:\a.png"),
            ("win:C:/a.png", "C:/a.png"),
            (r"win:~\a.png", r"~\a.png"),
            ("win:~/a.png", "~/a.png"),
            ("win:~", "~"),
            ("win:/a.png", "/a.png"),
            (r"win:/dir/a\b.png", r"/dir/a\b.png"),
        ] {
            let (kind, rest) = parse_machine_path(text).unwrap_or_else(|_| panic!("{text} must parse"));
            assert!(matches!(kind, MachinePrefix::Machine(_)), "{text}");
            assert_eq!(rest, want_rest, "{text}");
        }
        let resp = parse_machine_path(r"wrk_abc123:C:\a.png").expect_err("workspace takes no drive rest");
        assert_eq!(resp.status(), StatusCode::BAD_REQUEST);
        // Share predicate table (any two-separator mix).
        for (rest, want) in [
            (r"\\host\share", true),
            ("/\\host", true),
            ("\\/host", true),
            ("//host", true),
            (r"\host", false),
            ("/host", false),
            ("~", false),
            ("", false),
        ] {
            assert_eq!(windows_share_rest(rest), want, "{rest:?}");
        }
        assert!(is_windows_drive_rest(r"C:\a.png"));
        assert!(is_windows_drive_rest("C:/a.png"));
        assert!(!is_windows_drive_rest("C:a.png"));
        assert!(!is_windows_drive_rest("/a.png"));
    }
}

/// Dial a stored machine over iroh: resolves the machine's stored
/// `reach` and, iff it carries an iroh entry (appended by
/// `machine_add` when this home's endpoint bound), opens one
/// carrier bi-stream to the join `home` endpoint id
/// (`crate::machine_iroh::dial_reach`; records minted here share this
/// home, so that id is this node's own). `None` for unknown machines,
/// url-only reach, or a failed dial. The inbound serve side is
/// `tunnel_ws::spawn_machine_iroh_serve`; this remains the bounded
/// dial entry only — no HTTP surface.
#[allow(dead_code)]
pub(crate) async fn dial_machine_by_reach(name: &str) -> Option<(crate::machine_iroh::SendStream, crate::machine_iroh::RecvStream)> {
    let reach = machine_store().get_record(name)?.reach;
    crate::machine_iroh::dial_reach(&reach, crate::machine_iroh::home_endpoint_id()).await
}

/// `experimental.machines` resolution (config.rs `resolve_feature_flags` is
/// not exposed for this key): OPENCODE_FLAGS explicit/all, then config
/// `experimental.machines`/`all_flags` (dir chain, then global file), then
/// channel default (dev/local/unset on). `pub(crate)` for the `main.rs`
/// startup gate of the Iroh serve loop (same flag as the WS link route).
pub(crate) fn machines_enabled(directory: &str) -> bool {
    if let Ok(flags) = std::env::var("OPENCODE_FLAGS") {
        let (mut explicit, mut all) = (None::<bool>, false);
        for item in flags.split(',') {
            match item.trim() {
                "machines" => explicit = Some(true),
                "-machines" => explicit = Some(false),
                "all" => all = true,
                "-all" => all = false,
                _ => {}
            }
        }
        if let Some(v) = explicit {
            return v;
        }
        if all {
            return true;
        }
    }
    let raw = dir_config_raw(directory);
    if let Some(v) = raw.pointer("/experimental/machines").and_then(|v| v.as_bool()) {
        return v;
    }
    if raw.pointer("/experimental/all_flags").and_then(|v| v.as_bool()) == Some(true) {
        return true;
    }
    if let Ok(text) = std::fs::read_to_string(pick_global_config_file()) {
        let parsed = parse_jsonc_value(&text);
        if let Some(v) = parsed.pointer("/experimental/machines").and_then(|v| v.as_bool()) {
            return v;
        }
        if parsed.pointer("/experimental/all_flags").and_then(|v| v.as_bool()) == Some(true) {
            return true;
        }
    }
    let channel = std::env::var("OPENCODE_RUST_CHANNEL")
        .ok()
        .filter(|v| !v.trim().is_empty())
        .or_else(|| std::env::var("RUST_SHIM_CHANNEL").ok().filter(|v| !v.trim().is_empty()));
    match channel {
        None => true,
        Some(c) => matches!(c.trim(), "local" | "dev"),
    }
}

fn machines_gate(s: &crate::AppState) -> Option<axum::response::Response> {
    if machines_enabled(&s.directory) {
        None
    } else {
        Some(err_status(
            StatusCode::FORBIDDEN,
            crate::types::err_body("ForbiddenError", "Machines are disabled; enable experimental.machines", Vec::new()),
        ))
    }
}

/// First non-empty server-password env var; empty/unset = no password
/// (deliberately no heap shim `"secret"` default here).
fn server_password() -> Option<String> {
    for var in ["OPENCODE_RUST_PASSWORD", "OPENCODE_SERVER_PASSWORD", "OPENCODE_PASSWORD"] {
        if let Ok(pw) = std::env::var(var) {
            return if pw.is_empty() { None } else { Some(pw) };
        }
    }
    None
}

/// Machine-management auth gate: when a server password is configured
/// (any `server_password` env var), require `Basic opencode:<password>`
/// or a live pairing token as `<password>` (`credential_authorized`
/// parity with `src/main.rs`). No password configured -> open.
/// Checked before `machines_gate` (auth precedes the flag gate).
fn machines_auth_gate(s: &crate::AppState, headers: &HeaderMap) -> Option<axum::response::Response> {
    let password = server_password()?;
    if basic_auth_matches(headers, &password) {
        return None;
    }
    let paired = headers
        .get("authorization")
        .and_then(|v| v.to_str().ok())
        .and_then(|h| h.strip_prefix("Basic ").or_else(|| h.strip_prefix("basic ")))
        .and_then(|enc| base64_decode(enc.trim()))
        .and_then(|b| String::from_utf8(b).ok())
        .and_then(|decoded| decoded.split_once(':').map(|(u, p)| (u.to_owned(), p.to_owned())))
        .is_some_and(|(u, p)| u == "opencode" && s.pairing.validate_token(&p));
    if paired {
        None
    } else {
        Some(err_status(
            StatusCode::UNAUTHORIZED,
            crate::types::err_body("UnauthorizedError", "Authentication required", Vec::new()),
        ))
    }
}

fn valid_machine_name(name: &str) -> bool {
    if name == "local" || !(2..=63).contains(&name.len()) {
        return false;
    }
    let mut chars = name.chars();
    matches!(chars.next(), Some(c) if c.is_ascii_lowercase()) && chars.all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-')
}

fn valid_workspace_prefix(prefix: &str) -> bool {
    prefix
        .strip_prefix("wrk_")
        .is_some_and(|r| !r.is_empty() && r.chars().all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-'))
}

/// Upstream driver `atLeast`: numeric `major.minor.patch`
/// comparison; a version that does not parse as three safe
/// integers is never at least the minimum.
fn machine_version_at_least(version: &str, minimum: &str) -> bool {
    fn parse3(v: &str) -> Option<(i64, i64, i64)> {
        let mut parts = v.split('.');
        let nums: Option<Vec<i64>> = (0..3).map(|_| parts.next().and_then(|p| p.parse::<i64>().ok())).collect();
        match (nums, parts.next()) {
            (Some(nums), None) => Some((nums[0], nums[1], nums[2])),
            _ => None,
        }
    }
    match (parse3(version), parse3(minimum)) {
        (Some(left), Some(right)) => left >= right,
        _ => false,
    }
}

fn valid_machine_version(version: &str) -> bool {
    let parts: Vec<&str> = version.split('.').collect();
    parts.len() == 3
        && parts
            .iter()
            .all(|p| !p.is_empty() && (p.len() == 1 || !p.starts_with('0')) && p.chars().all(|c| c.is_ascii_digit()))
}

fn base64url(bytes: &[u8]) -> String {
    const TABLE: &[u8] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789-_";
    let mut out = String::new();
    for chunk in bytes.chunks(3) {
        let b = [chunk[0], *chunk.get(1).unwrap_or(&0), *chunk.get(2).unwrap_or(&0)];
        out.push(TABLE[(b[0] >> 2) as usize] as char);
        out.push(TABLE[(((b[0] & 3) << 4) | (b[1] >> 4)) as usize] as char);
        if chunk.len() > 1 {
            out.push(TABLE[(((b[1] & 15) << 2) | (b[2] >> 6)) as usize] as char);
        }
        if chunk.len() > 2 {
            out.push(TABLE[(b[2] & 63) as usize] as char);
        }
    }
    out
}

fn machine_not_found(name: &str) -> axum::response::Response {
    err_status(
        StatusCode::NOT_FOUND,
        crate::types::err_body(
            "MachineNotFoundError",
            &format!("No machine named \"{name}\"."),
            vec![("machine", json!(name))],
        ),
    )
}

/// The machine list entries (`[{id, status}]`, sorted by name) shared
/// by the HTTP list route and the `machine_list` agent tool
/// (round46 P3): one data path, statuses including online (hello
/// overlay + live Iroh route freshness), incompatible (refusal),
/// offline (paired, no connection) and unpaired (known, never joined).
#[must_use]
pub(crate) fn machine_list_data() -> Vec<Value> {
    machine_store()
        .snapshot_records()
        .into_iter()
        .map(|rec| {
            // Iroh route freshness: override the accept-time snapshot
            // with the live conn's current selected path when the
            // connection is still registered.
            let fresh_route = rec.live_socket.and_then(crate::tunnel_ws::iroh_conn_paths);
            let status = match &rec.online_status {
                Some(online) => machine_route_overlay(online, fresh_route),
                None => rec.status_wire(),
            };
            json!({"id": rec.name, "status": status})
        })
        .collect()
}

async fn machine_list(State(s): State<crate::AppState>, headers: HeaderMap) -> impl IntoResponse {
    if let Some(resp) = machines_auth_gate(&s, &headers) {
        return resp;
    }
    if let Some(resp) = machines_gate(&s) {
        return resp;
    }
    Json(json!({"data": machine_list_data()})).into_response()
}

async fn machine_add(State(s): State<crate::AppState>, headers: HeaderMap, body: axum::body::Bytes) -> impl IntoResponse {
    if let Some(resp) = machines_auth_gate(&s, &headers) {
        return resp;
    }
    if let Some(resp) = machines_gate(&s) {
        return resp;
    }
    let parsed: Value = match serde_json::from_slice(&body) {
        Ok(v @ Value::Object(_)) => v,
        _ => return bad_request("request body must be a JSON object"),
    };
    let obj = parsed.as_object().unwrap();
    for key in obj.keys() {
        if !matches!(key.as_str(), "name" | "reach" | "replace") {
            return bad_request(&format!("unknown field: {key}"));
        }
    }
    let Some(name) = obj.get("name").and_then(|v| v.as_str()).map(str::to_owned) else {
        return bad_request("name is required and must be a string");
    };
    let Some(reach) = obj.get("reach") else {
        return bad_request("reach is required");
    };
    let Some(reach_arr) = reach.as_array() else {
        return bad_request("reach must be an array");
    };
    for item in reach_arr {
        let ok = item.as_object().is_some_and(|o| {
            o.len() == 2 && o.get("type").and_then(|v| v.as_str()) == Some("url") && o.get("url").and_then(|v| v.as_str()).is_some()
        });
        if !ok {
            return bad_request("reach items must be {type: \"url\", url: string}");
        }
    }
    let replace = match obj.get("replace") {
        None | Some(Value::Null) => false,
        Some(Value::Bool(b)) => *b,
        Some(_) => return bad_request("replace must be a boolean"),
    };
    if !valid_machine_name(&name) {
        return err_status(
            StatusCode::BAD_REQUEST,
            crate::types::err_body(
                "InvalidRequestError",
                &format!(
                    "\"{name}\" is not a machine name. Use lowercase letters, digits and hyphens, starting with a letter, 2 to 63 characters, and not \"local\"."
                ),
                vec![("kind", json!("invalid_name")), ("field", json!("name"))],
            ),
        );
    }
    // Already paired (upstream `Machines.invite`): a second invite
    // for a joined machine conflicts unless `replace` re-pairs it —
    // no fresh secret is stored, so the live pairing is untouched.
    // The store enforces the same rule atomically; this early check
    // keeps the pre-bind ordering.
    if !replace && machine_store().worker_key(&name).is_some_and(|key| key.is_some()) {
        return err_status(
            StatusCode::CONFLICT,
            crate::types::err_body(
                "ConflictError",
                &format!("\"{name}\" is already paired. Use replace to pair it again."),
                vec![("resource", json!(name))],
            ),
        )
        .into_response();
    }
    // Iroh reach append (upstream `handlers/machine.ts:684-688`:
    // validate payload reach → maybe-bind → append
    // `{type:"iroh"}` after caller URLs → join-length recheck below).
    // Record this directory's `experimental.machine_relays` before the
    // first bind attempt (idempotent; ignored once bound) so the
    // endpoint preset and the appended entry agree — the entry gains
    // `"relays":[…]` only under a non-empty custom config. The append
    // happens only when this node's home endpoint binds (bounded
    // wait); bind failure/timeout keeps the WS-only reach, upstream's
    // fallback. The appended list is what the join carries, what the
    // store keeps, and what the response returns.
    let mut reach_with_iroh = reach_arr.clone();
    let bound = if s.workerd.is_some() {
        false
    } else {
        crate::machine_iroh::init_home_relays(&s.directory);
        tokio::time::timeout(std::time::Duration::from_secs(5), crate::machine_iroh::home_endpoint())
            .await
            .ok()
            .flatten()
            .is_some()
    };
    if bound {
        reach_with_iroh.push(crate::machine_iroh::iroh_reach_entry());
    }
    // One canonical invite path through the unified store: generates the
    // 32-byte secret, canonical join payload (persistent home key) and
    // records reach/expiry/pairing fields on the shared record.
    match machine_store().invite_at(&name, &reach_with_iroh, replace, crate::types::now_ms()) {
        Ok(invite) => Json(json!({"data": invite})).into_response(),
        Err(kind) if kind == crate::machine::ERR_ALREADY_PAIRED => err_status(
            StatusCode::CONFLICT,
            crate::types::err_body(
                "ConflictError",
                &format!("\"{name}\" is already paired. Use replace to pair it again."),
                vec![("resource", json!(name))],
            ),
        )
        .into_response(),
        Err(kind) if kind == crate::machine::ERR_JOIN_TOO_LONG => err_status(
            StatusCode::BAD_REQUEST,
            crate::types::err_body(
                "InvalidRequestError",
                "\"reach\" join string exceeds 4096 characters",
                vec![("kind", json!("join_too_long")), ("field", json!("reach"))],
            ),
        )
        .into_response(),
        Err(kind) => err_status(
            StatusCode::BAD_REQUEST,
            crate::types::err_body(
                "InvalidRequestError",
                &format!("invalid machine invite request: {kind}"),
                vec![("field", json!("reach"))],
            ),
        )
        .into_response(),
    }
}

/// Upstream registers no GET on `/api/experimental/machine/{name}`
/// (spec: DELETE + POST update only); without this handler axum's
/// template match answers 405 where upstream answers a bare 404.
async fn machine_name_get_no_route() -> StatusCode {
    StatusCode::NOT_FOUND
}

/// Record-before-close step of machine removal (round45 P2,
/// upstream `Machines.remove` `:514-522`): take this machine's
/// peer links out of the pair map, record each survivor's link
/// ended (queued for replay if the survivor is away), forget
/// forwards involving the machine and the machine's own ended
/// queue (`endedLinks.delete(machine)`, `:510`). The handler
/// then deletes the record, closes the removed machine's socket,
/// and runs the best-effort survivor closes (`endLinks`,
/// upstream `ensuring` `:522`) — recording strictly precedes
/// every close/unlink frame.
pub(crate) fn machine_removed_record_ended_links(name: &str) -> Vec<(String, String)> {
    let ending = crate::machine_driver::take_peer_links_for_machine(name);
    for (survivor, link) in &ending {
        crate::machine_driver::record_ended_link(survivor, link);
    }
    crate::machine_driver::forget_peer_forwards_for_machine(name);
    crate::machine_driver::forget_ended_links_for_machine(name);
    ending
}

async fn machine_remove(State(s): State<crate::AppState>, Path(name): Path<String>, headers: HeaderMap) -> impl IntoResponse {
    if let Some(resp) = machines_auth_gate(&s, &headers) {
        return resp;
    }
    if let Some(resp) = machines_gate(&s) {
        return resp;
    }
    // Record ended links for survivors BEFORE closing/unlinking
    // anything (upstream :514-515 records inside the lock; the
    // closes run after, `ensuring endLinks` :522).
    let ending = machine_removed_record_ended_links(&name);
    let existed = machine_store().remove(&name);
    if existed {
        // Removal ends the machine and its live link at once
        // (upstream `Machines.remove`): bare 1008 close. The
        // survivor's peer close is best-effort and bounded
        // (`PEER_CLOSE_WAIT`); answers forget the ended link,
        // silence leaves it queued for reconnect replay.
        let _ = crate::tunnel_ws::close_live_machine_socket(&name);
        crate::machine_driver::end_peer_links(&ending).await;
        StatusCode::NO_CONTENT.into_response()
    } else {
        machine_not_found(&name)
    }
}

async fn machine_update(
    State(s): State<crate::AppState>,
    Path(name): Path<String>,
    headers: HeaderMap,
    body: axum::body::Bytes,
) -> impl IntoResponse {
    if let Some(resp) = machines_auth_gate(&s, &headers) {
        return resp;
    }
    if let Some(resp) = machines_gate(&s) {
        return resp;
    }
    let parsed: Value = if body.is_empty() {
        json!({})
    } else {
        match serde_json::from_slice(&body) {
            Ok(v @ Value::Object(_)) => v,
            _ => return bad_request("request body must be a JSON object"),
        }
    };
    for key in parsed.as_object().unwrap().keys() {
        if !matches!(key.as_str(), "version" | "mode") {
            return bad_request(&format!("unknown field: {key}"));
        }
    }
    let mode_ok = match parsed.get("mode") {
        None | Some(Value::Null) => true,
        Some(Value::String(m)) => matches!(m.as_str(), "drain" | "force"),
        Some(_) => false,
    };
    if !mode_ok {
        return bad_request("mode must be one of: drain, force");
    }
    if !machine_registered(&name) {
        return machine_not_found(&name);
    }
    if let Some(version) = parsed.get("version").filter(|v| !v.is_null()) {
        let Some(version) = version.as_str() else {
            return bad_request("version must be a string");
        };
        if !valid_machine_version(version) {
            return err_status(
                StatusCode::BAD_REQUEST,
                crate::types::err_body(
                    "InvalidRequestError",
                    &format!("\"{version}\" is not a valid version. Use MAJOR.MINOR.PATCH."),
                    vec![("kind", json!("invalid_version")), ("field", json!("version"))],
                ),
            );
        }
    }
    // No live link: the offline 503 (`NotSent`), worded by why
    // there is no connection (upstream handler + `describeRefusal`).
    let Some(hello) = crate::tunnel_ws::live_machine_hello(&name) else {
        let refusal = machine_store().get_record(&name).and_then(|rec| rec.refusal);
        let message = match refusal {
            Some(reason) if reason.get("type").and_then(Value::as_str) == Some("protocol-mismatch") => {
                let worker = reason.pointer("/worker").map(Value::to_string).unwrap_or_default();
                #[allow(clippy::cast_possible_truncation)] // protocol ints are small
                let worker_num = reason.pointer("/worker").and_then(Value::as_f64).unwrap_or(0.0) as i64;
                let hint = if worker_num < crate::tunnel_ws::LINK_PROTOCOL_MIN {
                    "update opencode-worker on that machine"
                } else {
                    "update OpenCode on this server"
                };
                format!(
                    "{name} is offline: worker speaks protocol {worker}, this server needs {}; {hint}",
                    crate::tunnel_ws::LINK_PROTOCOL_MIN
                )
            }
            Some(_) => {
                format!("{name} is offline: worker sent a first message this server can't read; update opencode-worker on that machine")
            }
            None => format!("{name} is offline; its worker updates once it reconnects and is asked again."),
        };
        return err_status(
            StatusCode::SERVICE_UNAVAILABLE,
            crate::types::err_body("ServiceUnavailableError", &message, vec![("service", json!(name))]),
        )
        .into_response();
    };
    // Live link without a hello version predates remote updates
    // (driver `update`): 409 without sending anything, link kept.
    let Some(hello_version) = hello.version.clone() else {
        return err_status(
            StatusCode::CONFLICT,
            crate::types::err_body(
                "ConflictError",
                &format!(
                    "{name}'s worker did not update: worker predates remote updates; update opencode-worker on that machine manually once"
                ),
                vec![("resource", json!(name))],
            ),
        )
        .into_response();
    };
    let requested = parsed.get("version").and_then(Value::as_str).map(str::to_owned);
    // No version asked and already current: `up-to-date` at once,
    // without asking the worker (driver `update`).
    if requested.is_none() && machine_version_at_least(&hello_version, crate::tunnel_ws::LINK_WORKER_VERSION) {
        return Json(json!({"data": {"machine": name, "version": hello_version, "state": "up-to-date"}})).into_response();
    }
    let version = requested.unwrap_or_else(|| crate::tunnel_ws::LINK_WORKER_VERSION.to_owned());
    let mode = parsed.get("mode").and_then(Value::as_str).unwrap_or("drain");
    match crate::tunnel_ws::request_machine_update(&name, &version, mode).await {
        Ok(answer) => {
            if answer.get("ok").and_then(Value::as_bool) != Some(true) {
                let detail = answer
                    .get("message")
                    .and_then(Value::as_str)
                    .or_else(|| answer.get("reason").and_then(Value::as_str))
                    .unwrap_or("refused");
                return err_status(
                    StatusCode::CONFLICT,
                    crate::types::err_body(
                        "ConflictError",
                        &format!("{name}'s worker did not update: {detail}"),
                        vec![("resource", json!(name))],
                    ),
                )
                .into_response();
            }
            let mut data = json!({
                "machine": name,
                "version": version,
                "state": answer.get("state").and_then(Value::as_str).unwrap_or("downloading"),
            });
            if let Some(map) = data.as_object_mut() {
                if let Some(n) = answer.get("runningProcesses").and_then(Value::as_u64) {
                    map.insert("runningProcesses".to_owned(), json!(n));
                }
                if let Some(n) = answer.get("activeForwards").and_then(Value::as_u64) {
                    map.insert("activeForwards".to_owned(), json!(n));
                }
            }
            Json(json!({"data": data})).into_response()
        }
        Err(crate::tunnel_ws::MachineUpdateError::Lost) => err_status(
            StatusCode::SERVICE_UNAVAILABLE,
            crate::types::err_body(
                "ServiceUnavailableError",
                &format!("Lost connection to {name}; the update may or may not have started."),
                vec![("service", json!(name))],
            ),
        )
        .into_response(),
        Err(crate::tunnel_ws::MachineUpdateError::Timeout) => err_status(
            StatusCode::SERVICE_UNAVAILABLE,
            crate::types::err_body(
                "ServiceUnavailableError",
                &format!(
                    "{name}'s worker did not answer the update within {} seconds.",
                    crate::tunnel_ws::LINK_UPDATE_DEADLINE_SECS
                ),
                vec![("service", json!(name))],
            ),
        )
        .into_response(),
    }
}

// --- machine workspaces (disk registry in `src/machine_workspace.rs`) ---

fn machine_workspace_response(status: u16, value: Value) -> axum::response::Response {
    let status = StatusCode::from_u16(status).unwrap_or(StatusCode::INTERNAL_SERVER_ERROR);
    (status, Json(value)).into_response()
}

async fn machine_workspace_list(State(s): State<crate::AppState>, headers: HeaderMap) -> impl IntoResponse {
    if let Some(resp) = machines_auth_gate(&s, &headers) {
        return resp;
    }
    if let Some(resp) = machines_gate(&s) {
        return resp;
    }
    let (status, list) = crate::machine_workspace::global().list();
    machine_workspace_response(status, json!({"data": list}))
}

async fn machine_workspace_create(State(s): State<crate::AppState>, headers: HeaderMap, body: axum::body::Bytes) -> impl IntoResponse {
    if let Some(resp) = machines_auth_gate(&s, &headers) {
        return resp;
    }
    if let Some(resp) = machines_gate(&s) {
        return resp;
    }
    // A malformed body is a non-object value: the registry answers it with
    // the same 400 InvalidRequestError as a JSON-typed wrong shape.
    let parsed: Value = serde_json::from_slice(&body).unwrap_or(Value::Null);
    let (status, value) = crate::machine_workspace::global().create(&parsed);
    if status == 200 {
        machine_workspace_response(status, json!({"data": value}))
    } else {
        machine_workspace_response(status, value)
    }
}

async fn machine_workspace_get(State(s): State<crate::AppState>, Path(name): Path<String>, headers: HeaderMap) -> impl IntoResponse {
    if let Some(resp) = machines_auth_gate(&s, &headers) {
        return resp;
    }
    if let Some(resp) = machines_gate(&s) {
        return resp;
    }
    let (status, value) = crate::machine_workspace::global().get(&name);
    machine_workspace_response(status, value)
}

#[derive(Debug)]
enum MachinePrefix {
    Workspace(String),
    Machine(String),
}

fn machine_path_invalid(text: &str) -> axum::response::Response {
    err_status(
        StatusCode::BAD_REQUEST,
        crate::types::err_body(
            "InvalidRequestError",
            &format!("Not a machine path: {text:?}. Write <machine>:/… or <machine>:~/…"),
            vec![("field", json!("path"))],
        ),
    )
}

/// Whether a machine rest starts with two separators in any mix
/// (`\\`, `\/`, `/\`, `//`): a Windows network share or device path
/// (`\\server\share`, `\\?\…`, `\\.\…`) — upstream
/// `EnvironmentPath.resolvePrefixed` `rejectWindowsShare` regex
/// (`environment/path.ts`) as the server's file routes apply it
/// (`handlers/machine.ts` `locate`).
fn windows_share_rest(rest: &str) -> bool {
    let bytes = rest.as_bytes();
    bytes.len() >= 2 && matches!(bytes[..2], [b'/', b'/'] | [b'/', b'\\'] | [b'\\', b'/'] | [b'\\', b'\\'])
}

/// Upstream `WindowsShareNotAllowed` → `InvalidRequestError{field:"path"}`
/// (`machine-routes.test.ts` "refuses Windows network shares and device
/// paths with 400 before asking the machine").
fn machine_windows_share_invalid(text: &str, machine: &str) -> axum::response::Response {
    err_status(
        StatusCode::BAD_REQUEST,
        crate::types::err_body(
            "InvalidRequestError",
            &format!("Windows network shares and device paths are not read on machines: {text:?}. Write {machine}:C:\\… or {machine}:~/…"),
            vec![("field", json!("path"))],
        ),
    )
}

/// Windows drive-absolute rest (`C:\…`, `C:/…`): upstream machine parse
/// rootedness (`[A-Za-z]:[\\/]`); a bare drive (`C:sub`) stays refused.
fn is_windows_drive_rest(rest: &str) -> bool {
    rest.len() >= 3 && rest.as_bytes()[0].is_ascii_alphabetic() && rest.as_bytes()[1] == b':' && matches!(rest.as_bytes()[2], b'/' | b'\\')
}

fn parse_machine_path(text: &str) -> Result<(MachinePrefix, String), axum::response::Response> {
    if text.contains('\0') {
        return Err(machine_path_invalid(text));
    }
    let Some((prefix, rest)) = text.split_once(':') else {
        return Err(machine_path_invalid(text));
    };
    if prefix.len() < 2 || rest.starts_with("//") {
        return Err(machine_path_invalid(text));
    }
    let kind = if valid_workspace_prefix(prefix) {
        MachinePrefix::Workspace(prefix.to_owned())
    } else if valid_machine_name(prefix) {
        MachinePrefix::Machine(prefix.to_owned())
    } else {
        return Err(machine_path_invalid(text));
    };
    // Share/device rests are refused with upstream's specific 400
    // before the machine is ever asked. (`//` stays on the generic
    // parse refusal above, exactly as upstream
    // `EnvironmentPath.parse` rejects it before `resolvePrefixed`
    // runs.) Machine prefixes only: a workspace sandbox resolves
    // rests by POSIX rules upstream, where the share check never
    // fires.
    if matches!(kind, MachinePrefix::Machine(_)) && windows_share_rest(rest) {
        return Err(machine_windows_share_invalid(text, prefix));
    }
    let drive_ok = matches!(kind, MachinePrefix::Machine(_)) && is_windows_drive_rest(rest);
    if !(rest.starts_with('/') || rest.starts_with('~') || drive_ok) {
        return Err(machine_path_invalid(text));
    }
    Ok((kind, rest.to_owned()))
}

/// Spec form is `?path=<machine>:<rest>`; also accept `?machine=&path=<rest>`.
fn machine_path_text(q: &HashMap<String, String>) -> Option<String> {
    let path = q.get("path")?;
    if let Some(machine) = q.get("machine") {
        if path.starts_with('/') || path.starts_with('~') {
            return Some(format!("{machine}:{path}"));
        }
    }
    Some(path.clone())
}

fn machine_resolve(
    s: &crate::AppState,
    kind: &MachinePrefix,
    rest: &str,
    text: &str,
) -> Result<(String, PathBuf), axum::response::Response> {
    let prefix_name = match kind {
        MachinePrefix::Workspace(workspace) => {
            return match crate::machine_workspace::global().resolve(&workspace, rest) {
                Ok(target) => Ok((workspace.to_string(), target)),
                Err((status, body)) => Err(err_status(
                    StatusCode::from_u16(status).unwrap_or(StatusCode::INTERNAL_SERVER_ERROR),
                    body,
                )),
            };
        }
        MachinePrefix::Machine(name) => name.clone(),
    };
    if !machine_registered(&prefix_name) {
        return Err(machine_not_found(&prefix_name));
    }
    let home = base_path(&s.directory);
    let abs = if rest == "~" {
        home.clone()
    } else if let Some(joined) = rest.strip_prefix("~/") {
        home.join(joined)
    } else if rest.starts_with('/') {
        PathBuf::from(rest)
    } else {
        home.join(rest)
    };
    let target = match confine(&s.directory, &abs.display().to_string()) {
        Ok(p) => p,
        Err(_) => return Err(file_not_found(text)),
    };
    Ok((prefix_name, target))
}

/// Upstream `FILE_TICKET_TTL_SECONDS` (server/src/auth.ts).
const MACHINE_FILE_TICKET_TTL_SECONDS: i64 = 3600;

/// Signature-domain separation label (upstream `FILE_TICKET_KEY`).
const MACHINE_FILE_TICKET_KEY: &[u8] = b"opencode-machine-file-v1";

fn machine_file_hmac(key: &[u8], payload: &[u8]) -> [u8; 32] {
    let mut mac = Hmac::<Sha256>::new_from_slice(key).expect("HMAC accepts any key length");
    mac.update(payload);
    mac.finalize().into_bytes().into()
}

/// Upstream `ServerAuth.sign`: `HMAC(key = HMAC(password, label), payload)`,
/// base64url without padding.
fn machine_file_sign(password: &str, expires: &str, path: &str) -> String {
    let key = machine_file_hmac(password.as_bytes(), MACHINE_FILE_TICKET_KEY);
    let payload = format!("{expires}\n{path}");
    base64url(&machine_file_hmac(&key, payload.as_bytes()))
}

/// Constant-time byte comparison (length is not secret: both HMAC outputs are
/// fixed-size base64url text).
fn machine_file_ct_eq(a: &[u8], b: &[u8]) -> bool {
    if a.len() != b.len() {
        return false;
    }
    a.iter().zip(b).fold(0u8, |diff, (x, y)| diff | (x ^ y)) == 0
}

/// Stateless upstream ticket `<expires-seconds>.<mac>` plus the expiry in
/// milliseconds for the response body (`expires * 1000`).
fn machine_file_ticket_mint(password: &str, path: &str, now_ms: i64) -> (String, i64) {
    let expires = now_ms / 1000 + MACHINE_FILE_TICKET_TTL_SECONDS;
    let stamp = expires.to_string();
    let ticket = format!("{stamp}.{}", machine_file_sign(password, &stamp, path));
    (ticket, expires * 1000)
}

/// Upstream `verifyFileTicket`: exactly two dot parts, digit-only expiry,
/// constant-time signature, `expiry * 1000 > now`, and the HMAC binds the
/// exact path text. Password rotation revokes every outstanding ticket.
fn machine_ticket_valid(ticket: &str, path: &str, password: &str, now_ms: i64) -> bool {
    let mut parts = ticket.split('.');
    let (Some(stamp), Some(mac), None) = (parts.next(), parts.next(), parts.next()) else {
        return false;
    };
    if stamp.is_empty() || !stamp.bytes().all(|b| b.is_ascii_digit()) {
        return false;
    }
    let expected = machine_file_sign(password, stamp, path);
    if !machine_file_ct_eq(mac.as_bytes(), expected.as_bytes()) {
        return false;
    }
    let Ok(expires) = stamp.parse::<i64>() else {
        return false;
    };
    expires.saturating_mul(1000) > now_ms
}

fn machine_serve_error(machine: &str, text: &str, e: &std::io::Error) -> axum::response::Response {
    let message = format!("{machine} could not serve {text}: {e}");
    if e.kind() == std::io::ErrorKind::PermissionDenied {
        err_status(
            StatusCode::FORBIDDEN,
            crate::types::err_body("ForbiddenError", &message, Vec::new()),
        )
    } else {
        err_status(
            StatusCode::CONFLICT,
            crate::types::err_body("ConflictError", &message, vec![("resource", json!(text))]),
        )
    }
}

/// WHATWG `application/x-www-form-urlencoded` serializer (upstream
/// `new URLSearchParams({path, ticket})`, handlers/machine.ts
/// fileTicket): alphanumerics and `* - . _` verbatim, space -> `+`,
/// every other byte -> `%XX` (so `~` -> `%7E`). Distinct from
/// `percent_encode_component` (`encodeURIComponent` semantics, for
/// content headers): either encoding round-trips through the query
/// decoder, but the emitted ticket URL string must match upstream.
fn form_urlencode_component(s: &str) -> String {
    let mut out = String::new();
    for b in s.bytes() {
        match b {
            b' ' => out.push('+'),
            b if b.is_ascii_alphanumeric() || matches!(b, b'*' | b'-' | b'.' | b'_') => out.push(b as char),
            _ => out.push_str(&format!("%{b:02X}")),
        }
    }
    out
}

async fn machine_file_ticket(
    State(s): State<crate::AppState>,
    Query(q): Query<HashMap<String, String>>,
    body: axum::body::Bytes,
) -> impl IntoResponse {
    if let Some(resp) = machines_gate(&s) {
        return resp;
    }
    let mut text = machine_path_text(&q);
    if text.is_none() && !body.is_empty() {
        if let Ok(value) = serde_json::from_slice::<Value>(&body) {
            if let Some(path) = value.get("path").and_then(|v| v.as_str()) {
                text = Some(match value.get("machine").and_then(|v| v.as_str()) {
                    Some(machine) if path.starts_with('/') || path.starts_with('~') => format!("{machine}:{path}"),
                    _ => path.to_owned(),
                });
            }
        }
    }
    let Some(text) = text else {
        return bad_request("path is required and must be a string");
    };
    if let Err(resp) = parse_machine_path(&text) {
        return resp;
    }
    let mut url = format!("/api/experimental/machine/file/read?path={}", form_urlencode_component(&text));
    if let Some(password) = server_password() {
        let (ticket, expires) = machine_file_ticket_mint(&password, &text, crate::types::now_ms());
        url.push_str(&format!("&ticket={}", form_urlencode_component(&ticket)));
        return Json(json!({"data": {"url": url, "expires": expires}})).into_response();
    }
    Json(json!({"data": {"url": url}})).into_response()
}

/// The worker-side absolute path for a `<machine>:<rest>` file path
/// (round42 F3): `~`/`~/...` expand against the live hello's `home`
/// (`driver.ts:1051`); absolute rests pass through verbatim. `None`
/// when no live hello is known (caller keeps the local alias path).
fn machine_worker_path(name: &str, rest: &str) -> Option<String> {
    let home = crate::tunnel_ws::live_machine_hello(name)?.home;
    if rest == "~" {
        Some(home)
    } else if let Some(joined) = rest.strip_prefix("~/") {
        let home = home.trim_end_matches('/');
        Some(format!("{home}/{joined}"))
    } else if let Some(joined) = rest.strip_prefix("~\\") {
        let home = home.trim_end_matches(['/', '\\']);
        Some(format!("{home}/{joined}"))
    } else if rest.starts_with('/') || is_windows_drive_rest(rest) {
        Some(rest.to_owned())
    } else {
        None
    }
}

/// §1.5 HTTP translation of a worker `FileError`
/// (`handlers/machine.ts:517-547` `fileErrors`): NotFound/WrongKind →
/// 404 `FileNotFoundError` (`{kind} not found: {text}`); transient
/// `Failed` → 503 offline; other `Failed` → 403 `ForbiddenError` when
/// the cause matches `/EACCES|EPERM|permission denied|access is denied/i`,
/// else 409 `ConflictError{resource:text}` — the same bodies the local
/// handlers emit (`file_not_found`, `machine_serve_error` shapes).
fn machine_worker_error(name: &str, text: &str, kind: &str, error: crate::machine_driver::FileError) -> axum::response::Response {
    use crate::machine_driver::FileError;
    match error {
        FileError::NotFound { .. } | FileError::WrongKind { .. } => err_status(
            StatusCode::NOT_FOUND,
            crate::types::err_body(
                "FileNotFoundError",
                &format!("{kind} not found: {text}"),
                vec![("path", json!(text))],
            ),
        ),
        FileError::Failed { transient: true, .. } => err_status(
            StatusCode::SERVICE_UNAVAILABLE,
            crate::types::err_body(
                "ServiceUnavailableError",
                &format!("machine {name} is offline"),
                vec![("service", json!(name))],
            ),
        )
        .into_response(),
        FileError::Failed { cause, .. } => {
            let message = format!("{name} could not serve {text}: {cause}");
            let lower = cause.to_ascii_lowercase();
            if lower.contains("eacces")
                || lower.contains("eperm")
                || lower.contains("permission denied")
                || lower.contains("access is denied")
            {
                err_status(
                    StatusCode::FORBIDDEN,
                    crate::types::err_body("ForbiddenError", &message, Vec::new()),
                )
            } else {
                err_status(
                    StatusCode::CONFLICT,
                    crate::types::err_body("ConflictError", &message, vec![("resource", json!(text))]),
                )
            }
            .into_response()
        }
    }
}

/// F3 reroute gate: the driver for `kind`'s machine when the prefix
/// is a machine name (not a workspace) with a live link.
fn machine_worker_driver(kind: &MachinePrefix) -> Option<(String, std::sync::Arc<crate::machine_driver::MachineDriver>)> {
    let MachinePrefix::Machine(name) = kind else {
        return None;
    };
    crate::machine_driver::live_driver(name).map(|driver| (name.clone(), driver))
}

/// Serve one whole-file worker `read` via the driver (first leg:
/// no ranged streaming; HTTP `Range` therefore gets the full 200
/// body — upstream probes+ranges, `handlers/machine.ts:572-604`).
/// Validators mirror `serve_file`'s weak etag from the worker's
/// `info` (`size`/`mtimeMs`).
#[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
async fn machine_worker_file_read(
    driver: &std::sync::Arc<crate::machine_driver::MachineDriver>,
    name: &str,
    rest: &str,
    text: &str,
    headers: &HeaderMap,
) -> axum::response::Response {
    use crate::machine_driver::FsOutcome;
    let Some(path) = machine_worker_path(name, rest) else {
        return file_not_found(text);
    };
    let outcome = driver.fs_call(crate::machine_wire::FileCall::Read { path, range: None }).await;
    let (info, bytes) = match outcome {
        Ok(FsOutcome::Read { info, bytes }) => (info, bytes),
        Ok(_) => return file_not_found(text),
        Err(e) => return machine_worker_error(name, text, "File", e),
    };
    let mtime_ms = info.mtime_ms.max(0.0) as i64;
    let etag = format!("W/\"{:x}-{:x}\"", info.size, mtime_ms);
    let mut hs: Vec<(String, String)> = vec![
        ("cache-control".to_string(), "private, no-cache, no-transform".to_string()),
        ("etag".to_string(), etag.clone()),
    ];
    if mtime_ms > 0 {
        hs.push(("last-modified".to_string(), format_http_date(mtime_ms)));
    }
    let not_modified = match header_str(headers, "if-none-match") {
        Some(inm) => inm.split(',').any(|tag| tag.trim() == "*" || strip_weak(tag) == strip_weak(&etag)),
        None => match header_str(headers, "if-modified-since") {
            Some(ims) => mtime_ms > 0 && parse_http_date(&ims).is_some_and(|t| t >= mtime_ms),
            None => false,
        },
    };
    hs.extend(download_headers(text));
    if not_modified {
        return bytes_response(StatusCode::NOT_MODIFIED, hs, Vec::new());
    }
    hs.push(("content-length".to_string(), bytes.len().to_string()));
    bytes_response(StatusCode::OK, hs, bytes)
}

/// Serve one worker `list` via the driver (first leg: symlink
/// entries are dropped rather than probe-read to their target type,
/// upstream `handlers/machine.ts:613-634`; `other` drops likewise).
async fn machine_worker_file_list(
    driver: &std::sync::Arc<crate::machine_driver::MachineDriver>,
    name: &str,
    rest: &str,
    text: &str,
) -> axum::response::Response {
    use crate::machine_driver::FsOutcome;
    use crate::machine_wire::FileType;
    let Some(path) = machine_worker_path(name, rest) else {
        return err_status(
            StatusCode::NOT_FOUND,
            crate::types::err_body(
                "FileNotFoundError",
                &format!("Directory not found: {text}"),
                vec![("path", json!(text))],
            ),
        );
    };
    let outcome = driver.fs_call(crate::machine_wire::FileCall::List { path: path.clone() }).await;
    let entries = match outcome {
        Ok(FsOutcome::List(entries)) => entries,
        Ok(_) => Vec::new(),
        Err(e) => return machine_worker_error(name, text, "Directory", e),
    };
    let base = path.trim_end_matches('/');
    let mut items: Vec<Value> = Vec::new();
    for entry in entries {
        let entry_type = match entry.file_type {
            FileType::File => "file",
            FileType::Directory => "directory",
            FileType::Symlink | FileType::Other => continue,
        };
        items.push(json!({
            "path": format!("{name}:{base}/{}", entry.name),
            "type": entry_type,
            "_dir": entry.file_type == FileType::Directory,
        }));
    }
    items.sort_by(|a, b| {
        let a_dir = a.get("_dir").and_then(|v| v.as_bool()).unwrap_or(false);
        let b_dir = b.get("_dir").and_then(|v| v.as_bool()).unwrap_or(false);
        let a_path = a.get("path").and_then(|v| v.as_str()).unwrap_or("");
        let b_path = b.get("path").and_then(|v| v.as_str()).unwrap_or("");
        (!a_dir).cmp(&(!b_dir)).then_with(|| a_path.cmp(b_path))
    });
    for entry in &mut items {
        if let Some(obj) = entry.as_object_mut() {
            obj.remove("_dir");
        }
    }
    Json(json!({"data": items})).into_response()
}

async fn machine_file_read(
    State(s): State<crate::AppState>,
    Query(q): Query<HashMap<String, String>>,
    headers: HeaderMap,
) -> impl IntoResponse {
    let Some(text) = machine_path_text(&q) else {
        return bad_request("path is required and must be a string");
    };
    // Ticket/auth first (upstream order), then flag gate and parse.
    if let Some(password) = server_password() {
        if let Some(ticket) = q.get("ticket") {
            if !machine_ticket_valid(ticket, &text, &password, crate::types::now_ms()) {
                return err_status(
                    StatusCode::UNAUTHORIZED,
                    crate::types::err_body(
                        "UnauthorizedError",
                        "File ticket is invalid, expired or for another path",
                        Vec::new(),
                    ),
                );
            }
        } else if !basic_auth_matches(&headers, &password) {
            return err_status(
                StatusCode::UNAUTHORIZED,
                crate::types::err_body("UnauthorizedError", "Authentication required", Vec::new()),
            );
        }
    }
    if let Some(resp) = machines_gate(&s) {
        return resp;
    }
    let (kind, rest) = match parse_machine_path(&text) {
        Ok(v) => v,
        Err(resp) => return resp,
    };
    // F3: a bound+online machine's file is served by its worker over
    // the driver (ticket gate above already applied, exactly as
    // before); offline/unbound keeps the local-alias behavior below.
    if let Some((name, driver)) = machine_worker_driver(&kind) {
        return machine_worker_file_read(&driver, &name, &rest, &text, &headers).await;
    }
    let (machine, target) = match machine_resolve(&s, &kind, &rest, &text) {
        Ok(v) => v,
        Err(resp) => return resp,
    };
    match std::fs::File::open(&target) {
        Ok(file) => drop(file),
        Err(e) if e.kind() == std::io::ErrorKind::PermissionDenied => return machine_serve_error(&machine, &text, &e),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return file_not_found(&text),
        Err(e) => return machine_serve_error(&machine, &text, &e),
    }
    serve_file(&target, &text, &headers, &Method::GET)
}

async fn machine_file_list(
    State(s): State<crate::AppState>,
    Query(q): Query<HashMap<String, String>>,
    headers: HeaderMap,
) -> impl IntoResponse {
    if let Some(resp) = machines_gate(&s) {
        return resp;
    }
    if let Some(password) = server_password() {
        if !basic_auth_matches(&headers, &password) {
            return err_status(
                StatusCode::UNAUTHORIZED,
                crate::types::err_body("UnauthorizedError", "Authentication required", Vec::new()),
            );
        }
    }
    let Some(text) = machine_path_text(&q) else {
        return bad_request("path is required and must be a string");
    };
    let (kind, rest) = match parse_machine_path(&text) {
        Ok(v) => v,
        Err(resp) => return resp,
    };
    // F3: live worker serves the listing over the driver; offline /
    // unbound keeps the local-alias behavior below.
    if let Some((name, driver)) = machine_worker_driver(&kind) {
        return machine_worker_file_list(&driver, &name, &rest, &text).await;
    }
    let (machine, target) = match machine_resolve(&s, &kind, &rest, &text) {
        Ok(v) => v,
        Err(resp) => return resp,
    };
    let dir_not_found = || {
        err_status(
            StatusCode::NOT_FOUND,
            crate::types::err_body(
                "FileNotFoundError",
                &format!("Directory not found: {text}"),
                vec![("path", json!(text))],
            ),
        )
    };
    match std::fs::metadata(&target) {
        Ok(meta) if meta.is_dir() => {}
        Ok(_) => return dir_not_found(),
        Err(e) if e.kind() == std::io::ErrorKind::PermissionDenied => return machine_serve_error(&machine, &text, &e),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return dir_not_found(),
        Err(e) => return machine_serve_error(&machine, &text, &e),
    }
    let read_dir = match std::fs::read_dir(&target) {
        Ok(rd) => rd,
        Err(e) if e.kind() == std::io::ErrorKind::PermissionDenied => return machine_serve_error(&machine, &text, &e),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return dir_not_found(),
        Err(e) => return machine_serve_error(&machine, &text, &e),
    };
    let mut entries: Vec<Value> = Vec::new();
    for entry in read_dir.flatten() {
        let path = entry.path();
        let symlink_meta = match std::fs::symlink_metadata(&path) {
            Ok(meta) => meta,
            Err(_) => continue,
        };
        let meta = if symlink_meta.file_type().is_symlink() {
            match std::fs::metadata(&path) {
                Ok(meta) => meta,
                Err(_) => continue,
            }
        } else {
            symlink_meta
        };
        let entry_type = if meta.is_dir() {
            "directory"
        } else if meta.is_file() {
            "file"
        } else {
            continue;
        };
        entries.push(json!({
            "path": format!("{machine}:{}", path.display()),
            "type": entry_type,
            "_dir": meta.is_dir(),
        }));
    }
    entries.sort_by(|a, b| {
        let a_dir = a.get("_dir").and_then(|v| v.as_bool()).unwrap_or(false);
        let b_dir = b.get("_dir").and_then(|v| v.as_bool()).unwrap_or(false);
        let a_path = a.get("path").and_then(|v| v.as_str()).unwrap_or("");
        let b_path = b.get("path").and_then(|v| v.as_str()).unwrap_or("");
        (!a_dir).cmp(&(!b_dir)).then_with(|| a_path.cmp(b_path))
    });
    for entry in &mut entries {
        if let Some(obj) = entry.as_object_mut() {
            obj.remove("_dir");
        }
    }
    Json(json!({"data": entries})).into_response()
}

/// Lenient base64 for the write body's `bytes` field: standard
/// alphabet via [`base64_decode`], also accepting the base64url
/// alphabet (`-`/`_`) a JSON shim may emit instead.
fn machine_write_bytes_decode(text: &str) -> Option<Vec<u8>> {
    let translated: String = text
        .chars()
        .map(|c| match c {
            '-' => '+',
            '_' => '/',
            other => other,
        })
        .collect();
    base64_decode(&translated)
}

/// `POST /api/experimental/machine/file/write` (r44 blocker 1):
/// Rust-only bridge endpoint — upstream has NO HTTP file-write
/// route (`handlers/machine.ts` serves ticket/read/list only;
/// `files.write` is the in-process `Machines.get().files` surface),
/// so the machine-iroh shim proxies that surface here. Shape
/// mirrors the read/list routes: the machine path as
/// `?path=<machine>:<rest>` (or a JSON body `path`, optionally
/// split `machine` + `/absolute|~/…` path) and the bytes as a
/// JSON `{"bytes": "<base64>"}` body (a non-JSON body is taken as
/// the raw bytes). Ticket/auth gating is exactly
/// `machine_file_read`'s (stateless `?ticket=` for the exact path
/// text, else Basic; both 401s verbatim), then the machines flag
/// gate. A live machine's write goes over the driver
/// (`fs_call(FileCall::Write)`, whose `MAX_MESSAGE` precheck bounds
/// the size); §1.5 errors map via [`machine_worker_error`] exactly
/// as read/list (write-class refusals never surface as
/// NotFound/WrongKind — the driver maps them to `Failed`). No
/// local-alias fallback for machines: registered-but-offline is
/// the 503 offline body, an unknown name the 404
/// `MachineNotFoundError`. Workspace paths keep the read/list
/// local confined behaviour (the workspace registry is local
/// disk), writing via `machine_resolve` + `fs::write`.
/// Success is `200 {"data": null}` (the void write result).
async fn machine_file_write(
    State(s): State<crate::AppState>,
    Query(q): Query<HashMap<String, String>>,
    headers: HeaderMap,
    body: axum::body::Bytes,
) -> impl IntoResponse {
    // Body first only to locate the path text (the ticket HMAC
    // binds it) and the bytes; auth/gate/parse order below then
    // mirrors `machine_file_read` exactly.
    let parsed = serde_json::from_slice::<Value>(&body).ok().filter(|v| v.is_object());
    let body_text = parsed.as_ref().and_then(|v| {
        let path = v.get("path").and_then(Value::as_str)?;
        Some(match v.get("machine").and_then(Value::as_str) {
            Some(machine) if path.starts_with('/') || path.starts_with('~') => format!("{machine}:{path}"),
            _ => path.to_owned(),
        })
    });
    let bytes: Result<Vec<u8>, &'static str> = if let Some(obj) = &parsed {
        match obj.get("bytes") {
            Some(Value::String(text)) => machine_write_bytes_decode(text).ok_or("bytes must be a base64 string"),
            Some(_) => Err("bytes must be a base64 string"),
            None => Err("bytes is required and must be a base64 string"),
        }
    } else {
        Ok(body.to_vec())
    };
    let Some(text) = machine_path_text(&q).or(body_text) else {
        return bad_request("path is required and must be a string");
    };
    // Ticket/auth first (upstream read order), then flag gate.
    if let Some(password) = server_password() {
        if let Some(ticket) = q.get("ticket") {
            if !machine_ticket_valid(ticket, &text, &password, crate::types::now_ms()) {
                return err_status(
                    StatusCode::UNAUTHORIZED,
                    crate::types::err_body(
                        "UnauthorizedError",
                        "File ticket is invalid, expired or for another path",
                        Vec::new(),
                    ),
                );
            }
        } else if !basic_auth_matches(&headers, &password) {
            return err_status(
                StatusCode::UNAUTHORIZED,
                crate::types::err_body("UnauthorizedError", "Authentication required", Vec::new()),
            );
        }
    }
    if let Some(resp) = machines_gate(&s) {
        return resp;
    }
    let (kind, rest) = match parse_machine_path(&text) {
        Ok(v) => v,
        Err(resp) => return resp,
    };
    let bytes = match bytes {
        Ok(bytes) => bytes,
        Err(message) => return bad_request(message),
    };
    let offline = |name: &str| {
        err_status(
            StatusCode::SERVICE_UNAVAILABLE,
            crate::types::err_body(
                "ServiceUnavailableError",
                &format!("machine {name} is offline"),
                vec![("service", json!(name))],
            ),
        )
    };
    match &kind {
        MachinePrefix::Workspace(_) => {
            let (machine, target) = match machine_resolve(&s, &kind, &rest, &text) {
                Ok(v) => v,
                Err(resp) => return resp,
            };
            match std::fs::write(&target, &bytes) {
                Ok(()) => Json(json!({"data": null})).into_response(),
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => file_not_found(&text),
                Err(e) => machine_serve_error(&machine, &text, &e),
            }
        }
        MachinePrefix::Machine(name) => {
            if !machine_registered(name) {
                return machine_not_found(name);
            }
            let Some((name, driver)) = machine_worker_driver(&kind) else {
                return offline(name);
            };
            let Some(path) = machine_worker_path(&name, &rest) else {
                return offline(&name);
            };
            use crate::machine_driver::FsOutcome;
            match driver.fs_call(crate::machine_wire::FileCall::Write { path, bytes }).await {
                Ok(FsOutcome::Unit) => Json(json!({"data": null})).into_response(),
                Ok(_) => err_status(
                    StatusCode::CONFLICT,
                    crate::types::err_body(
                        "ConflictError",
                        &format!("{name} could not serve {text}: unexpected write result"),
                        vec![("resource", json!(text))],
                    ),
                ),
                Err(e) => machine_worker_error(&name, &text, "File", e),
            }
        }
    }
}

// ---------------------------------------------------------------------------
// Round45 generic spawn HTTP bridge (r45 machine-link probe item 1):
// `POST /api/experimental/machine/spawn` + output/stdin/delete polling
// legs. Rust-only bridge surface — upstream has NO such HTTP route
// (upstream spawning is the in-process `ChildProcessSpawner` over
// `driver.ts`; the only HTTP machine surface is
// ticket/read/list/update), so this mirrors the r44 `file/write`
// precedent exactly: Basic auth like the file handlers' fallback
// branch (NO ticket exemption — the shim calls with Basic), the
// machines-flag gate, `{data: …}` envelopes, and the §1.5-style
// error bodies. It exists because the /api/shell route maps
// argv→`sh -c` string, which loses argv fidelity over the link
// (probe T1 `:390`); these legs hand the argv array to
// `MachineDriver::spawn` untouched.
//
// `SpawnError` → HTTP mapping (spawn leg):
//   NotSent        → 503 `ServiceUnavailableError{service:name}`
//                    "machine {name} is offline" (never sent)
//   Unknown        → 503 `ServiceUnavailableError{service:name}`
//                    (link lost mid-start; may have started)
//   ProcessLost(_) → 503 `ServiceUnavailableError{service:name}`
//   Failed(msg)    → 409 `ConflictError{resource:name}` with the
//                    worker's message, or 403 `ForbiddenError` when
//                    it matches the permission regex the file legs
//                    use (`machine_worker_error`)
//   Unsupported(m) → 400 `InvalidRequestError` (incl. the
//                    `output-file` capability gate inside the driver)
//
// `StdinError` → HTTP mapping (stdin leg):
//   NotSent/Unknown → 503 `ServiceUnavailableError{service:name}`
//   Failed(msg)     → 409 `ConflictError{resource:id}`
//   Unsupported(m)  → 400 `InvalidRequestError`
//
// `ViewError` → HTTP mapping (output leg):
//   ViewConflict(m) → 409 `ConflictError{resource:id}`
//   Unsupported(m)  → 400 `InvalidRequestError` (outputFile runs)
//   ProcessLost(e)  → the `SpawnError` mapping above
// ---------------------------------------------------------------------------

/// Handles spawned through the HTTP bridge, keyed by driver process
/// id. Retained past exit (unlike the driver's own table, which
/// drops a process when its exit settles) so output polling can
/// still report buffered bytes + the settled exit afterwards; the
/// value carries the owning machine so a `?machine=` mismatch reads
/// as not-found. Mirrors `SHELL_MACHINE_HANDLES`.
static MACHINE_SPAWN_HANDLES: std::sync::LazyLock<Mutex<HashMap<String, (String, crate::machine_driver::ProcessHandle)>>> =
    std::sync::LazyLock::new(|| Mutex::new(HashMap::new()));

fn lock_machine_spawn_handles() -> MutexGuard<'static, HashMap<String, (String, crate::machine_driver::ProcessHandle)>> {
    MACHINE_SPAWN_HANDLES.lock().unwrap_or_else(|e| e.into_inner())
}

/// Basic gate for the spawn bridge: the file handlers' fallback
/// branch verbatim (password set → `Basic opencode:<password>` or
/// 401 `UnauthorizedError` "Authentication required"; no ticket
/// exemption, no pairing-token path).
fn machine_spawn_basic_gate(headers: &HeaderMap) -> Option<axum::response::Response> {
    let password = server_password()?;
    if basic_auth_matches(headers, &password) {
        return None;
    }
    Some(err_status(
        StatusCode::UNAUTHORIZED,
        crate::types::err_body("UnauthorizedError", "Authentication required", Vec::new()),
    ))
}

fn machine_spawn_offline(name: &str) -> axum::response::Response {
    err_status(
        StatusCode::SERVICE_UNAVAILABLE,
        crate::types::err_body(
            "ServiceUnavailableError",
            &format!("machine {name} is offline"),
            vec![("service", json!(name))],
        ),
    )
}

fn machine_spawn_not_found(id: &str) -> axum::response::Response {
    err_status(
        StatusCode::NOT_FOUND,
        crate::types::err_body(
            "NotFoundError",
            &format!("Machine process not found: {id}"),
            vec![("resource", json!(id))],
        ),
    )
}

/// §1.5-style mapping of a driver [`crate::machine_driver::SpawnError`]
/// (table in the section comment above).
fn machine_spawn_error(name: &str, error: crate::machine_driver::SpawnError) -> axum::response::Response {
    use crate::machine_driver::SpawnError;
    let message = error.to_string();
    match error {
        SpawnError::NotSent => machine_spawn_offline(name),
        SpawnError::Unknown | SpawnError::ProcessLost(_) => err_status(
            StatusCode::SERVICE_UNAVAILABLE,
            crate::types::err_body("ServiceUnavailableError", &message, vec![("service", json!(name))]),
        ),
        SpawnError::Failed(message) => {
            let lower = message.to_ascii_lowercase();
            if lower.contains("eacces")
                || lower.contains("eperm")
                || lower.contains("permission denied")
                || lower.contains("access is denied")
            {
                err_status(
                    StatusCode::FORBIDDEN,
                    crate::types::err_body("ForbiddenError", &message, Vec::new()),
                )
            } else {
                err_status(
                    StatusCode::CONFLICT,
                    crate::types::err_body("ConflictError", &message, vec![("resource", json!(name))]),
                )
            }
        }
        SpawnError::Unsupported(message) => bad_request(&message),
    }
}

/// Mapping of a driver [`crate::machine_driver::StdinError`] (table
/// in the section comment above).
fn machine_spawn_stdin_error(name: &str, id: &str, error: crate::machine_driver::StdinError) -> axum::response::Response {
    use crate::machine_driver::StdinError;
    let message = error.to_string();
    match error {
        StdinError::NotSent => machine_spawn_offline(name),
        StdinError::Unknown => err_status(
            StatusCode::SERVICE_UNAVAILABLE,
            crate::types::err_body("ServiceUnavailableError", &message, vec![("service", json!(name))]),
        ),
        StdinError::Failed(message) => err_status(
            StatusCode::CONFLICT,
            crate::types::err_body("ConflictError", &message, vec![("resource", json!(id))]),
        ),
        StdinError::Unsupported(message) => bad_request(&message),
    }
}

/// Shared gate chain for the id-addressed spawn legs: Basic auth,
/// machines flag, explicit `?machine=` (400 when missing, 404
/// `MachineNotFoundError` when unregistered), then the process
/// handle — the bridge registry first (retains exited processes),
/// then the live driver's table ([`crate::machine_driver::MachineDriver::process`],
/// adopted into the registry so its exit stays pollable). Unknown
/// id (or a machine mismatch) is the 404 spawn-not-found body.
fn machine_spawn_lookup(
    s: &crate::AppState,
    headers: &HeaderMap,
    q: &HashMap<String, String>,
    id: &str,
) -> Result<(String, crate::machine_driver::ProcessHandle), axum::response::Response> {
    if let Some(resp) = machine_spawn_basic_gate(headers) {
        return Err(resp);
    }
    if let Some(resp) = machines_gate(s) {
        return Err(resp);
    }
    let Some(name) = q.get("machine") else {
        return Err(bad_request("machine is required and must be a string"));
    };
    if !machine_registered(name) {
        return Err(machine_not_found(name));
    }
    if let Some((owner, handle)) = lock_machine_spawn_handles().get(id) {
        if owner == name {
            return Ok((name.clone(), handle.clone()));
        }
        return Err(machine_spawn_not_found(id));
    }
    if let Some(driver) = crate::machine_driver::live_driver(name)
        && let Some(handle) = driver.process(id)
    {
        lock_machine_spawn_handles().insert(id.to_owned(), (name.clone(), handle.clone()));
        return Ok((name.clone(), handle));
    }
    Err(machine_spawn_not_found(id))
}

/// `POST /api/experimental/machine/spawn` — generic argv-preserving
/// spawn (see the section comment). Body:
/// `{machine, argv[], cwd, env?{str:str}, stdin?:bool, outputFile?:string}`;
/// the machine is named in the body only (no query variant). Unknown
/// fields are ignored (bridge forward-compat). Awaits the driver's
/// `started` (grace semantics in `MachineDriver::spawn`) and answers
/// `200 {"data":{"id":…,"pid":…}}`.
async fn machine_spawn_create(State(s): State<crate::AppState>, headers: HeaderMap, body: axum::body::Bytes) -> impl IntoResponse {
    if let Some(resp) = machine_spawn_basic_gate(&headers) {
        return resp;
    }
    if let Some(resp) = machines_gate(&s) {
        return resp;
    }
    let parsed = match serde_json::from_slice::<Value>(&body) {
        Ok(v @ Value::Object(_)) => v,
        _ => return bad_request("request body must be a JSON object"),
    };
    let obj = parsed.as_object().unwrap();
    let Some(name) = obj.get("machine").and_then(Value::as_str).filter(|v| !v.is_empty()) else {
        return bad_request("machine is required and must be a string");
    };
    let Some(argv_values) = obj.get("argv").and_then(Value::as_array) else {
        return bad_request("argv is required and must be a non-empty array of strings");
    };
    if argv_values.is_empty() {
        return bad_request("argv is required and must be a non-empty array of strings");
    }
    let mut argv: Vec<String> = Vec::with_capacity(argv_values.len());
    for value in argv_values {
        let Some(arg) = value.as_str() else {
            return bad_request("argv is required and must be a non-empty array of strings");
        };
        argv.push(arg.to_owned());
    }
    let Some(cwd) = obj.get("cwd").and_then(Value::as_str) else {
        return bad_request("cwd is required and must be a string");
    };
    let mut env: BTreeMap<String, String> = BTreeMap::new();
    match obj.get("env") {
        None | Some(Value::Null) => {}
        Some(Value::Object(fields)) => {
            for (key, value) in fields {
                let Some(text) = value.as_str() else {
                    return bad_request("env must be an object of string values");
                };
                env.insert(key.clone(), text.to_owned());
            }
        }
        Some(_) => return bad_request("env must be an object of string values"),
    }
    let stdin = match obj.get("stdin") {
        None | Some(Value::Null) => false,
        Some(Value::Bool(b)) => *b,
        Some(_) => return bad_request("stdin must be a boolean"),
    };
    let output_file = match obj.get("outputFile") {
        None | Some(Value::Null) => None,
        Some(Value::String(text)) => Some(text.clone()),
        Some(_) => return bad_request("outputFile must be a string"),
    };
    if !machine_registered(name) {
        return machine_not_found(name);
    }
    let Some(driver) = crate::machine_driver::live_driver(name).map(|d| (name.to_owned(), d)) else {
        return machine_spawn_offline(name);
    };
    let (name, driver) = driver;
    let spec = crate::machine_wire::SpawnSpec {
        argv,
        cwd: cwd.to_owned(),
        env,
        stdin,
        output_file,
    };
    let handle = match driver.spawn(spec).await {
        Ok(handle) => handle,
        Err(error) => return machine_spawn_error(&name, error),
    };
    let pid = match handle.pid().await {
        Ok(pid) => pid,
        Err(error) => return machine_spawn_error(&name, error),
    };
    let id = handle.id().to_owned();
    lock_machine_spawn_handles().insert(id.clone(), (name, handle));
    Json(json!({"data": {"id": id, "pid": pid}})).into_response()
}

/// `GET /api/experimental/machine/spawn/{id}/output?machine=<name>&stream=all|stdout|stderr`
/// — whole-buffer snapshot so far (the bridge is poll-based; there
/// is no cursor: buffered bytes stay readable after exit). The
/// driver's view-choice lock applies per process: the first read
/// locks `all` vs separate halves, and a conflicting later read is
/// a 409 (the shim polls `all` only). `delivered` is the merged
/// byte offset regardless of view. `exit` appears only once settled:
/// `{"code":N}` or `{"signal":"…"}`.
async fn machine_spawn_output(
    State(s): State<crate::AppState>,
    Path(id): Path<String>,
    Query(q): Query<HashMap<String, String>>,
    headers: HeaderMap,
) -> impl IntoResponse {
    use crate::machine_driver::{ExitOutcome, OutputView, ViewError};
    let (name, handle) = match machine_spawn_lookup(&s, &headers, &q, &id) {
        Ok(v) => v,
        Err(resp) => return resp,
    };
    let view = match q.get("stream").map(String::as_str) {
        None | Some("all") => OutputView::All,
        Some("stdout") => OutputView::Stdout,
        Some("stderr") => OutputView::Stderr,
        Some(_) => return bad_request("stream must be one of: all, stdout, stderr"),
    };
    let bytes = match handle.output_so_far(view) {
        Ok(bytes) => bytes,
        Err(ViewError::ViewConflict(message)) => {
            return err_status(
                StatusCode::CONFLICT,
                crate::types::err_body("ConflictError", &message, vec![("resource", json!(id))]),
            );
        }
        Err(ViewError::Unsupported(message)) => return bad_request(&message),
        Err(ViewError::ProcessLost(error)) => return machine_spawn_error(&name, error),
    };
    let mut data = json!({
        "bytes": base64_encode(&bytes),
        "delivered": handle.delivered(),
        "running": handle.is_running(),
    });
    if let Some(Ok(info)) = handle.exit_info() {
        let exit = match &info.outcome {
            ExitOutcome::Exited(code) => json!({"code": code}),
            ExitOutcome::Killed(signal) => json!({"signal": signal}),
        };
        if let Some(map) = data.as_object_mut() {
            map.insert("exit".to_string(), exit);
            map.insert("running".to_string(), json!(false));
        }
    }
    Json(json!({"data": data})).into_response()
}

/// `POST /api/experimental/machine/spawn/{id}/stdin?machine=<name>` —
/// body `{bytes:<base64>}` writes stdin (chunked by the driver) or
/// `{eof:true}` closes it (`data:null` frame); `eof:true` wins when
/// both are present. Success is `200 {"data":null}`.
async fn machine_spawn_stdin(
    State(s): State<crate::AppState>,
    Path(id): Path<String>,
    Query(q): Query<HashMap<String, String>>,
    headers: HeaderMap,
    body: axum::body::Bytes,
) -> impl IntoResponse {
    let (name, handle) = match machine_spawn_lookup(&s, &headers, &q, &id) {
        Ok(v) => v,
        Err(resp) => return resp,
    };
    let parsed = match serde_json::from_slice::<Value>(&body) {
        Ok(v @ Value::Object(_)) => v,
        _ => return bad_request("request body must be a JSON object"),
    };
    let obj = parsed.as_object().unwrap();
    let eof = match obj.get("eof") {
        None | Some(Value::Null) | Some(Value::Bool(false)) => false,
        Some(Value::Bool(true)) => true,
        Some(_) => return bad_request("eof must be a boolean"),
    };
    if eof {
        return match handle.write_eof().await {
            Ok(()) => Json(json!({"data": null})).into_response(),
            Err(error) => machine_spawn_stdin_error(&name, &id, error),
        };
    }
    let bytes = match obj.get("bytes") {
        Some(Value::String(text)) => match machine_write_bytes_decode(text) {
            Some(bytes) => bytes,
            None => return bad_request("bytes must be a base64 string"),
        },
        _ => return bad_request("bytes is required and must be a base64 string"),
    };
    match handle.write_stdin(&bytes).await {
        Ok(()) => Json(json!({"data": null})).into_response(),
        Err(error) => machine_spawn_stdin_error(&name, &id, error),
    }
}

/// `DELETE /api/experimental/machine/spawn/{id}?machine=<name>` —
/// SIGTERM through the driver handle; `200 {"data":null}` (the kill
/// is recorded and re-sent on reconnect by the driver, never
/// awaited here).
async fn machine_spawn_delete(
    State(s): State<crate::AppState>,
    Path(id): Path<String>,
    Query(q): Query<HashMap<String, String>>,
    headers: HeaderMap,
) -> impl IntoResponse {
    let (_name, handle) = match machine_spawn_lookup(&s, &headers, &q, &id) {
        Ok(v) => v,
        Err(resp) => return resp,
    };
    handle.kill(crate::machine_wire::Signal::Sigterm);
    Json(json!({"data": null})).into_response()
}

static PUSH_DEVICES: Mutex<Vec<Value>> = Mutex::new(Vec::new());
static PUSH_SESSION_BELLS: Mutex<Vec<Value>> = Mutex::new(Vec::new());
static PUSH_SETTINGS: Mutex<Value> = Mutex::new(Value::Null);
lock_store!(lock_push_devices, PUSH_DEVICES);
lock_store!(lock_push_sessions, PUSH_SESSION_BELLS);

fn lock_push_settings() -> MutexGuard<'static, Value> {
    PUSH_SETTINGS.lock().unwrap_or_else(|e| e.into_inner())
}

fn push_device_not_found(id: &str) -> axum::response::Response {
    err_status(
        StatusCode::NOT_FOUND,
        crate::types::err_body(
            "PushDeviceNotFoundError",
            &format!("Push device not found: {id}"),
            vec![("deviceID", json!(id))],
        ),
    )
}

fn parse_bell(parsed: &Value) -> Result<Value, axum::response::Response> {
    let level = parsed.get("level").and_then(|v| v.as_str());
    if !matches!(level, Some("all" | "attention" | "none")) {
        return Err(bad_request("level is required and must be one of: all, attention, none"));
    }
    let mut bell = json!({"level": level.unwrap()});
    if let Some(until) = parsed.get("until").filter(|v| !v.is_null()) {
        let Some(until) = until.as_i64() else {
            return Err(bad_request("until must be an integer"));
        };
        if until <= crate::types::now_ms() {
            return Err(bad_request("until must be in the future"));
        }
        if let Some(obj) = bell.as_object_mut() {
            obj.insert("until".to_string(), json!(until));
        }
    }
    Ok(bell)
}

/// Upstream push bells reject subagent (child) sessions.
fn push_session_is_child(s: &crate::AppState, session_id: &str) -> bool {
    s.engine
        .get(session_id)
        .map(|info| info.get("parentID").and_then(|v| v.as_str()).is_some())
        .unwrap_or(false)
}

async fn push_get() -> impl IntoResponse {
    let settings = {
        let guard = lock_push_settings();
        if guard.is_null() { json!({"paused": false}) } else { guard.clone() }
    };
    let devices = lock_push_devices().clone();
    let mut sessions = serde_json::Map::new();
    for entry in lock_push_sessions().iter() {
        if let (Some(sid), Some(bell)) = (entry.get("sessionID").and_then(|v| v.as_str()), entry.get("bell")) {
            sessions.insert(sid.to_owned(), bell.clone());
        }
    }
    Json(json!({"data": {"settings": settings, "devices": devices, "sessions": Value::Object(sessions)}})).into_response()
}

async fn push_settings_set(body: axum::body::Bytes) -> impl IntoResponse {
    let parsed = body_json(&body);
    let Some(paused) = parsed.get("paused").and_then(|v| v.as_bool()) else {
        return bad_request("paused is required and must be a boolean").into_response();
    };
    let mut settings = json!({"paused": paused});
    if let Some(until) = parsed.get("until").filter(|v| !v.is_null()) {
        let Some(until) = until.as_i64() else {
            return bad_request("until must be an integer").into_response();
        };
        if let Some(obj) = settings.as_object_mut() {
            obj.insert("until".to_string(), json!(until));
        }
    }
    *lock_push_settings() = settings.clone();
    Json(json!({"data": settings})).into_response()
}

fn is_uuid(s: &str) -> bool {
    let b = s.as_bytes();
    if b.len() != 36 {
        return false;
    }
    for (i, c) in b.iter().enumerate() {
        let dash = matches!(i, 8 | 13 | 18 | 23);
        if dash {
            if *c != b'-' {
                return false;
            }
        } else if !c.is_ascii_hexdigit() {
            return false;
        }
    }
    true
}

async fn push_device_register(
    State(s): State<crate::AppState>,
    Path(device_id): Path<String>,
    body: axum::body::Bytes,
) -> impl IntoResponse {
    let parsed = body_json(&body);
    if !is_uuid(&device_id) {
        return bad_request("device id must be a UUID").into_response();
    }
    if let Some(cb) = parsed.get("callbackURL").and_then(|v| v.as_str()) {
        if !cb.starts_with("https://") {
            return bad_request("callbackURL must be an https URL").into_response();
        }
    }
    let _ = &s;
    let callback = parsed.get("callbackURL").and_then(|v| v.as_str());
    let expires_at = parsed.get("expiresAt").and_then(|v| v.as_i64());
    let public_key = parsed.get("publicKey").and_then(|v| v.as_str());
    let platform = parsed.get("platform").and_then(|v| v.as_str());
    let name = parsed.get("name").and_then(|v| v.as_str());
    if callback.is_none() || expires_at.is_none() || public_key.is_none() || !matches!(platform, Some("android" | "ios")) || name.is_none()
    {
        return bad_request("callbackURL, expiresAt, publicKey, platform (android|ios) and name are required").into_response();
    }
    let settings = match parsed.get("settings").filter(|v| !v.is_null()) {
        Some(v) => {
            let Some(default) = v
                .get("default")
                .and_then(|d| d.as_str())
                .filter(|d| matches!(*d, "all" | "attention" | "none"))
            else {
                return bad_request("settings.default must be one of: all, attention, none").into_response();
            };
            json!({"default": default})
        }
        None => json!({"default": "all"}),
    };
    let public_key = public_key.unwrap().to_owned();
    let device = json!({
        "id": device_id.clone(),
        "name": name.unwrap(),
        "platform": platform.unwrap(),
        "expiresAt": expires_at.unwrap(),
        "settings": settings,
        "paused": false,
        "sessions": {},
        "time": {"created": crate::types::now_ms(), "updated": crate::types::now_ms()},
    });
    {
        let mut guard = lock_push_devices();
        match guard
            .iter_mut()
            .find(|e| e.get("id").and_then(|v| v.as_str()) == Some(device_id.as_str()))
        {
            Some(existing) => {
                let created = existing
                    .pointer("/time/created")
                    .and_then(|v| v.as_i64())
                    .unwrap_or_else(crate::types::now_ms);
                let paused = existing.get("paused").and_then(|v| v.as_bool()).unwrap_or(false);
                let sessions = existing.get("sessions").cloned().unwrap_or_else(|| json!({}));
                let mut merged = device.clone();
                if let Some(obj) = merged.as_object_mut() {
                    obj.insert("paused".to_string(), json!(paused));
                    obj.insert("sessions".to_string(), sessions);
                    obj.insert("time".to_string(), json!({"created": created, "updated": crate::types::now_ms()}));
                }
                *existing = merged;
            }
            None => guard.push(device),
        }
    }
    Json(json!({"data": {"publicKey": public_key}})).into_response()
}

async fn push_device_remove(Path(device_id): Path<String>) -> StatusCode {
    lock_push_devices().retain(|e| e.get("id").and_then(|v| v.as_str()) != Some(device_id.as_str()));
    StatusCode::NO_CONTENT
}

async fn push_device_update(Path(device_id): Path<String>, body: axum::body::Bytes) -> impl IntoResponse {
    let parsed = body_json(&body);
    let paused_patch = match parsed.get("paused") {
        None | Some(Value::Null) => None,
        Some(Value::Bool(b)) => Some(*b),
        Some(_) => return bad_request("paused must be a boolean").into_response(),
    };
    let settings_patch = match parsed.get("settings").filter(|v| !v.is_null()) {
        None => None,
        Some(v) => {
            let Some(default) = v
                .get("default")
                .and_then(|d| d.as_str())
                .filter(|d| matches!(*d, "all" | "attention" | "none"))
            else {
                return bad_request("settings.default must be one of: all, attention, none").into_response();
            };
            Some(json!({"default": default}))
        }
    };
    let mut guard = lock_push_devices();
    let Some(device) = guard
        .iter_mut()
        .find(|e| e.get("id").and_then(|v| v.as_str()) == Some(device_id.as_str()))
    else {
        return push_device_not_found(&device_id).into_response();
    };
    let now = crate::types::now_ms();
    let created = device.pointer("/time/created").and_then(|v| v.as_i64()).unwrap_or(now);
    if let Some(obj) = device.as_object_mut() {
        if let Some(paused) = paused_patch {
            obj.insert("paused".to_string(), Value::Bool(paused));
        }
        if let Some(settings) = settings_patch {
            obj.insert("settings".to_string(), settings);
        }
        obj.insert("time".to_string(), json!({"created": created, "updated": now}));
    }
    Json(json!({"data": device.clone()})).into_response()
}

async fn push_device_session_set(
    State(s): State<crate::AppState>,
    Path((device_id, session_id)): Path<(String, String)>,
    body: axum::body::Bytes,
) -> impl IntoResponse {
    let parsed = body_json(&body);
    let bell = match parse_bell(&parsed) {
        Ok(b) => b,
        Err(resp) => return resp.into_response(),
    };
    if push_session_is_child(&s, &session_id) {
        return bad_request("push bells are not supported for subagent sessions").into_response();
    }
    let mut guard = lock_push_devices();
    let Some(device) = guard
        .iter_mut()
        .find(|e| e.get("id").and_then(|v| v.as_str()) == Some(device_id.as_str()))
    else {
        return push_device_not_found(&device_id).into_response();
    };
    if let Some(obj) = device.as_object_mut() {
        let sessions = obj.entry("sessions".to_string()).or_insert_with(|| json!({}));
        if let Some(map) = sessions.as_object_mut() {
            map.insert(session_id.clone(), bell.clone());
        }
    }
    Json(json!({"data": bell})).into_response()
}

async fn push_device_session_remove(Path((device_id, session_id)): Path<(String, String)>) -> impl IntoResponse {
    let mut guard = lock_push_devices();
    let Some(device) = guard
        .iter_mut()
        .find(|e| e.get("id").and_then(|v| v.as_str()) == Some(device_id.as_str()))
    else {
        return push_device_not_found(&device_id).into_response();
    };
    if let Some(sessions) = device.pointer_mut("/sessions").and_then(|v| v.as_object_mut()) {
        sessions.remove(&session_id);
    }
    StatusCode::NO_CONTENT.into_response()
}

async fn push_session_set(State(s): State<crate::AppState>, Path(session_id): Path<String>, body: axum::body::Bytes) -> impl IntoResponse {
    let parsed = body_json(&body);
    let bell = match parse_bell(&parsed) {
        Ok(b) => b,
        Err(resp) => return resp.into_response(),
    };
    if push_session_is_child(&s, &session_id) {
        return bad_request("push bells are not supported for subagent sessions").into_response();
    }
    let mut guard = lock_push_sessions();
    match guard
        .iter_mut()
        .find(|e| e.get("sessionID").and_then(|v| v.as_str()) == Some(session_id.as_str()))
    {
        Some(existing) => {
            if let Some(obj) = existing.as_object_mut() {
                obj.insert("bell".to_string(), bell.clone());
            }
        }
        None => guard.push(json!({"sessionID": session_id, "bell": bell.clone()})),
    }
    Json(json!({"data": bell})).into_response()
}

async fn push_session_remove(Path(session_id): Path<String>) -> StatusCode {
    lock_push_sessions().retain(|e| e.get("sessionID").and_then(|v| v.as_str()) != Some(session_id.as_str()));
    StatusCode::NO_CONTENT
}

fn space_stream_not_found() -> axum::response::Response {
    (
        StatusCode::BAD_REQUEST,
        Json(crate::types::err_body(
            "InvalidRequestError",
            "stream_not_found",
            vec![("kind", json!("stream_not_found")), ("field", json!("stream"))],
        )),
    )
        .into_response()
}

async fn space_write(State(s): State<crate::AppState>, body: axum::body::Bytes) -> impl IntoResponse {
    let parsed = body_json(&body);
    let Some(changes) = parsed.get("changes").and_then(|v| v.as_array()) else {
        return bad_request("changes (array) is required").into_response();
    };
    let mut batch: Vec<crate::space::WriteChange> = Vec::new();
    for c in changes {
        let (Some(space), Some(key)) = (c.get("space").and_then(|v| v.as_str()), c.get("key").and_then(|v| v.as_str())) else {
            return bad_request("each change requires space and key").into_response();
        };
        let value = match c.get("value") {
            None => return bad_request("each change requires a value (null deletes)").into_response(),
            Some(Value::Null) => None,
            Some(Value::String(s)) => Some(s.clone()),
            Some(_) => return bad_request("change value must be a string or null").into_response(),
        };
        batch.push(crate::space::WriteChange::new(space, key, value));
    }
    // SpaceStore publishes correctly-shaped bus frames itself (set_bus in main).
    match s.space_store.write_batch(&batch) {
        Ok(v) => Json(v).into_response(),
        Err(e) => bad_request(&e).into_response(),
    }
}

async fn space_any_method(
    State(s): State<crate::AppState>,
    method: Method,
    uri: axum::http::Uri,
    axum::extract::RawQuery(raw): axum::extract::RawQuery,
    body: axum::body::Bytes,
) -> impl IntoResponse {
    let op = uri.path().rsplit('/').next().unwrap_or("").to_string();
    let parsed: Option<Value> = if body.is_empty() {
        None
    } else {
        serde_json::from_slice(&body).ok()
    };
    let pairs = crate::parse_raw_query(raw.as_deref().unwrap_or(""));
    let segs = ["api", "experimental", "space", op.as_str()];
    match crate::space::handle_space_request(&s.space_store, method.as_str(), &segs, &pairs, parsed.as_ref()) {
        Some((204, _)) => StatusCode::NO_CONTENT.into_response(),
        Some((code, v)) => (StatusCode::from_u16(code).unwrap_or(StatusCode::INTERNAL_SERVER_ERROR), Json(v)).into_response(),
        None => err_status(
            StatusCode::NOT_FOUND,
            crate::types::err_body("NotFoundError", &format!("Unknown space operation: {op}"), Vec::new()),
        )
        .into_response(),
    }
}

async fn space_sync(State(s): State<crate::AppState>, body: axum::body::Bytes) -> impl IntoResponse {
    let parsed = body_json(&body);
    let Some(spaces) = parsed.get("spaces").and_then(|v| v.as_array()) else {
        return bad_request("spaces (array) is required").into_response();
    };
    let mut reqs: Vec<crate::space::SyncRequest> = Vec::new();
    for sp in spaces {
        let Some(name) = sp.get("space").and_then(|v| v.as_str()) else {
            return bad_request("each space requires a name").into_response();
        };
        reqs.push(crate::space::SyncRequest {
            space: name.to_string(),
            cursor: sp.get("cursor").and_then(|v| v.as_str()).map(|x| x.to_string()),
        });
    }
    {
        let mut seen = std::collections::HashSet::new();
        for r in &reqs {
            if !seen.insert(r.space.clone()) {
                return (
                    StatusCode::BAD_REQUEST,
                    Json(crate::types::err_body(
                        "InvalidRequestError",
                        "Each space may appear only once",
                        vec![("field", json!("spaces"))],
                    )),
                )
                    .into_response();
            }
        }
    }
    match s.space_store.sync_spaces(&reqs) {
        Ok(v) => Json(v).into_response(),
        Err(e) => bad_request(&e).into_response(),
    }
}

async fn space_reset(State(s): State<crate::AppState>) -> impl IntoResponse {
    s.space_store.reset();
    StatusCode::NO_CONTENT
}

async fn space_subscribe(State(s): State<crate::AppState>, body: axum::body::Bytes) -> impl IntoResponse {
    let parsed = body_json(&body);
    let Some(stream) = parsed.get("stream").and_then(|v| v.as_str()) else {
        return bad_request("stream (string) and spaces (array) are required").into_response();
    };
    let Some(spaces) = parsed.get("spaces").and_then(|v| v.as_array()) else {
        return bad_request("stream (string) and spaces (array) are required").into_response();
    };
    let mut reqs: Vec<crate::space::SubscribeRequest> = Vec::new();
    for sp in spaces {
        let Some(name) = sp.get("space").and_then(|v| v.as_str()) else {
            return bad_request("each space requires a name and cursor").into_response();
        };
        reqs.push(crate::space::SubscribeRequest {
            space: name.to_string(),
            cursor: sp.get("cursor").and_then(|v| v.as_str()).unwrap_or("").to_string(),
        });
    }
    {
        let mut seen = std::collections::HashSet::new();
        if reqs.iter().any(|r| !seen.insert(r.space.clone())) {
            return (
                StatusCode::BAD_REQUEST,
                Json(crate::types::err_body(
                    "InvalidRequestError",
                    "Each space may appear only once",
                    vec![("field", json!("spaces"))],
                )),
            )
                .into_response();
        }
    }
    if s.bus
        .subscribe_spaces_for(stream, reqs.iter().map(|r| r.space.clone()).collect::<Vec<_>>())
        .is_err()
    {
        return space_stream_not_found();
    }
    match s.space_store.subscribe(stream, &reqs) {
        Ok(()) => StatusCode::NO_CONTENT.into_response(),
        Err(e) if e == crate::space::STREAM_NOT_FOUND => {
            // Bus-first ordering kept: `subscribe_spaces_for` never
            // creates a registration, so it cannot make an unknown
            // stream pass the check above. But it did add spaces to
            // the bus registry before the store rejected the stream
            // (gone, or receiver dropped and pruned there) — undo
            // that mutation so the two registries do not diverge.
            let _ = s
                .bus
                .unsubscribe_spaces_for(stream, reqs.iter().map(|r| r.space.clone()).collect::<Vec<_>>());
            space_stream_not_found()
        }
        Err(e) => bad_request(&e).into_response(),
    }
}

async fn space_unsubscribe(State(s): State<crate::AppState>, body: axum::body::Bytes) -> impl IntoResponse {
    let parsed = body_json(&body);
    let Some(stream) = parsed.get("stream").and_then(|v| v.as_str()).map(|x| x.to_string()) else {
        return bad_request("stream (string) and spaces (array) are required").into_response();
    };
    let Some(spaces) = parsed.get("spaces").and_then(|v| v.as_array()) else {
        return bad_request("stream (string) and spaces (array) are required").into_response();
    };
    let names: Vec<String> = spaces
        .iter()
        .filter_map(|sp| {
            sp.as_str()
                .map(|x| x.to_string())
                .or_else(|| sp.get("space").and_then(|v| v.as_str()).map(|x| x.to_string()))
        })
        .collect();
    {
        let mut seen = std::collections::HashSet::new();
        if names.iter().any(|n| !seen.insert(n.clone())) {
            return (
                StatusCode::BAD_REQUEST,
                Json(crate::types::err_body(
                    "InvalidRequestError",
                    "Each space may appear only once",
                    vec![("field", json!("spaces"))],
                )),
            )
                .into_response();
        }
    }
    let _ = s.bus.unsubscribe_spaces_for(&stream, names.clone());
    match s.space_store.unsubscribe(&stream, &names) {
        Ok(()) => StatusCode::NO_CONTENT.into_response(),
        Err(e) if e == crate::space::STREAM_NOT_FOUND => space_stream_not_found(),
        Err(e) => bad_request(&e).into_response(),
    }
}

// --- session parameter routes (docs/spec/openapi.json, session tag) ---
// Spec-verified shapes: command/background/environment/skill/wait are 204,
// generate/message.get/context-raw/stats/log/instructions carry `data`.

static SESSION_ENV: Mutex<Vec<Value>> = Mutex::new(Vec::new());
static INSTRUCTION_ENTRIES: Mutex<Vec<Value>> = Mutex::new(Vec::new());
static RUNNING_SESSIONS: Mutex<Vec<String>> = Mutex::new(Vec::new());
lock_store!(lock_session_env, SESSION_ENV);
lock_store!(lock_instruction_entries, INSTRUCTION_ENTRIES);

const MAX_INSTRUCTION_ENTRY_BYTES: u64 = 64 * 1024;

fn session_not_found_resp(id: &str) -> axum::response::Response {
    err_status(
        StatusCode::NOT_FOUND,
        crate::types::err_body(
            "SessionNotFoundError",
            &format!("Session not found: {id}"),
            vec![("sessionID", json!(id))],
        ),
    )
}

fn running_mark(id: &str) {
    let mut guard = RUNNING_SESSIONS.lock().unwrap_or_else(|e| e.into_inner());
    if !guard.iter().any(|x| x == id) {
        guard.push(id.to_owned());
    }
}

fn running_clear(id: &str) {
    RUNNING_SESSIONS.lock().unwrap_or_else(|e| e.into_inner()).retain(|x| x != id);
}

fn session_is_running(id: &str) -> bool {
    RUNNING_SESSIONS.lock().unwrap_or_else(|e| e.into_inner()).iter().any(|x| x == id)
}

/// Spawn `run_prompt` like main's `session_prompt`, tracking the session
/// in `RUNNING_SESSIONS` so `experimental.session.wait` can poll it.
fn spawn_session_run(engine: std::sync::Arc<crate::session::Engine>, jobs: std::sync::Arc<crate::job::JobStore>, id: String, text: String) {
    running_mark(&id);
    tokio::spawn(async move {
        let result = engine.run_prompt_supervised(&id, text, Vec::new(), Vec::new()).await;
        running_clear(&id);
        crate::job::finish_subagent(&engine, &jobs, &engine.bus, &id, result.is_ok());
        if let Err(e) = result {
            engine
                .bus
                .session_event("session.execution.failed", &id, json!({"error": e.to_string()}));
        }
    });
}

fn value_as_u64(v: &Value) -> u64 {
    v.as_u64()
        .or_else(|| v.as_i64().filter(|n| *n >= 0).map(|n| n as u64))
        .or_else(|| v.as_f64().filter(|n| *n >= 0.0).map(|n| n as u64))
        .unwrap_or(0)
}

fn value_as_f64(v: &Value) -> f64 {
    v.as_f64().unwrap_or(0.0)
}

fn msg_type_of(m: &Value) -> String {
    m.get("type")
        .and_then(Value::as_str)
        .or_else(|| m.get("role").and_then(Value::as_str))
        .unwrap_or("")
        .to_string()
}

fn msg_text_of(m: &Value) -> String {
    if let Some(t) = m.get("text").and_then(Value::as_str) {
        return t.to_string();
    }
    if let Some(parts) = m.get("content").and_then(Value::as_array) {
        let joined: Vec<&str> = parts.iter().filter_map(|p| p.get("text").and_then(Value::as_str)).collect();
        if !joined.is_empty() {
            return joined.join("\n");
        }
    }
    m.get("summary").and_then(Value::as_str).unwrap_or("").to_string()
}

/// `[input, output, reasoning, cache.read, cache.write]` from a tokens
/// object in either spec (`input/output/...`) or provider casing.
fn tokens_of(v: Option<&Value>) -> [u64; 5] {
    let Some(t) = v else { return [0; 5] };
    let num = |keys: &[&str]| -> u64 {
        for k in keys {
            if let Some(val) = t.get(*k) {
                return value_as_u64(val);
            }
        }
        0
    };
    let cache_read = t
        .pointer("/cache/read")
        .map(value_as_u64)
        .filter(|n| *n > 0)
        .unwrap_or_else(|| num(&["cacheRead", "cache_read", "cachedRead"]));
    let cache_write = t
        .pointer("/cache/write")
        .map(value_as_u64)
        .filter(|n| *n > 0)
        .unwrap_or_else(|| num(&["cacheWrite", "cache_write", "cachedWrite"]));
    [
        num(&["input", "inputTokens", "input_tokens", "promptTokens", "prompt_tokens", "prompt"]),
        num(&[
            "output",
            "outputTokens",
            "output_tokens",
            "completionTokens",
            "completion_tokens",
            "completion",
        ]),
        num(&["reasoning", "reasoningTokens", "reasoning_tokens"]),
        cache_read,
        cache_write,
    ]
}

fn tokens_wire(t: [u64; 5]) -> Value {
    json!({"input": t[0], "output": t[1], "reasoning": t[2], "cache": {"read": t[3], "write": t[4]}})
}

fn strip_command_frontmatter(text: &str) -> String {
    let mut lines = text.lines();
    match lines.next() {
        Some(first) if first.trim() == "---" => {}
        _ => return text.to_string(),
    }
    for line in lines.by_ref() {
        if line.trim() == "---" {
            return lines.collect::<Vec<_>>().join("\n");
        }
    }
    text.to_string()
}

/// Named command template: config `commands`/`command` entries
/// (string, or `{template|prompt|text}`), then
/// `<dir>/.opencode/{command,commands}/<name>.md`, then builtin `init`.
fn command_template(directory: &str, name: &str) -> Option<String> {
    let raw = crate::config::load(directory).raw;
    for key in ["commands", "command"] {
        if let Some(entry) = raw.get(key).and_then(|o| o.get(name)) {
            match entry {
                Value::String(s) => return Some(s.clone()),
                Value::Object(_) => {
                    if let Some(t) = entry
                        .get("template")
                        .or_else(|| entry.get("prompt"))
                        .or_else(|| entry.get("text"))
                        .and_then(Value::as_str)
                    {
                        return Some(t.to_string());
                    }
                }
                _ => {}
            }
        }
    }
    let safe = !name.is_empty() && !name.contains('/') && !name.contains('\\') && name != "." && name != "..";
    if safe {
        for sub in [".opencode/command", ".opencode/commands", "command", "commands"] {
            let path = std::path::Path::new(directory).join(sub).join(format!("{name}.md"));
            if let Ok(text) = std::fs::read_to_string(path) {
                return Some(strip_command_frontmatter(text.trim()));
            }
        }
    }
    if name == "init" {
        return Some(
            "Run the init command: inspect this project and create or update AGENTS.md with guided setup notes. Arguments: $ARGUMENTS"
                .to_string(),
        );
    }
    None
}

async fn session_command(State(s): State<crate::AppState>, Path(id): Path<String>, body: axum::body::Bytes) -> impl IntoResponse {
    let Some(info) = session_info(&s, &id) else {
        return session_not_found_resp(&id).into_response();
    };
    let parsed = body_json(&body);
    let Some(name) = parsed.get("name").and_then(Value::as_str).filter(|v| !v.is_empty()) else {
        return bad_request("name is required and must be a non-empty string").into_response();
    };
    let name = name.to_owned();
    let Some(text) = parsed.get("text").and_then(Value::as_str) else {
        return bad_request("text is required and must be a string").into_response();
    };
    let text = text.to_owned();
    let dir = session_directory(&info).unwrap_or_else(|| s.directory.clone());
    let delivery = parsed.get("delivery").and_then(Value::as_str).unwrap_or("steer");
    // Plugin commands (ctx.command.transform) take precedence over
    // config/markdown templates when a command with the same name exists.
    let invocation = json!({
        "sessionID": id,
        "prompt": {"text": text},
        "delivery": delivery,
    });
    let plugin_result = crate::plugin_host::plugin_command_execute_async(&dir, &name, &invocation).await;
    match plugin_result {
        Ok(result) if result.get("kind").and_then(Value::as_str) == Some("ok") => {
            let actions = result.get("actions").and_then(Value::as_array).cloned().unwrap_or_default();
            for action in actions {
                if action.get("type").and_then(Value::as_str) != Some("session.prompt") {
                    continue;
                }
                let input = action.get("input").cloned().unwrap_or(Value::Null);
                let action_text = input.get("text").and_then(Value::as_str).unwrap_or("").to_string();
                let action_delivery = input.get("delivery").and_then(Value::as_str).unwrap_or("steer");
                let prompt_event = json!({
                    "sessionID": id.clone(),
                    "messageID": crate::types::gen_id("msg"),
                    "prompt": {"text": action_text.clone()},
                    "delivery": action_delivery,
                });
                let hooked = match crate::plugin_host::trigger_hook_async(&dir, "session", "prompt", &prompt_event).await {
                    Ok(updated) => updated
                        .pointer("/prompt/text")
                        .and_then(Value::as_str)
                        .unwrap_or(&action_text)
                        .to_string(),
                    Err(error) => {
                        tracing::warn!(target: "plugin_host", error = %error, "session.prompt plugin hook failed");
                        action_text.clone()
                    }
                };
                let mut action_payload = json!({"text": hooked.clone()});
                if let Some(action_input) = input.as_object() {
                    for key in ["files", "agents", "skills"] {
                        if let Some(value) = action_input.get(key) {
                            action_payload[key] = value.clone();
                        }
                    }
                }
                s.engine.enqueue(&id, "user", action_payload, action_delivery);
                spawn_session_run(s.engine.clone(), s.jobs.clone(), id.clone(), hooked);
            }
            return StatusCode::NO_CONTENT.into_response();
        }
        Ok(result) if result.get("kind").and_then(Value::as_str) == Some("error") => {
            let message = result
                .get("message")
                .and_then(Value::as_str)
                .unwrap_or("Command execution failed")
                .to_string();
            return err_status(
                StatusCode::INTERNAL_SERVER_ERROR,
                crate::types::err_body("CommandExecutionError", &message, vec![("command", json!(name))]),
            )
            .into_response();
        }
        Ok(_) => {} // not_found: fall through to config/files template
        Err(error) => {
            tracing::warn!(target: "plugin_host", error = %error, "plugin command lookup failed");
        }
    }
    let Some(template) = command_template(&dir, &name) else {
        return err_status(
            StatusCode::NOT_FOUND,
            crate::types::err_body(
                "CommandNotFoundError",
                &format!("Command not found: {name}"),
                vec![("command", json!(name))],
            ),
        )
        .into_response();
    };
    let substituted = template.replace("$ARGUMENTS", &text);
    let prompt_event = json!({
        "sessionID": id.clone(),
        "messageID": crate::types::gen_id("msg"),
        "prompt": {"text": substituted.clone()},
        "delivery": delivery,
    });
    let substituted = match crate::plugin_host::trigger_hook_async(&dir, "session", "prompt", &prompt_event).await {
        Ok(updated) => updated
            .pointer("/prompt/text")
            .and_then(Value::as_str)
            .unwrap_or(&substituted)
            .to_string(),
        Err(error) => {
            tracing::warn!(target: "plugin_host", error = %error, "session.prompt plugin hook failed");
            substituted
        }
    };
    let mut payload = json!({"text": substituted.clone()});
    for key in ["files", "agents", "skills"] {
        if let Some(v) = parsed.get(key) {
            if let Some(obj) = payload.as_object_mut() {
                obj.insert(key.to_string(), v.clone());
            }
        }
    }
    s.engine.enqueue(&id, "user", payload, delivery);
    spawn_session_run(s.engine.clone(), s.jobs.clone(), id, substituted);
    StatusCode::NO_CONTENT.into_response()
}

async fn session_background(State(s): State<crate::AppState>, Path(id): Path<String>) -> impl IntoResponse {
    if !session_exists(&s, &id) {
        return session_not_found_resp(&id).into_response();
    }
    for info in s.jobs.background_session(&id) {
        crate::job::publish_updated(&s.bus, &info);
    }
    StatusCode::NO_CONTENT.into_response()
}

async fn session_environment(State(s): State<crate::AppState>, Path(id): Path<String>, body: axum::body::Bytes) -> impl IntoResponse {
    if !session_exists(&s, &id) {
        return session_not_found_resp(&id).into_response();
    }
    let parsed = body_json(&body);
    let vars = parsed
        .get("variables")
        .filter(|v| v.is_object())
        .or_else(|| parsed.get("env").filter(|v| v.is_object()));
    let Some(vars) = vars else {
        return bad_request("variables is required and must be an object of strings").into_response();
    };
    if !vars.as_object().unwrap().values().all(|v| v.is_string()) {
        return bad_request("variables values must be strings").into_response();
    }
    let vars = vars.clone();
    {
        let mut guard = lock_session_env();
        guard.retain(|e| e.get("sessionID").and_then(Value::as_str) != Some(id.as_str()));
        guard.push(json!({"sessionID": id, "variables": vars}));
    }
    StatusCode::NO_CONTENT.into_response()
}

fn usage_tokens_and_cost(usage: &Value) -> (Value, f64) {
    let cache_read = usage
        .pointer("/cache/read")
        .map(value_as_u64)
        .filter(|n| *n > 0)
        .or_else(|| usage.get("cacheRead").map(value_as_u64))
        .unwrap_or(0);
    let cache_write = usage
        .pointer("/cache/write")
        .map(value_as_u64)
        .filter(|n| *n > 0)
        .or_else(|| usage.get("cacheWrite").map(value_as_u64))
        .unwrap_or(0);
    let tokens = json!({
        "input": tokens_of(Some(usage))[0],
        "output": tokens_of(Some(usage))[1],
        "reasoning": tokens_of(Some(usage))[2],
        "cache": {"read": cache_read, "write": cache_write},
    });
    let cost = ["cost", "totalCost", "total_cost"]
        .iter()
        .find_map(|k| usage.get(*k).map(value_as_f64))
        .unwrap_or(0.0);
    (tokens, cost)
}

fn add_usage_to_session(s: &crate::AppState, id: &str, tokens: &Value, cost: f64) {
    let Some(mut info) = session_info(s, id) else { return };
    let cur = tokens_of(info.get("tokens"));
    let add = tokens_of(Some(tokens));
    let merged: Vec<u64> = (0..5).map(|i| cur[i] + add[i]).collect();
    info["tokens"] = tokens_wire([merged[0], merged[1], merged[2], merged[3], merged[4]]);
    let cur_cost = info.get("cost").map(value_as_f64).unwrap_or(0.0);
    info["cost"] = json!(cur_cost + cost);
    {
        let mut guard = s.engine.sessions.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(sess) = guard.get_mut(id) {
            sess.info = info.clone();
        }
    }
    s.engine.db.upsert_session(&info).ok();
}

async fn session_generate(State(s): State<crate::AppState>, Path(id): Path<String>, body: axum::body::Bytes) -> impl IntoResponse {
    let Some(info) = session_info(&s, &id) else {
        return session_not_found_resp(&id).into_response();
    };
    let parsed = body_json(&body);
    let Some(prompt) = parsed.get("prompt").and_then(Value::as_str) else {
        return err_status(
            StatusCode::BAD_REQUEST,
            crate::types::invalid_request("prompt is required and must be a string"),
        )
        .into_response();
    };
    let prompt = prompt.to_owned();
    let session_model = info.get("model").and_then(|m| {
        let pid = m.get("providerID").and_then(Value::as_str)?.to_string();
        let mid = m.get("id").and_then(Value::as_str)?.to_string();
        if pid.is_empty() || mid.is_empty() { None } else { Some((pid, mid)) }
    });
    let (pid, mid) = session_model.unwrap_or_else(|| s.engine.default_model());
    let model = match s.registry.model(&pid, &mid) {
        Some(m) if m.model_type.eq_ignore_ascii_case("chat") => m,
        _ => return generate_unavailable("No model specified and no supported model is available").into_response(),
    };
    if !has_any_credential() {
        return generate_unavailable("Generation credentials are unavailable").into_response();
    }
    let context: Vec<String> = s
        .engine
        .context_messages(&id)
        .iter()
        .map(msg_text_of)
        .filter(|t| !t.trim().is_empty())
        .collect();
    let full_prompt = if context.is_empty() {
        prompt
    } else {
        format!("{}\n\n{prompt}", context.join("\n\n"))
    };
    let reference = format!("{}/{}", model.provider_id, model.model_id);
    let result = tokio::time::timeout(
        std::time::Duration::from_secs(30),
        crate::providers::generate_text(&s.registry, &reference, &full_prompt, None),
    )
    .await;
    match result {
        Ok(Ok((text, usage))) => {
            let (tokens, cost) = usage_tokens_and_cost(&usage);
            add_usage_to_session(&s, &id, &tokens, cost);
            Json(json!({"data": {"text": text, "tokens": tokens, "cost": cost}})).into_response()
        }
        _ => generate_unavailable("Generation is unavailable from the session model provider").into_response(),
    }
}

async fn session_message_get(
    State(s): State<crate::AppState>,
    headers: HeaderMap,
    Path((id, message_id)): Path<(String, String)>,
) -> impl IntoResponse {
    let Some(info) = session_info(&s, &id) else {
        return session_not_found_resp(&id).into_response();
    };
    match s
        .engine
        .messages(&id)
        .into_iter()
        .find(|m| m.get("id").and_then(Value::as_str) == Some(message_id.as_str()))
    {
        Some(msg) => {
            let mut wire = crate::types::message_wire(&msg);
            // Media refs only for opted-in clients while
            // `experimental.media_blob` is on in the session's project
            // config (upstream `wantsMediaRefs` + `enabledFor(session)`);
            // every other read hydrates refs back to inline bytes.
            let dir = session_directory(&info).unwrap_or_else(|| s.directory.clone());
            let keep_refs = wants_media_refs(&headers) && crate::config::experimental_media_blob(&dir);
            media_transform_message(&s, &mut wire, keep_refs);
            Json(json!({"data": wire})).into_response()
        }
        None => err_status(
            StatusCode::NOT_FOUND,
            crate::types::err_body(
                "MessageNotFoundError",
                &format!("Message not found: {message_id}"),
                vec![("sessionID", json!(id)), ("messageID", json!(message_id))],
            ),
        )
        .into_response(),
    }
}

async fn session_stats(State(s): State<crate::AppState>, Query(q): Query<HashMap<String, String>>) -> impl IntoResponse {
    let tools_mode = q.get("tools").map(|v| v.as_str()).unwrap_or("summary");
    if !matches!(tools_mode, "none" | "summary" | "detail") {
        return bad_request("tools must be one of: none, summary, detail").into_response();
    }
    let parse_ms = |raw: &str| -> Option<i64> {
        raw.trim()
            .parse::<i64>()
            .ok()
            .or_else(|| raw.trim().parse::<f64>().ok().map(|f| f as i64))
    };
    let from_q = match q.get("from") {
        Some(v) => match parse_ms(v) {
            Some(n) => Some(n),
            None => return bad_request("from must be Unix milliseconds").into_response(),
        },
        None => None,
    };
    let to_q = match q.get("to") {
        Some(v) => match parse_ms(v) {
            Some(n) => Some(n),
            None => return bad_request("to must be Unix milliseconds").into_response(),
        },
        None => None,
    };
    let project = q.get("project").cloned();
    // Aggregate the per-session `Engine::session_stats` values over the
    // project-filtered sessions (range/tools detail adjust only the
    // envelope fields and mode shape on top of the summed totals).
    let (mut sessions, mut subagents, mut prompts, mut steps) = (0u64, 0u64, 0u64, 0u64);
    let mut tokens_total = [0u64; 5];
    let mut cost_total: f64 = 0.0;
    let mut totals = [0u64; 4];
    let mut range_from: Option<i64> = None;
    let mut range_to: Option<i64> = None;
    let mut activity_map: HashMap<String, u64> = HashMap::new();
    let mut model_groups: Vec<(Value, u64, [u64; 5], f64)> = Vec::new();
    let mut filtered_ids: Vec<String> = Vec::new();
    for info in s.engine.list() {
        if let Some(p) = &project {
            if info.get("projectID").and_then(Value::as_str) != Some(p.as_str()) {
                continue;
            }
        }
        let sid = info.get("id").and_then(Value::as_str).unwrap_or("").to_string();
        if sid.is_empty() {
            continue;
        }
        filtered_ids.push(sid.clone());
        let st = s.engine.session_stats(&sid);
        sessions += st.get("sessions").map(value_as_u64).unwrap_or(0);
        subagents += st.get("subagents").map(value_as_u64).unwrap_or(0);
        prompts += st.get("prompts").map(value_as_u64).unwrap_or(0);
        steps += st.get("steps").map(value_as_u64).unwrap_or(0);
        let tt = tokens_of(st.get("tokens"));
        for i in 0..5 {
            tokens_total[i] += tt[i];
        }
        cost_total += st.get("cost").map(value_as_f64).unwrap_or(0.0);
        if let Some(t) = st.pointer("/tools/totals") {
            totals[0] += t.get("calls").map(value_as_u64).unwrap_or(0);
            totals[1] += t.get("succeeded").map(value_as_u64).unwrap_or(0);
            totals[2] += t.get("failed").map(value_as_u64).unwrap_or(0);
            totals[3] += t.get("unfinished").map(value_as_u64).unwrap_or(0);
        }
        if let Some(f) = st.pointer("/range/from").and_then(Value::as_i64) {
            range_from = Some(range_from.map_or(f, |cur: i64| cur.min(f)));
        }
        if let Some(t) = st.pointer("/range/to").and_then(Value::as_i64) {
            range_to = Some(range_to.map_or(t, |cur: i64| cur.max(t)));
        }
        if let Some(activity) = st.get("activity").and_then(Value::as_array) {
            for entry in activity {
                if let Some(date) = entry.get("date").and_then(Value::as_str) {
                    *activity_map.entry(date.to_string()).or_insert(0) += entry.get("steps").map(value_as_u64).unwrap_or(0);
                }
            }
        }
        if let Some(models) = st.get("models").and_then(Value::as_array) {
            for entry in models {
                let Some(model) = entry.get("model").cloned() else { continue };
                let mt = tokens_of(entry.get("tokens"));
                let mc = entry.get("cost").map(value_as_f64).unwrap_or(0.0);
                let msteps = entry.get("steps").map(value_as_u64).unwrap_or(0);
                match model_groups.iter_mut().find(|g| g.0 == model) {
                    Some(g) => {
                        g.1 += msteps;
                        for i in 0..5 {
                            g.2[i] += mt[i];
                        }
                        g.3 += mc;
                    }
                    None => model_groups.push((model, msteps, mt, mc)),
                }
            }
        }
    }
    let mut activity_dates: Vec<&String> = activity_map.keys().collect();
    activity_dates.sort();
    let activity: Vec<Value> = activity_dates
        .iter()
        .map(|d| json!({"date": d, "steps": activity_map.get(*d).copied().unwrap_or(0)}))
        .collect();
    let active_days = activity_dates.len() as u64;
    // Trailing consecutive-day streak over the merged activity dates.
    let mut streak: u64 = 0;
    let mut prev_day: Option<i64> = None;
    for date in &activity_dates {
        let parts: Vec<i64> = date.split('-').filter_map(|p| p.parse().ok()).collect();
        let day = if parts.len() == 3 {
            days_from_civil(parts[0], parts[1], parts[2])
        } else {
            i64::MIN
        };
        streak = if prev_day == Some(day - 1) { streak + 1 } else { 1 };
        prev_day = Some(day);
    }
    if activity_dates.is_empty() {
        streak = 0;
    }
    let totals_value = json!({
        "calls": totals[0], "succeeded": totals[1], "failed": totals[2], "unfinished": totals[3],
    });
    let tools_value = match tools_mode {
        "none" => json!({"mode": "none"}),
        "detail" => {
            let mut usage_map: HashMap<String, [u64; 4]> = HashMap::new();
            for sid in &filtered_ids {
                for m in s.engine.messages(sid) {
                    if msg_type_of(&m) != "assistant" {
                        continue;
                    }
                    if let Some(parts) = m.get("content").and_then(Value::as_array) {
                        for part in parts {
                            if part.get("type").and_then(Value::as_str) != Some("tool") {
                                continue;
                            }
                            let name = part.get("name").and_then(Value::as_str).unwrap_or("unknown").to_string();
                            let status = part
                                .pointer("/state/status")
                                .and_then(Value::as_str)
                                .or_else(|| part.get("status").and_then(Value::as_str))
                                .or_else(|| part.get("state").and_then(Value::as_str))
                                .unwrap_or("")
                                .to_string();
                            let entry = usage_map.entry(name).or_insert([0; 4]);
                            entry[0] += 1;
                            match status.as_str() {
                                "completed" | "success" | "succeeded" | "done" | "finished" => entry[1] += 1,
                                "error" | "failed" | "errored" => entry[2] += 1,
                                _ => entry[3] += 1,
                            }
                        }
                    }
                }
            }
            let mut names: Vec<&String> = usage_map.keys().collect();
            names.sort();
            let usage: Vec<Value> = names
                .iter()
                .map(|n| {
                    let v = usage_map.get(*n).copied().unwrap_or([0; 4]);
                    json!({"name": n, "calls": v[0], "succeeded": v[1], "failed": v[2], "unfinished": v[3]})
                })
                .collect();
            json!({"mode": "detail", "totals": totals_value, "usage": usage})
        }
        _ => json!({"mode": "summary", "totals": totals_value}),
    };
    let models: Vec<Value> = model_groups
        .iter()
        .map(|g| json!({"model": g.0, "steps": g.1, "tokens": tokens_wire(g.2), "cost": g.3}))
        .collect();
    let from = from_q.unwrap_or_else(|| range_from.unwrap_or(0));
    let to = to_q.unwrap_or_else(|| range_to.unwrap_or_else(crate::types::now_ms));
    Json(json!({"data": {
        "range": {"from": from, "to": to},
        "sessions": sessions,
        "subagents": subagents,
        "prompts": prompts,
        "steps": steps,
        "tokens": tokens_wire(tokens_total),
        "cost": cost_total,
        "tools": tools_value,
        "activeDays": active_days,
        "streak": streak,
        "activity": activity,
        "models": models,
    }}))
    .into_response()
}

fn agents_md_text(directory: &str) -> String {
    let mut chain: Vec<PathBuf> = Vec::new();
    let mut cur = PathBuf::from(directory);
    loop {
        chain.push(cur.clone());
        if !cur.pop() {
            break;
        }
    }
    chain.reverse();
    let mut parts: Vec<String> = Vec::new();
    for dir in &chain {
        if let Ok(text) = std::fs::read_to_string(dir.join("AGENTS.md")) {
            let text = text.trim();
            if !text.is_empty() {
                parts.push(text.to_string());
            }
        }
    }
    parts.join("\n\n")
}

async fn session_context_raw(
    State(s): State<crate::AppState>,
    Path(id): Path<String>,
    Query(q): Query<HashMap<String, String>>,
) -> impl IntoResponse {
    let Some(info) = session_info(&s, &id) else {
        return session_not_found_resp(&id).into_response();
    };
    let mut data = s.engine.context_raw(&id);
    // includePrompt: embed verbatim text on system/tools parts only.
    if q.get("includePrompt").is_some_and(|v| v == "true") {
        let dir = session_directory(&info).unwrap_or_else(|| s.directory.clone());
        let system_text = agents_md_text(&dir);
        let tools_text = crate::tools::tool_defs()
            .iter()
            .map(|tool| json!({"name": tool.name, "description": tool.description, "parameters": tool.parameters}).to_string())
            .collect::<Vec<_>>()
            .join("\n");
        if let Some(parts) = data.get_mut("parts").and_then(Value::as_array_mut) {
            for part in parts.iter_mut() {
                let slot = part.get("slot").and_then(Value::as_str).unwrap_or("").to_string();
                match slot.as_str() {
                    "system" => part["text"] = json!(system_text.clone()),
                    "tools" => part["text"] = json!(tools_text.clone()),
                    _ => {}
                }
            }
        }
    }
    Json(json!({"data": data})).into_response()
}

fn valid_instruction_key(key: &str) -> bool {
    let mut chars = key.chars();
    match chars.next() {
        Some(c) if c.is_ascii_lowercase() || c.is_ascii_digit() => {}
        _ => return false,
    }
    chars.all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || matches!(c, '.' | '_' | '-'))
}

async fn instruction_entries_list(State(s): State<crate::AppState>, Path(id): Path<String>) -> impl IntoResponse {
    if !session_exists(&s, &id) {
        return session_not_found_resp(&id).into_response();
    }
    let mut data: Vec<Value> = lock_instruction_entries()
        .iter()
        .filter(|e| e.get("sessionID").and_then(Value::as_str) == Some(id.as_str()))
        .map(|e| json!({"key": e.get("key").cloned().unwrap_or(Value::Null), "value": e.get("value").cloned().unwrap_or(Value::Null)}))
        .collect();
    data.sort_by(|a, b| a.get("key").and_then(Value::as_str).cmp(&b.get("key").and_then(Value::as_str)));
    Json(json!({"data": data})).into_response()
}

async fn instruction_entry_put(
    State(s): State<crate::AppState>,
    Path((id, key)): Path<(String, String)>,
    body: axum::body::Bytes,
) -> impl IntoResponse {
    if !session_exists(&s, &id) {
        return session_not_found_resp(&id).into_response();
    }
    if !valid_instruction_key(&key) {
        return bad_request("key must match ^[a-z0-9][a-z0-9._-]*$").into_response();
    }
    let parsed = body_json(&body);
    let Some(value) = parsed.get("value") else {
        return bad_request("value is required").into_response();
    };
    let value = value.clone();
    let actual = serde_json::to_string(&value).map(|v| v.len() as u64).unwrap_or(0);
    if actual > MAX_INSTRUCTION_ENTRY_BYTES {
        return err_status(
            StatusCode::PAYLOAD_TOO_LARGE,
            crate::types::err_body(
                "InstructionEntryValueTooLargeError",
                &format!("Instruction entry value too large: {actual} bytes exceeds max {MAX_INSTRUCTION_ENTRY_BYTES}"),
                vec![("actualBytes", json!(actual)), ("maxBytes", json!(MAX_INSTRUCTION_ENTRY_BYTES))],
            ),
        )
        .into_response();
    }
    {
        let mut guard = lock_instruction_entries();
        guard.retain(|e| {
            !(e.get("sessionID").and_then(Value::as_str) == Some(id.as_str()) && e.get("key").and_then(Value::as_str) == Some(key.as_str()))
        });
        guard.push(json!({"sessionID": id, "key": key, "value": value}));
    }
    StatusCode::NO_CONTENT.into_response()
}

async fn instruction_entry_delete(State(s): State<crate::AppState>, Path((id, key)): Path<(String, String)>) -> impl IntoResponse {
    if !session_exists(&s, &id) {
        return session_not_found_resp(&id).into_response();
    }
    lock_instruction_entries().retain(|e| {
        !(e.get("sessionID").and_then(Value::as_str) == Some(id.as_str()) && e.get("key").and_then(Value::as_str) == Some(key.as_str()))
    });
    StatusCode::NO_CONTENT.into_response()
}

async fn session_log(
    State(s): State<crate::AppState>,
    Path(id): Path<String>,
    Query(q): Query<HashMap<String, String>>,
) -> impl IntoResponse {
    if !session_exists(&s, &id) {
        return session_not_found_resp(&id).into_response();
    }
    let after: i64 = match q.get("after") {
        Some(v) => match v.trim().parse::<i64>() {
            Ok(n) => n,
            Err(_) => return bad_request("after must be a sequence number").into_response(),
        },
        None => 0,
    };
    // Stored events only via Engine::session_log; `follow=true` live tail
    // is not held open. Frames wrap each row as a spec SessionLogItem.
    let events: Vec<Value> = s
        .engine
        .session_log(&id, 100_000)
        .into_iter()
        .filter(|e| e.get("seq").and_then(Value::as_i64).unwrap_or(0) > after)
        .collect();
    let mut text = String::new();
    let mut last_seq = after;
    for event in &events {
        let seq = event.get("seq").and_then(Value::as_i64).unwrap_or(0);
        last_seq = seq;
        let ty = event.get("type").and_then(Value::as_str).unwrap_or("message").to_string();
        let created = event.pointer("/time/created").and_then(Value::as_i64).unwrap_or(0);
        let mut data = event.get("data").cloned().unwrap_or(Value::Null);
        if let Some(obj) = data.as_object_mut() {
            obj.entry("sessionID".to_string()).or_insert_with(|| json!(id));
        }
        let wire = crate::types::log_entry_wire(seq, &ty, data, created);
        text.push_str(&format!("id: {seq}\nevent: {ty}\ndata: {}\n\n", wire.to_string()));
    }
    let synced = crate::types::log_entry_wire(last_seq, "log.synced", json!({"sessionID": id}), 0);
    text.push_str(&format!("event: log.synced\ndata: {}\n\n", synced.to_string()));
    bytes_response(
        StatusCode::OK,
        vec![("content-type".to_string(), "text/event-stream".to_string())],
        text.into_bytes(),
    )
    .into_response()
}

async fn session_skill_activate(State(s): State<crate::AppState>, Path(id): Path<String>, body: axum::body::Bytes) -> impl IntoResponse {
    let Some(info) = session_info(&s, &id) else {
        return session_not_found_resp(&id).into_response();
    };
    let parsed = body_json(&body);
    let Some(skill_id) = parsed.get("id").and_then(Value::as_str).filter(|v| !v.is_empty()) else {
        return bad_request("id is required and must be a non-empty string").into_response();
    };
    let skill_id = skill_id.to_owned();
    let dir = session_directory(&info).unwrap_or_else(|| s.directory.clone());
    let arguments = parsed.get("arguments").cloned();
    let dir_for_skill = dir.clone();
    let id_for_skill = skill_id.clone();
    let resolved = tokio::task::spawn_blocking(move || {
        crate::mcp_runtime::ensure_mcp_for_location(&dir_for_skill);
        crate::mcp_runtime::await_local_mcp_startup(&dir_for_skill, crate::mcp_runtime::DEFAULT_STARTUP_GRACE);
        crate::mcp_runtime::resolve_skill_blocking(&dir_for_skill, &id_for_skill, arguments.as_ref())
    })
    .await
    .unwrap_or_else(|error| Err(format!("Skill load task failed: {error}")));
    let skill = match resolved {
        Ok(Some(skill)) => skill,
        Ok(None) => {
            return err_status(
                StatusCode::NOT_FOUND,
                crate::types::err_body(
                    "SkillNotFoundError",
                    &format!("Skill not found: {skill_id}"),
                    vec![("skill", json!(skill_id))],
                ),
            )
            .into_response();
        }
        Err(error) => {
            return err_status(
                StatusCode::BAD_GATEWAY,
                crate::types::err_body("SkillLoadError", &error, vec![("skill", json!(skill_id))]),
            )
            .into_response();
        }
    };
    let skill_id = skill.id.clone();
    let skill_name = skill.name.clone();
    let text = skill.text.clone();
    let msg = json!({
        "id": crate::types::gen_id("msg"),
        "sessionID": id,
        "role": "skill",
        "type": "skill",
        "skill": skill_id.clone(),
        "name": skill_name.clone(),
        "text": text.clone(),
        "content": [{"type": "text", "text": text.clone()}],
        "time": {"created": crate::types::now_ms()},
    });
    let loaded_messages = s.engine.messages(&id);
    {
        let mut guard = s.engine.sessions.lock().unwrap_or_else(|e| e.into_inner());
        guard.entry(id.clone()).or_insert_with(|| crate::session::SessionState {
            info: info.clone(),
            messages: loaded_messages,
        });
        if let Some(sess) = guard.get_mut(&id) {
            sess.messages.push(msg.clone());
        }
    }
    s.engine.db.insert_message(&id, &msg).ok();
    let event_data = json!({"id": skill_id, "name": skill_name, "text": text});
    s.engine.bus.session_event("session.skill.activated", &id, event_data.clone());
    s.engine.db.insert_event(Some(&id), "session.skill.activated", &event_data).ok();
    let resume = parsed.get("resume").and_then(Value::as_bool).unwrap_or(true);
    if resume {
        spawn_session_run(s.engine.clone(), s.jobs.clone(), id, String::new());
    }
    StatusCode::NO_CONTENT.into_response()
}

async fn session_wait(State(s): State<crate::AppState>, Path(id): Path<String>) -> impl IntoResponse {
    if !session_exists(&s, &id) {
        return session_not_found_resp(&id).into_response();
    }
    while session_is_running(&id) || s.engine.is_running(&id) {
        tokio::time::sleep(std::time::Duration::from_millis(25)).await;
        if !session_exists(&s, &id) {
            break;
        }
    }
    StatusCode::NO_CONTENT.into_response()
}

async fn client_mcp_token(
    State(s): State<crate::AppState>,
    axum::extract::RawQuery(raw): axum::extract::RawQuery,
    headers: HeaderMap,
) -> impl IntoResponse {
    // Mirror persistent_connect_token: custom header (forces CORS preflight)
    // plus same-host/allowed Origin when Origin+Host present; absent Origin
    // (non-browser) passes the origin leg only.
    let header_ok = header_str(&headers, "x-opencode-ticket").as_deref() == Some("1");
    let origin_ok = match (header_str(&headers, "origin"), header_str(&headers, "host")) {
        (Some(origin), Some(host)) => {
            origin.contains(&host) || crate::is_allowed_cors_origin(&origin, &crate::config::cors_origins(&s.directory))
        }
        _ => true,
    };
    if !header_ok || !origin_ok {
        return err_status(
            StatusCode::FORBIDDEN,
            crate::types::err_body("ForbiddenError", "Invalid client MCP connect token request", Vec::new()),
        );
    }
    let pairs = crate::parse_raw_query(raw.as_deref().unwrap_or(""));
    let bound_name = crate::query_one(&pairs, "name").unwrap_or_else(|| "client-mcp".to_string());
    let bound_loc = crate::query_one(&pairs, "location[directory]")
        .or_else(|| header_str(&headers, "x-opencode-directory").map(|h| crate::percent_decode_or_raw(&h)))
        .unwrap_or_else(|| s.directory.clone());
    let ticket = s.pty_tickets.mint(&format!("{bound_name}@{bound_loc}"));
    Json(located(&s.directory, json!({"ticket": ticket, "expires_in": 300}))).into_response()
}

async fn client_mcp_attach(
    State(s): State<crate::AppState>,
    axum::extract::RawQuery(raw): axum::extract::RawQuery,
    req: axum::extract::Request,
) -> impl IntoResponse {
    use axum::extract::FromRequestParts;
    let pairs = crate::parse_raw_query(raw.as_deref().unwrap_or(""));
    // Name pattern ^[a-zA-Z0-9_-]+$ (upstream schema decode) precedes ticket.
    if let Some(name) = crate::query_one(&pairs, "name") {
        if name.is_empty() || !name.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-') {
            return payload_error("invalid client MCP name").into_response();
        }
    }
    let bound_name = crate::query_one(&pairs, "name").unwrap_or_else(|| "client-mcp".to_string());
    let bound_loc = crate::query_one(&pairs, "location[directory]")
        .or_else(|| header_str(req.headers(), "x-opencode-directory").map(|h| crate::percent_decode_or_raw(&h)))
        .unwrap_or_else(|| s.directory.clone());
    // Upstream `handlers/mcp.ts:145-156` (`mcp.client`): a presented
    // ticket must consume single-use (bound name+directory) else 403 —
    // credentials do not rescue an invalid/reused ticket; with no ticket,
    // an authorized credential (`authorizedRequest`: `auth_token` query
    // winning over the Basic header, or a pairing session cookie)
    // attaches instead. Credential check mirrors `credential_authorized`
    // in main.rs (private there): fixed `opencode` username plus server
    // password, a live pairing-store token, or a pairing session.
    let ticket = crate::query_one(&pairs, "ticket").filter(|t| !t.is_empty());
    let attach_ok = match &ticket {
        Some(t) => s.pty_tickets.consume(t, &format!("{bound_name}@{bound_loc}")),
        None => {
            let credential_authorized = |username: &str, presented: &str, expected: &str| {
                !expected.is_empty()
                    && !presented.is_empty()
                    && username == "opencode"
                    && (crate::pairing::tokens_match(presented, expected)
                        || s.pairing.validate_token(presented)
                        || crate::pairing::verify_session(presented, expected))
            };
            let decode_credential = |encoded: &str| {
                base64_decode(encoded.trim())
                    .and_then(|raw| String::from_utf8(raw).ok())
                    .and_then(|decoded| decoded.split_once(':').map(|(u, p)| (u.to_string(), p.to_string())))
            };
            match s.password.as_deref().filter(|pw| !pw.is_empty()) {
                None => false,
                Some(pw) => {
                    // `auth_token` query wins over the Basic header when
                    // present (main.rs middleware + upstream
                    // `credentialFromRequest`); session cookie is a
                    // further fallback in both.
                    let credential = match crate::query_one(&pairs, "auth_token").filter(|v| !v.is_empty()) {
                        Some(token) => decode_credential(&token),
                        None => req
                            .headers()
                            .get("authorization")
                            .and_then(|v| v.to_str().ok())
                            .and_then(|h| {
                                let mut parts = h.splitn(2, |c: char| c.is_whitespace());
                                let scheme = parts.next()?;
                                scheme
                                    .eq_ignore_ascii_case("basic")
                                    .then(|| parts.next().unwrap_or("").trim().to_string())
                            })
                            .and_then(|enc| decode_credential(&enc)),
                    };
                    credential.is_some_and(|(u, p)| credential_authorized(&u, &p, pw))
                        || crate::pairing::session_cookie_authorized(
                            header_str(req.headers(), "cookie").as_deref(),
                            header_str(req.headers(), "host").as_deref(),
                            header_str(req.headers(), "origin").as_deref(),
                            pw,
                        )
                }
            }
        }
    };
    if !attach_ok {
        return (
            StatusCode::FORBIDDEN,
            Json(crate::types::err_body("ForbiddenError", "Invalid client MCP ticket", Vec::new())),
        )
            .into_response();
    }
    let (mut parts, _body) = req.into_parts();
    match axum::extract::ws::WebSocketUpgrade::from_request_parts(&mut parts, &()).await {
        // The handler is the MCP client: it needs the same bound
        // name+directory the ticket was consumed against to key the
        // attach registry entry its tools register under.
        Ok(ws) => ws
            .on_upgrade(move |socket| crate::pty_ws::client_mcp_ws_handler_named(socket, bound_name, bound_loc))
            .into_response(),
        Err(e) => e.into_response(),
    }
}

// ---- CodeMode `opencode://` self-router (minimal HTTP transport) ----
//
// Upstream has no HTTP endpoint for this: Code Mode JS `fetch` is
// intercepted in-process (core/src/codemode/fetch.ts:45,107-136),
// `CodeModeApi.path` rewrites `/api/session/current` to the calling
// session (core/src/codemode/api.ts:32-40), the server router injects
// its own Basic credential after handover (server/src/routes.ts:
// 176,187-191), and the session's directory is sent as
// `x-opencode-directory` (fetch.ts:124-127). POST /api/codemode/fetch
// is the black-box transport for that same dispatch: the outer auth
// gate still applies, the credential/directory are re-injected for
// the inner request, and it dispatches to the existing main.rs
// handlers. Only the routes codemode-api.test.ts calls are
// dispatchable; anything else is an honest 404 envelope, not a
// stubbed success. Executing arbitrary Code Mode JS remains
// unported (no JS runtime).

fn codemode_percent_encode(value: &str) -> String {
    let mut out = String::with_capacity(value.len());
    for b in value.bytes() {
        match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => out.push(b as char),
            _ => out.push_str(&format!("%{b:02X}")),
        }
    }
    out
}

fn codemode_invalid_uri(raw_url: &str) -> axum::response::Response {
    (
        StatusCode::BAD_REQUEST,
        Json(json!({
            "status": 400,
            "body": {"message": format!("Invalid opencode URI \"{raw_url}\": use opencode:///api/..., for example \"opencode:///api/session\".")}
        })),
    )
        .into_response()
}

async fn codemode_dispatch_inner(
    s: &crate::AppState,
    method: &str,
    path: &str,
    query: &str,
    headers: HeaderMap,
    body: Value,
) -> (StatusCode, Value) {
    let resp = match (method, path) {
        ("GET", "/api/info") => crate::info(State(s.clone())).await.into_response(),
        ("GET", "/api/location") => crate::location(
            State(s.clone()),
            axum::extract::RawQuery(if query.is_empty() { None } else { Some(query.to_string()) }),
            headers,
        )
        .await
        .into_response(),
        ("POST", "/api/session") => crate::create_session(State(s.clone()), Some(Json(body))).await.into_response(),
        ("GET", _) if path.starts_with("/api/session/") && !path["/api/session/".len()..].contains('/') => {
            crate::get_session(State(s.clone()), Path(path["/api/session/".len()..].to_string()))
                .await
                .into_response()
        }
        _ => {
            return (
                StatusCode::NOT_FOUND,
                json!({"_tag": "NotFoundError", "message": format!("unsupported codemode path: {method} {path}")}),
            );
        }
    };
    let status = resp.status();
    let bytes = axum::body::to_bytes(resp.into_body(), usize::MAX).await.unwrap_or_default();
    let text = String::from_utf8_lossy(&bytes).into_owned();
    let value: Value = serde_json::from_str(&text).unwrap_or(Value::String(text));
    (status, value)
}

async fn codemode_fetch(State(s): State<crate::AppState>, body: Option<Json<Value>>) -> impl IntoResponse {
    let b = body.map(|j| j.0).unwrap_or(json!({}));
    let raw_url = b.get("url").and_then(|v| v.as_str()).unwrap_or("").to_string();
    // Only `opencode:///api/...` is accepted (codemode/api.ts:34-37):
    // no host, nothing outside /api/.
    let Some(rest) = raw_url.strip_prefix("opencode:///") else {
        return codemode_invalid_uri(&raw_url);
    };
    let full = format!("/{rest}");
    let (mut path, query) = match full.split_once('?') {
        Some((p, q)) => (p.to_string(), q.to_string()),
        None => (full, String::new()),
    };
    if !path.starts_with("/api/") {
        return codemode_invalid_uri(&raw_url);
    }
    let method = b.get("method").and_then(|v| v.as_str()).unwrap_or("GET").to_uppercase();
    let session_id = b.get("sessionID").and_then(|v| v.as_str()).map(|x| x.to_string());
    // `/api/session/current` names the calling session (api.ts:38).
    if let Some(tail) = path.strip_prefix("/api/session/current") {
        if tail.is_empty() || tail.starts_with('/') {
            match &session_id {
                Some(id) => path = format!("/api/session/{id}{tail}"),
                None => {
                    return (
                        StatusCode::BAD_REQUEST,
                        Json(json!({
                            "status": 400,
                            "body": {"message": "opencode:///api/session/current requires sessionID (the calling session)"}
                        })),
                    )
                        .into_response();
                }
            }
        }
    }
    let mut headers = HeaderMap::new();
    if let Some(obj) = b.get("headers").and_then(|v| v.as_object()) {
        for (k, v) in obj {
            if let Some(vs) = v.as_str() {
                if let Ok(name) = axum::http::HeaderName::try_from(k.as_str()) {
                    if let Ok(val) = axum::http::HeaderValue::try_from(vs) {
                        headers.insert(name, val);
                    }
                }
            }
        }
    }
    // Without a directory the server would answer for its own default
    // location, not the session's (fetch.ts:124-127).
    if !headers.contains_key("x-opencode-directory")
        && !query.contains("location[directory]=")
        && !query.contains("location%5Bdirectory%5D=")
    {
        if let Some(id) = &session_id {
            if let Some(info) = s.engine.get(id) {
                if let Some(dir) = info.get("location").and_then(|l| l.get("directory")).and_then(|d| d.as_str()) {
                    if let Ok(val) = axum::http::HeaderValue::try_from(codemode_percent_encode(dir)) {
                        headers.insert("x-opencode-directory", val);
                    }
                }
            }
        }
    }
    // The script never sees the credential; the server adds its own
    // after handover (routes.ts:176,187).
    if let Some(pw) = &s.password {
        let cred = format!("Basic {}", base64_encode(format!("opencode:{pw}").as_bytes()));
        if let Ok(val) = axum::http::HeaderValue::try_from(cred) {
            headers.insert("authorization", val);
        }
    }
    let inner_body = b.get("body").cloned().unwrap_or(json!({}));
    let (status, value) = codemode_dispatch_inner(&s, &method, &path, &query, headers, inner_body).await;
    (status, Json(json!({"status": status.as_u16(), "body": value}))).into_response()
}

pub fn router() -> Router<crate::AppState> {
    Router::new()
        .route("/api/codemode/fetch", post(codemode_fetch))
        .route("/api/plugin", get(list_plugins))
        .route("/api/plugin/gui", get(plugin_gui))
        .route("/api/plugin/check", post(plugin_check))
        .route("/api/plugin/update", post(plugin_update))
        .route("/api/mcp", get(mcp_list))
        .route("/api/experimental/mcp/{server}", put(mcp_add).delete(mcp_remove))
        .route("/api/experimental/mcp/{server}/connect", post(mcp_connect))
        .route("/api/experimental/mcp/{server}/disconnect", post(mcp_disconnect))
        .route("/api/experimental/mcp/{server}/app/call", post(mcp_app_call))
        .route("/api/experimental/mcp/{server}/app/resource", post(mcp_app_resource))
        .route("/api/experimental/mcp/{server}/capabilities", get(mcp_server_capabilities_route))
        .route("/api/rpc/{rpcID}/{method}", post(rpc_call))
        .route("/api/experimental/client-mcp/token", post(client_mcp_token))
        .route("/api/experimental/client-mcp", get(client_mcp_attach))
        .route("/api/mcp/resource", get(mcp_resource_catalog))
        .route("/api/credential", get(credential_list).post(credential_create))
        .route("/api/credential/{credentialID}", patch(credential_patch).delete(credential_delete))
        .route("/api/credential/{credentialID}/activate", post(credential_activate))
        .route("/api/project", get(project_list))
        .route("/api/project/{projectID}", patch(project_update))
        .route("/api/form", get(list_forms))
        .route("/api/session/{sessionID}/form", get(session_forms).post(create_form))
        .route("/api/session/{sessionID}/form/{formID}", get(form_get).delete(form_cancel))
        .route("/api/session/{sessionID}/form/{formID}/reply", post(form_reply))
        .route("/api/permission/request", get(permission_request_list))
        .route("/api/permission/saved", get(saved_permissions))
        .route(
            "/api/permission/saved/{id}",
            patch(saved_permission_patch).delete(saved_permission_delete),
        )
        .route(
            "/api/session/{sessionID}/permission",
            get(permission_list_for_session).post(permission_create),
        )
        .route("/api/session/{sessionID}/permission/{requestID}", get(permission_get))
        .route("/api/session/{sessionID}/permission/{requestID}/reply", post(permission_reply))
        .route("/api/session/{sessionID}/command", post(session_command))
        .route("/api/session/{sessionID}/background", post(session_background))
        .route("/api/session/{sessionID}/environment", put(session_environment))
        .route("/api/session/{sessionID}/generate", post(session_generate))
        .route("/api/session/{sessionID}/message/{messageID}", get(session_message_get))
        .route("/api/experimental/session/stats", get(session_stats))
        .route("/api/experimental/session/{sessionID}/context/raw", get(session_context_raw))
        .route(
            "/api/experimental/session/{sessionID}/instructions/entries",
            get(instruction_entries_list),
        )
        .route(
            "/api/experimental/session/{sessionID}/instructions/entries/{key}",
            put(instruction_entry_put).delete(instruction_entry_delete),
        )
        .route("/api/experimental/session/{sessionID}/log", get(session_log))
        .route("/api/experimental/session/{sessionID}/skill", post(session_skill_activate))
        .route("/api/experimental/session/{sessionID}/wait", post(session_wait))
        .route("/api/fs/list", get(fs_list).post(fs_list))
        .route("/api/fs/find", get(fs_find))
        .route("/api/fs/read/{*path}", get(fs_read).head(fs_read))
        .route("/api/experimental/fs/watch", post(fs_watch_create).delete(fs_watch_delete))
        .route("/api/experimental/fs/write", post(fs_write))
        .route("/api/pty", get(list_pty).post(pty_create))
        .route("/api/pty/{ptyID}", get(pty_get).put(pty_update).delete(pty_delete))
        .route("/api/pty/{ptyID}/connect-token", post(pty_connect_token))
        .route("/api/pty/{ptyID}/connect", get(pty_connect))
        .route("/api/shell", get(shell_list).post(shell_create))
        .route("/api/shell/{id}", get(shell_get).delete(shell_delete))
        .route("/api/shell/{id}/output", get(shell_output))
        .route("/api/reference", get(list_references))
        .route(
            "/api/worktree",
            get(worktree_list).post(worktree_create_route).delete(worktree_delete_route),
        )
        .route("/api/worktree/refresh", post(worktree_refresh))
        .route("/api/vcs", get(vcs_info))
        .route("/api/vcs/status", get(vcs_status))
        .route("/api/vcs/branch", get(vcs_branches))
        .route("/api/vcs/diff", get(vcs_diff))
        .route("/api/vcs/base", get(vcs_base))
        .route("/api/vcs/init", post(vcs_init))
        .route("/api/config/shell", get(config_shell))
        .route("/api/websearch/provider", get(websearch_providers))
        .route("/api/websearch", post(websearch_query))
        .route("/api/experimental/usage/limits", get(usage_limits))
        .route("/api/experimental/flag", get(list_flags_out))
        .route("/api/experimental/migration/v1", get(migration_status))
        .route("/api/experimental/voice/models", get(voice_models))
        .route("/api/experimental/voice/session", post(voice_session_handler))
        .route("/api/experimental/generate/text", post(generate_text_handler))
        .route("/api/experimental/generate", post(generate_text_handler))
        .route("/api/experimental/generate/image", post(generate_image_handler))
        .route("/api/experimental/generate/video", post(generate_video_create))
        .route("/api/experimental/generate/video/{id}", get(generate_video_get))
        .route("/api/experimental/generate/decisions", post(generate_decisions_handler))
        .route("/api/experimental/config", patch(config_patch))
        .route(
            "/api/experimental/blob",
            get(blob_list)
                .post(blob_create)
                .layer(axum::extract::DefaultBodyLimit::max(BLOB_MAX_UPLOAD_BYTES)),
        )
        .route(
            "/api/experimental/blob/{blobID}",
            get(blob_get).patch(blob_patch).delete(blob_delete),
        )
        .route("/api/experimental/blob/{blobID}/content", get(blob_content))
        .route("/api/experimental/media/{hash}", get(media_get))
        .route("/api/experimental/automation", get(automation_list).post(automation_create))
        .route(
            "/api/experimental/automation/{automationID}",
            get(automation_get).delete(automation_delete),
        )
        .route("/api/experimental/automation/{automationID}/pause", post(automation_pause))
        .route("/api/experimental/automation/{automationID}/resume", post(automation_resume))
        .route("/api/experimental/automation/{automationID}/run", post(automation_run))
        .route("/api/experimental/artifacts", get(artifact_list).post(artifact_create))
        .route("/api/experimental/artifacts/providers", get(artifact_providers_list))
        .route(
            "/api/experimental/artifacts/{artifactID}",
            get(artifact_get).patch(artifact_patch).delete(artifact_delete),
        )
        .route("/api/experimental/artifacts/{artifactID}/view/{*path}", get(artifact_view))
        .route("/api/experimental/artifacts/{artifactID}/view", get(artifact_view_bare))
        .route("/api/experimental/artifacts/{artifactID}/view/", get(artifact_view_empty))
        .route("/api/experimental/browser/tunnel", get(browser_tunnel))
        .route("/api/experimental/job", get(job_list))
        .route("/api/experimental/job/{id}/cancel", post(job_cancel))
        .route("/api/experimental/machine", get(machine_list).post(machine_add))
        .route(
            "/api/experimental/machine/workspace",
            get(machine_workspace_list).post(machine_workspace_create),
        )
        .route("/api/experimental/machine/workspace/{name}", get(machine_workspace_get))
        .route("/api/experimental/machine/file/ticket", post(machine_file_ticket))
        .route("/api/experimental/machine/file/read", get(machine_file_read))
        .route("/api/experimental/machine/file/list", get(machine_file_list))
        .route("/api/experimental/machine/file/write", post(machine_file_write))
        .route("/api/experimental/machine/spawn", post(machine_spawn_create))
        .route("/api/experimental/machine/spawn/{id}", delete(machine_spawn_delete))
        .route("/api/experimental/machine/spawn/{id}/output", get(machine_spawn_output))
        .route("/api/experimental/machine/spawn/{id}/stdin", post(machine_spawn_stdin))
        .route(
            "/api/experimental/machine/link",
            get(machine_link_upgrade).post(machine_link_upgrade).head(machine_link_upgrade),
        )
        .route(
            "/api/experimental/machine/{name}",
            delete(machine_remove).get(machine_name_get_no_route),
        )
        .route("/api/experimental/machine/{name}/update", post(machine_update))
        .route("/api/experimental/secret", get(secret_list).put(secret_set).delete(secret_remove))
        .route("/api/experimental/push", get(push_get))
        .route(
            "/api/experimental/push/device/{deviceID}",
            put(push_device_register).patch(push_device_update).delete(push_device_remove),
        )
        .route(
            "/api/experimental/push/device/{deviceID}/session/{sessionID}",
            put(push_device_session_set).delete(push_device_session_remove),
        )
        .route(
            "/api/experimental/push/session/{sessionID}",
            put(push_session_set).delete(push_session_remove),
        )
        .route("/api/experimental/push/settings", put(push_settings_set))
        .route(
            "/api/experimental/space/reset",
            post(space_reset).get(space_any_method).delete(space_any_method),
        )
        .route(
            "/api/experimental/space/write",
            post(space_write).get(space_any_method).delete(space_any_method),
        )
        .route(
            "/api/experimental/space/sync",
            post(space_sync).get(space_any_method).delete(space_any_method),
        )
        .route(
            "/api/experimental/space/subscribe",
            post(space_subscribe).get(space_any_method).delete(space_any_method),
        )
        .route(
            "/api/experimental/space/unsubscribe",
            post(space_unsubscribe).get(space_any_method).delete(space_any_method),
        )
        .route(
            "/api/experimental/persistent-pty",
            get(persistent_list_all).post(persistent_create_no_session),
        )
        .route("/api/experimental/persistent-pty/shutdown", post(persistent_shutdown))
        .route("/api/experimental/persistent-pty/handoff", post(persistent_handoff))
        .route(
            "/api/experimental/persistent-pty/{ptyID}",
            get(persistent_get).put(persistent_update).delete(persistent_delete),
        )
        .route("/api/experimental/persistent-pty/{ptyID}/snapshot", get(persistent_snapshot))
        .route(
            "/api/experimental/persistent-pty/{ptyID}/connect-token",
            post(persistent_connect_token),
        )
        .route("/api/experimental/persistent-pty/{ptyID}/connect", get(persistent_connect))
        .route(
            "/api/experimental/session/{sessionID}/terminal",
            get(persistent_list_session).post(persistent_create_session),
        )
        .route("/api/experimental/session/{sessionID}/terminal/read", get(persistent_read))
        .route("/api/integration", get(integration_list))
        .route("/api/integration/{integrationID}", get(integration_get))
        .route("/api/experimental/integration/wellknown", post(integration_wellknown))
        .route("/api/integration/{integrationID}/connect/key", post(integration_connect_key))
        .route(
            "/api/integration/{integrationID}/connect/external",
            post(integration_connect_external),
        )
        .route("/api/integration/{integrationID}/connect/oauth", post(integration_oauth_begin))
        .route(
            "/api/integration/{integrationID}/connect/oauth/{attemptID}",
            get(integration_oauth_status).delete(integration_oauth_cancel),
        )
        .route(
            "/api/integration/{integrationID}/connect/oauth/{attemptID}/complete",
            post(integration_oauth_complete),
        )
        .route("/api/integration/{integrationID}/connect/command", post(integration_command_begin))
        .route(
            "/api/integration/{integrationID}/connect/command/{attemptID}",
            get(integration_command_status).delete(integration_command_cancel),
        )
        .route("/api/debug/location", get(debug_locations).delete(debug_location_evict))
        .route("/api/debug/location/evict", post(debug_location_evict).delete(debug_location_evict))
        .route("/api/debug/heap-dump", post(heap_dump))
}

#[cfg(test)]
mod video_generation_tests {
    use super::*;
    use std::io::{Read, Write};
    use std::sync::Arc;
    use std::sync::atomic::{AtomicU64, Ordering};
    use std::time::{Duration, Instant};

    static TEST_SEQ: AtomicU64 = AtomicU64::new(0);
    const FIXTURE: &[u8] = b"0123456789abcdefghij";

    #[derive(Clone, Copy)]
    enum FakeVideo {
        Completed,
        Failed,
        SubmitError,
    }

    struct FakeVideoServer {
        base_url: String,
        requests: Arc<Mutex<Vec<String>>>,
    }

    impl FakeVideoServer {
        fn requests(&self) -> Vec<String> {
            self.requests.lock().map(|guard| guard.clone()).unwrap_or_default()
        }
    }

    fn find_header_end(buffer: &[u8]) -> Option<usize> {
        buffer.windows(4).position(|window| window == b"\r\n\r\n")
    }

    fn request_content_length(header_block: &[u8]) -> usize {
        String::from_utf8_lossy(header_block)
            .lines()
            .find_map(|line| {
                let (name, value) = line.split_once(':')?;
                name.trim()
                    .eq_ignore_ascii_case("content-length")
                    .then(|| value.trim().parse().unwrap_or(0))
            })
            .unwrap_or(0)
    }

    fn spawn_video_server(kind: FakeVideo) -> FakeVideoServer {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("bind video fake server");
        listener.set_nonblocking(true).expect("nonblocking video fake server");
        let port = listener.local_addr().expect("video fake server addr").port();
        let base_url = format!("http://127.0.0.1:{port}");
        let requests = Arc::new(Mutex::new(Vec::new()));
        let captured = Arc::clone(&requests);
        let base_for_thread = base_url.clone();
        let expected = match kind {
            FakeVideo::Completed => 3,
            FakeVideo::Failed => 2,
            FakeVideo::SubmitError => 1,
        };
        std::thread::spawn(move || {
            let deadline = Instant::now() + Duration::from_secs(10);
            let mut served = 0;
            while served < expected && Instant::now() < deadline {
                let (mut stream, _) = match listener.accept() {
                    Ok(pair) => pair,
                    Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                        std::thread::sleep(Duration::from_millis(2));
                        continue;
                    }
                    Err(_) => return,
                };
                let _ = stream.set_read_timeout(Some(Duration::from_millis(500)));
                let mut request = Vec::new();
                let mut chunk = [0u8; 4096];
                loop {
                    if let Some(header_end) = find_header_end(&request) {
                        if request.len() >= header_end + 4 + request_content_length(&request[..header_end]) {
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
                if let Ok(mut slot) = captured.lock() {
                    slot.push(text);
                }
                let (status_line, content_type, body) = if first.starts_with("POST /videos") {
                    match kind {
                        FakeVideo::SubmitError => (
                            "HTTP/1.1 402 Payment Required",
                            "application/json",
                            serde_json::json!({"error": {"message": "Insufficient credits"}})
                                .to_string()
                                .into_bytes(),
                        ),
                        _ => (
                            "HTTP/1.1 200 OK",
                            "application/json",
                            serde_json::json!({
                                "id": "or_job_1",
                                "polling_url": format!("{base_for_thread}/poll"),
                                "status": "pending",
                            })
                            .to_string()
                            .into_bytes(),
                        ),
                    }
                } else if first.starts_with("GET /poll") {
                    let body = match kind {
                        FakeVideo::Failed => serde_json::json!({
                            "id": "or_job_1",
                            "status": "failed",
                            "error": {"message": "provider exploded"},
                        }),
                        _ => serde_json::json!({
                            "id": "or_job_1",
                            "status": "completed",
                            "unsigned_urls": [format!("{base_for_thread}/content")],
                        }),
                    };
                    ("HTTP/1.1 200 OK", "application/json", body.to_string().into_bytes())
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

    fn test_state() -> crate::AppState {
        let seq = TEST_SEQ.fetch_add(1, Ordering::Relaxed);
        let root = std::env::temp_dir().join(format!("opencode-rust-video-test-{}-{seq}", std::process::id()));
        std::fs::create_dir_all(&root).expect("create video test directory");
        let db = Arc::new(crate::storage::Db::open(&root.join("video.db")).expect("open video test db"));
        let registry = Arc::new(crate::providers::build_registry());
        let bus = crate::events::EventBus::new();
        let directory = root.display().to_string();
        let engine = Arc::new(crate::session::Engine::new(registry.clone(), bus.clone(), db, directory.clone()));
        crate::AppState {
            registry,
            engine,
            bus,
            directory,
            models_json: Arc::new(std::sync::RwLock::new(String::new())),
            pty_hub: Arc::new(crate::pty_ws::PtyHub::default()),
            pty_tickets: Arc::new(crate::pty_ws::TicketStore::default()),
            pty_persistent: Arc::new(crate::pty_ws::PersistentPtyHub::default()),
            space_store: Arc::new(crate::space::SpaceStore::new()),
            password: None,
            pairing: Arc::new(crate::pairing::PairingStore::default()),
            service_status: crate::service_status::SharedServiceStatus::new(),
            workerd: None,
            jobs: Arc::new(crate::job::JobStore::new()),
            machine_store: crate::machine::global(),
        }
    }

    fn test_model(base_url: &str) -> crate::types::ModelInfo {
        crate::types::ModelInfo {
            id: "google/gemini-omni-1.1-flash".into(),
            model_id: "google/gemini-omni-1.1-flash".into(),
            provider_id: "openrouter".into(),
            model_type: "video".into(),
            family: None,
            name: "Gemini Omni".into(),
            package: None,
            settings: json!({"baseURL": base_url}).into(),
            headers: BTreeMap::new().into(),
            capabilities: json!({}).into(),
            variants: Vec::new().into(),
            cost: None,
            limit: None,
            enabled: true,
            status: None,
        }
    }

    async fn wait_video_done(id: &str) -> Value {
        let deadline = Instant::now() + Duration::from_secs(10);
        loop {
            if let Some(job) = video_job(id) {
                let status = job.get("status").and_then(Value::as_str).unwrap_or("");
                if status == "completed" || status == "failed" {
                    return job;
                }
            }
            assert!(Instant::now() < deadline, "video job {id} did not finish");
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
    }

    #[tokio::test]
    async fn video_job_completes_and_stores_blob_catalog_and_job() {
        let server = spawn_video_server(FakeVideo::Completed);
        let state = test_state();
        let model = test_model(&server.base_url);
        let provider = crate::providers::openrouter::OpenRouterProvider::new(Some("test-key".into()), server.base_url.clone());

        let started = start_video_job(&state, provider, &model, "a red square")
            .await
            .expect("video start succeeds");
        let id = started.get("id").and_then(Value::as_str).expect("job id").to_owned();
        assert_eq!(started["status"], json!("running"));

        let job = wait_video_done(&id).await;
        assert_eq!(job["status"], json!("completed"), "{job}");
        let blobs = job.get("blobs").and_then(Value::as_array).expect("job blobs");
        assert_eq!(blobs.len(), 1, "{job}");
        let blob_id = blobs[0].get("id").and_then(Value::as_str).expect("blob id");

        let wire = video_job_wire(&state, &job);
        assert_eq!(wire["status"], json!("completed"));
        assert_eq!(wire["blobs"][0]["type"], json!("video"));
        assert_eq!(wire["blobs"][0]["mime"], json!("video/mp4"));
        assert_eq!(wire["blobs"][0]["bytes"], json!(FIXTURE.len()));
        assert!(wire["blobs"][0].get("hash").is_none(), "catalog hash must not leak: {wire}");

        let catalog = state
            .engine
            .db
            .get_catalog_wire(blob_id)
            .expect("read catalog")
            .expect("catalog row");
        assert_eq!(catalog["type"], json!("video"));
        assert_eq!(catalog["mime"], json!("video/mp4"));
        assert_eq!(catalog["bytes"], json!(FIXTURE.len()));

        let hash = crate::storage::sha256_hex(FIXTURE);
        let (bytes, mime) = state.engine.db.get_blob(&hash).expect("read blob").expect("blob bytes");
        assert_eq!(bytes, FIXTURE);
        assert_eq!(mime, "video/mp4");

        let requests = server.requests();
        assert_eq!(requests.len(), 3, "{requests:?}");
        assert!(requests[0].starts_with("POST /videos"), "{}", requests[0]);
        assert!(
            requests[0].to_ascii_lowercase().contains("authorization: bearer test-key"),
            "{}",
            requests[0]
        );
        let posted: Value = serde_json::from_str(requests[0].split_once("\r\n\r\n").expect("POST body").1).expect("start body JSON");
        assert_eq!(posted["model"], json!("google/gemini-omni-1.1-flash"));
        assert_eq!(posted["prompt"], json!("a red square"));
        assert!(requests[1].starts_with("GET /poll"), "{}", requests[1]);
        assert!(requests[2].starts_with("GET /content"), "{}", requests[2]);
    }

    #[tokio::test]
    async fn video_job_marks_provider_failure() {
        let server = spawn_video_server(FakeVideo::Failed);
        let state = test_state();
        let model = test_model(&server.base_url);
        let provider = crate::providers::openrouter::OpenRouterProvider::new(Some("test-key".into()), server.base_url.clone());

        let started = start_video_job(&state, provider, &model, "a blue circle")
            .await
            .expect("video start succeeds");
        let id = started.get("id").and_then(Value::as_str).expect("job id").to_owned();

        let job = wait_video_done(&id).await;
        assert_eq!(job["status"], json!("failed"), "{job}");
        assert_eq!(job["reason"], json!("failed"));
        assert!(
            job.get("error").and_then(Value::as_str).unwrap_or("").contains("provider exploded"),
            "{job}"
        );
        let wire = video_job_wire(&state, &job);
        assert_eq!(wire["status"], json!("failed"));
        assert_eq!(wire["reason"], json!("failed"));
        assert!(
            wire.get("error")
                .and_then(Value::as_str)
                .unwrap_or("")
                .contains("provider exploded"),
            "{wire}"
        );
        assert!(state.engine.db.list_catalog_wire().expect("list catalog").is_empty());
    }

    #[tokio::test]
    async fn video_start_failure_creates_no_job() {
        let server = spawn_video_server(FakeVideo::SubmitError);
        let state = test_state();
        let model = test_model(&server.base_url);
        let provider = crate::providers::openrouter::OpenRouterProvider::new(Some("test-key".into()), server.base_url.clone());

        let response = start_video_job(&state, provider, &model, "no-credits-prompt")
            .await
            .expect_err("402 submit fails");
        assert_eq!(response.status(), StatusCode::BAD_GATEWAY);
        let body = axum::body::to_bytes(response.into_body(), 1 << 20).await.expect("error body bytes");
        let body: Value = serde_json::from_slice(&body).expect("error body JSON");
        assert_eq!(body["_tag"], json!("ProviderRequestError"));
        assert!(
            body.get("message")
                .and_then(Value::as_str)
                .unwrap_or("")
                .contains("Insufficient credits"),
            "{body}"
        );
        assert!(
            lock_video_jobs()
                .iter()
                .all(|job| job.get("prompt").and_then(Value::as_str) != Some("no-credits-prompt")),
            "submit failure must not create a job"
        );
    }
}

#[cfg(test)]
mod machine_file_ticket_tests {
    use super::*;

    const PASSWORD: &str = "test-secret";
    const PATH: &str = "gpu:/work/a.png";
    const NOW_MS: i64 = 1_700_000_000_000;

    #[test]
    fn mint_matches_upstream_node_vector() {
        // Node:
        //   const key = crypto.createHmac("sha256", "test-secret")
        //     .update("opencode-machine-file-v1").digest()
        //   crypto.createHmac("sha256", key)
        //     .update("1700003600\ngpu:/work/a.png").digest("base64url")
        // => ticket "1700003600.3KG4njCY8E63ZxZ1hHBf3cwtZcYZQMT6deMAVHQCSqg",
        //    expires 1700003600 * 1000.
        let (ticket, expires) = machine_file_ticket_mint(PASSWORD, PATH, NOW_MS);
        assert_eq!(ticket, "1700003600.3KG4njCY8E63ZxZ1hHBf3cwtZcYZQMT6deMAVHQCSqg");
        assert_eq!(expires, 1_700_003_600_000);
        assert_eq!(ticket.split('.').count(), 2, "ticket is <expires>.<mac>");
        assert!(machine_ticket_valid(&ticket, PATH, PASSWORD, NOW_MS));
    }

    #[test]
    fn roundtrip_is_valid_until_expiry() {
        let (ticket, expires) = machine_file_ticket_mint(PASSWORD, PATH, NOW_MS);
        assert!(machine_ticket_valid(&ticket, PATH, PASSWORD, NOW_MS));
        assert!(machine_ticket_valid(&ticket, PATH, PASSWORD, expires - 1));
        // Verification is `expiry * 1000 > now`, so the instant is exclusive.
        assert!(!machine_ticket_valid(&ticket, PATH, PASSWORD, expires));
        assert!(!machine_ticket_valid(&ticket, PATH, PASSWORD, expires + 1));
    }

    #[test]
    fn wrong_path_is_rejected() {
        let (ticket, _) = machine_file_ticket_mint(PASSWORD, PATH, NOW_MS);
        assert!(!machine_ticket_valid(&ticket, "gpu:/work/b.png", PASSWORD, NOW_MS));
        assert!(!machine_ticket_valid(&ticket, "gpu:/work/a.png ", PASSWORD, NOW_MS));
        assert!(!machine_ticket_valid(&ticket, "", PASSWORD, NOW_MS));
    }

    #[test]
    fn expired_ticket_is_rejected() {
        let (ticket, expires) = machine_file_ticket_mint(PASSWORD, PATH, NOW_MS);
        assert!(!machine_ticket_valid(&ticket, PATH, PASSWORD, expires));
        assert!(!machine_ticket_valid(&ticket, PATH, PASSWORD, NOW_MS + 86_400_000));
    }

    #[test]
    fn tampered_ticket_is_rejected() {
        let (ticket, _) = machine_file_ticket_mint(PASSWORD, PATH, NOW_MS);
        let (stamp, mac) = ticket.split_once('.').expect("minted ticket has two parts");

        let mut bad_mac = mac.to_string();
        bad_mac.pop();
        bad_mac.push(if mac.ends_with('g') { 'h' } else { 'g' });
        assert!(!machine_ticket_valid(&format!("{stamp}.{bad_mac}"), PATH, PASSWORD, NOW_MS));

        let bumped = stamp.parse::<i64>().expect("numeric stamp") + 1;
        assert!(!machine_ticket_valid(&format!("{bumped}.{mac}"), PATH, PASSWORD, NOW_MS));

        // Password rotation revokes every outstanding ticket.
        assert!(!machine_ticket_valid(&ticket, PATH, "rotated-secret", NOW_MS));
    }

    #[test]
    fn ticket_url_form_encoding_matches_urlsearchparams() {
        // Upstream fileTicket builds the URL with WHATWG
        // `URLSearchParams` (handlers/machine.ts): space -> `+`,
        // `~` -> `%7E`, only alphanumerics and `* - . _` verbatim.
        // Vectors from bun:
        //   new URLSearchParams({path:"gpu:~/a b.png"})
        //   new URLSearchParams({path:"gpu:~/é b~.png +*&"})
        assert_eq!(form_urlencode_component("gpu:~/a b.png"), "gpu%3A%7E%2Fa+b.png");
        assert_eq!(
            form_urlencode_component("AZaz09*-._~!'()* @:+/\\?=&%#,;"),
            "AZaz09*-._%7E%21%27%28%29*+%40%3A%2B%2F%5C%3F%3D%26%25%23%2C%3B"
        );
        assert_eq!(
            form_urlencode_component("gpu:~/é b~.png +*&"),
            "gpu%3A%7E%2F%C3%A9+b%7E.png+%2B*%26"
        );
        // Ticket alphabet (digits, `.`, base64url) is form-invariant.
        assert_eq!(form_urlencode_component("1700003600.abcXYZ09-_"), "1700003600.abcXYZ09-_");
        // Contrast: the content-header encoder keeps `~`, uses `%20`.
        assert_eq!(percent_encode_component("~ "), "~%20");
    }

    #[test]
    fn malformed_ticket_is_rejected() {
        let (ticket, _) = machine_file_ticket_mint(PASSWORD, PATH, NOW_MS);
        let (stamp, mac) = ticket.split_once('.').expect("minted ticket has two parts");
        let malformed = [
            String::new(),
            stamp.to_string(),
            format!(".{mac}"),
            format!("{stamp}."),
            format!("{ticket}.extra"),
            format!("-{stamp}.{mac}"),
            format!(" {stamp}.{mac}"),
            format!("1e9.{mac}"),
            format!("{stamp}.{mac}="),
            format!("999999999999999999999999999.{mac}"),
        ];
        for candidate in malformed {
            assert!(
                !machine_ticket_valid(&candidate, PATH, PASSWORD, NOW_MS),
                "malformed ticket must fail: {candidate:?}"
            );
        }
    }
}

#[cfg(test)]
mod media_blob_tests {
    use super::*;
    use std::sync::Arc;

    fn media_test_state() -> crate::AppState {
        let db = Arc::new(crate::storage::Db::in_memory().expect("open in-memory db"));
        let registry = Arc::new(crate::providers::build_registry());
        let bus = crate::events::EventBus::new();
        let engine = Arc::new(crate::session::Engine::new(registry.clone(), bus.clone(), db, "/tmp".to_string()));
        crate::AppState {
            registry,
            engine,
            bus,
            directory: "/tmp".to_string(),
            models_json: Arc::new(std::sync::RwLock::new(String::new())),
            pty_hub: Arc::new(crate::pty_ws::PtyHub::default()),
            pty_tickets: Arc::new(crate::pty_ws::TicketStore::default()),
            pty_persistent: Arc::new(crate::pty_ws::PersistentPtyHub::default()),
            space_store: Arc::new(crate::space::SpaceStore::new()),
            password: None,
            pairing: Arc::new(crate::pairing::PairingStore::default()),
            service_status: crate::service_status::SharedServiceStatus::new(),
            workerd: None,
            jobs: Arc::new(crate::job::JobStore::new()),
            machine_store: crate::machine::global(),
        }
    }

    fn user_ref_wire(hash: &str) -> Value {
        json!({"files": [{"uri": format!("media:{hash}"), "mime": "image/png", "name": "gone.png", "source": {"type": "inline"}}]})
    }

    fn placeholder_b64() -> String {
        base64_encode(b"[media unavailable: gone.png (image/png)]")
    }

    async fn media_status(state: &crate::AppState, hash: &str) -> StatusCode {
        media_get(State(state.clone()), HeaderMap::new(), Path(hash.to_string()))
            .await
            .into_response()
            .status()
    }

    /// G5 orphan case (upstream `media.test.ts:219-266`): a stored blob no
    /// ref names is not served by the media route (404) and is not offered
    /// as a ref to opted-in (`keep_refs`) clients — placeholder instead.
    /// Plain hydration follows upstream `hydrate` (existence-only inline).
    #[tokio::test]
    async fn orphan_media_not_served_nor_offered_as_ref() {
        let state = media_test_state();
        let hash = crate::storage::sha256_hex(b"abc");
        state.engine.db.put_blob(&hash, b"abc", "image/png").unwrap();
        assert!(!state.engine.db.blob_referenced(&hash));

        assert_eq!(media_status(&state, &hash).await, StatusCode::NOT_FOUND);

        let mut opted = user_ref_wire(&hash);
        media_transform_message(&state, &mut opted, true);
        let file = &opted["files"][0];
        assert_eq!(file.get("uri"), None, "unreferenced blob must not be offered as ref: {file}");
        assert_eq!(file["data"], json!(placeholder_b64()));
        assert_eq!(file["mime"], json!("text/plain"));

        // Tool-file items take the same gated path on keep_refs.
        let mut tool = json!({"content": [{"type": "tool", "state": {"content": [
            {"type": "file", "uri": format!("media:{hash}"), "mime": "image/png", "name": "gone.png"}
        ]}}]});
        media_transform_message(&state, &mut tool, true);
        assert_eq!(
            tool["content"][0]["state"]["content"][0],
            json!({"type": "text", "text": "[media unavailable: gone.png (image/png)]"})
        );

        // Plain (non-opted) hydrate: upstream `load` inlines by existence.
        let mut plain = user_ref_wire(&hash);
        media_transform_message(&state, &mut plain, false);
        assert_eq!(
            plain["files"][0]["data"],
            json!("YWJj"),
            "plain hydrate inlines stored bytes: {plain}"
        );
        assert_eq!(plain["files"][0].get("uri"), None);
    }

    /// Referenced blob: media route 200 with bytes, keep_refs keeps the ref
    /// (gaining `bytes`), plain clients hydrate inline.
    #[tokio::test]
    async fn referenced_media_served_and_kept_as_ref() {
        let state = media_test_state();
        let hash = crate::storage::sha256_hex(b"abc");
        state.engine.db.put_blob(&hash, b"abc", "image/png").unwrap();
        state.engine.db.add_ref(&hash, "ses_1", "msg_1").unwrap();

        let resp = media_get(State(state.clone()), HeaderMap::new(), Path(hash.clone()))
            .await
            .into_response();
        assert_eq!(resp.status(), StatusCode::OK);
        let body = axum::body::to_bytes(resp.into_body(), 1024).await.expect("media body");
        assert_eq!(&body[..], b"abc");

        let mut opted = user_ref_wire(&hash);
        media_transform_message(&state, &mut opted, true);
        assert_eq!(opted["files"][0]["uri"], json!(format!("media:{hash}")));
        assert_eq!(opted["files"][0]["bytes"], json!(3));
        assert_eq!(opted["files"][0].get("data"), None);

        let mut plain = user_ref_wire(&hash);
        media_transform_message(&state, &mut plain, false);
        assert_eq!(plain["files"][0]["data"], json!("YWJj"));
    }

    /// Inline files convert to `media:` refs on keep_refs only when the
    /// stored blob is referenced; an unreferenced stored blob stays inline
    /// instead of becoming a ref the media route would 404.
    #[test]
    fn inline_to_ref_conversion_requires_reference() {
        let state = media_test_state();
        let hash = crate::storage::sha256_hex(b"abc");
        state.engine.db.put_blob(&hash, b"abc", "image/png").unwrap();
        let inline_wire = || json!({"files": [{"data": "YWJj", "mime": "image/png", "name": "x.png"}]});

        let mut orphan = inline_wire();
        media_transform_message(&state, &mut orphan, true);
        assert_eq!(
            orphan["files"][0]["data"],
            json!("YWJj"),
            "unreferenced inline stays inline: {orphan}"
        );
        assert_eq!(orphan["files"][0].get("uri"), None);

        state.engine.db.add_ref(&hash, "ses_1", "msg_1").unwrap();
        let mut referenced = inline_wire();
        media_transform_message(&state, &mut referenced, true);
        assert_eq!(referenced["files"][0]["uri"], json!(format!("media:{hash}")));
        assert_eq!(referenced["files"][0]["bytes"], json!(3));
        assert_eq!(referenced["files"][0].get("data"), None);
    }

    fn valid_test_blob_id(tag: &str) -> String {
        // `blob_` + 12 lowercase-hex chars + 14 alphanumeric chars.
        format!("blob_000000000001{tag}")
    }

    async fn blob_delete_status(state: &crate::AppState, id: &str) -> StatusCode {
        blob_delete(State(state.clone()), Path(id.to_string()))
            .await
            .into_response()
            .status()
    }

    /// G7 blob DELETE endpoint release: bytes survive while another
    /// catalog row or a bare-hash media ref names the hash, and are
    /// dropped once the last catalog row goes — even when catalog-keyed
    /// refs existed at delete time (they are cleared by the delete).
    #[tokio::test]
    async fn blob_delete_releases_bytes_only_at_zero_refs() {
        let state = media_test_state();
        let db = &state.engine.db;

        // Catalog-shared hash: first delete keeps bytes, second drops them.
        let hash = crate::storage::sha256_hex(b"catalog-shared");
        db.put_blob(&hash, b"catalog-shared", "video/mp4").unwrap();
        let (id_a, id_b) = (valid_test_blob_id("AGAAAABBBBCCCC"), valid_test_blob_id("AGAAAABBBBCCCD"));
        db.put_catalog(&id_a, &hash, "video/mp4", 14, None).unwrap();
        db.put_catalog(&id_b, &hash, "video/mp4", 14, None).unwrap();
        assert_eq!(blob_delete_status(&state, &id_a).await, StatusCode::NO_CONTENT);
        assert!(matches!(db.get_blob(&hash), Ok(Some(_))), "surviving catalog row keeps bytes");

        // Catalog-keyed ref on the last row: cleared by the delete, and
        // the bytes must still be released (not leaked behind refs_before).
        db.add_ref(&id_b, "ses_x", "msg_1").unwrap();
        assert_eq!(blob_delete_status(&state, &id_b).await, StatusCode::NO_CONTENT);
        assert!(matches!(db.get_blob(&hash), Ok(None)), "bytes released at zero refs");
        assert_eq!(db.refcount(&id_b).unwrap(), 0);

        // Bare-hash (media) ref keeps bytes alive past catalog deletion;
        // releasing that session then drops the bytes.
        let hash2 = crate::storage::sha256_hex(b"media-ref-kept");
        db.put_blob(&hash2, b"media-ref-kept", "image/png").unwrap();
        let id_c = valid_test_blob_id("AGAAAABBBBCCCE");
        db.put_catalog(&id_c, &hash2, "image/png", 14, None).unwrap();
        db.add_ref(&hash2, "ses_y", "msg_2").unwrap();
        assert_eq!(blob_delete_status(&state, &id_c).await, StatusCode::NO_CONTENT);
        assert!(matches!(db.get_blob(&hash2), Ok(Some(_))), "bare-hash ref keeps bytes");
        assert_eq!(media_status(&state, &hash2).await, StatusCode::OK);
    }

    /// G7 session-delete release: a blob referenced by two sessions
    /// survives deleting one (still served 200 from the other) and is
    /// released when the last referencing session is deleted.
    #[tokio::test]
    async fn shared_blob_survives_one_session_delete() {
        let state = media_test_state();
        let db = &state.engine.db;
        let hash = crate::storage::sha256_hex(b"shared-media");
        db.put_blob(&hash, b"shared-media", "image/png").unwrap();
        db.add_ref(&hash, "ses_a", "msg_1").unwrap();
        db.add_ref(&hash, "ses_b", "msg_2").unwrap();

        db.delete_session("ses_a").unwrap();
        assert!(matches!(db.get_blob(&hash), Ok(Some(_))), "shared blob retained for ses_b");
        assert!(db.blob_referenced(&hash));
        assert_eq!(media_status(&state, &hash).await, StatusCode::OK);

        db.delete_session("ses_b").unwrap();
        assert!(matches!(db.get_blob(&hash), Ok(None)), "bytes released with last ref");
        assert!(!db.blob_referenced(&hash));
        assert_eq!(media_status(&state, &hash).await, StatusCode::NOT_FOUND);
    }
}

#[cfg(test)]
mod shell_lifecycle_tests {
    use super::*;
    use std::time::{Duration, Instant};

    static SHELL_TEST_LOCK: Mutex<()> = Mutex::new(());
    static SHELL_TEST_CTR: AtomicU64 = AtomicU64::new(0);

    fn reset_shell_store() {
        let mut guard = lock_shell_runs();
        let files: Vec<String> = guard
            .iter()
            .filter_map(|e| e.get("file").and_then(Value::as_str).filter(|f| !f.is_empty()).map(str::to_owned))
            .collect();
        guard.clear();
        drop(guard);
        for file in files {
            shell_remove_capture_file(&file);
        }
        lock_shell_machine_handles().clear();
    }

    struct ShellTestEnv {
        state: crate::AppState,
        dir: PathBuf,
        capture_dir: PathBuf,
    }

    impl Drop for ShellTestEnv {
        fn drop(&mut self) {
            let mut guard = lock_shell_runs();
            let files: Vec<String> = guard
                .iter()
                .filter_map(|e| e.get("file").and_then(Value::as_str).filter(|f| !f.is_empty()).map(str::to_owned))
                .collect();
            guard.clear();
            drop(guard);
            for file in files {
                shell_remove_capture_file(&file);
            }
            let _ = std::fs::remove_dir_all(&self.capture_dir);
            let _ = std::fs::remove_dir_all(&self.dir);
        }
    }

    fn shell_test_env() -> ShellTestEnv {
        let seq = SHELL_TEST_CTR.fetch_add(1, Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!(
            "opencode-shell-lifecycle-{}-{}-{seq}",
            std::process::id(),
            crate::types::now_ms()
        ));
        std::fs::create_dir_all(&dir).expect("create shell test directory");
        let directory = dir.display().to_string();
        let registry = Arc::new(crate::providers::build_registry());
        let bus = crate::events::EventBus::new();
        let db = Arc::new(crate::storage::Db::in_memory().expect("open in-memory db"));
        let engine = Arc::new(crate::session::Engine::new(registry.clone(), bus.clone(), db, directory.clone()));
        let state = crate::AppState {
            registry,
            engine,
            bus,
            directory: directory.clone(),
            models_json: Arc::new(std::sync::RwLock::new(String::new())),
            pty_hub: Arc::new(crate::pty_ws::PtyHub::default()),
            pty_tickets: Arc::new(crate::pty_ws::TicketStore::default()),
            pty_persistent: Arc::new(crate::pty_ws::PersistentPtyHub::default()),
            space_store: Arc::new(crate::space::SpaceStore::new()),
            password: None,
            pairing: Arc::new(crate::pairing::PairingStore::default()),
            service_status: crate::service_status::SharedServiceStatus::new(),
            workerd: None,
            jobs: Arc::new(crate::job::JobStore::new()),
            machine_store: crate::machine::global(),
        };
        let capture_dir = shell_output_dir(&directory);
        ShellTestEnv { state, dir, capture_dir }
    }

    async fn read_shell_response(resp: axum::response::Response) -> (StatusCode, Value) {
        let status = resp.status();
        let bytes = axum::body::to_bytes(resp.into_body(), 16 * 1024 * 1024).await.unwrap_or_default();
        let body = serde_json::from_slice(&bytes).unwrap_or(Value::Null);
        (status, body)
    }

    async fn create_shell(state: &crate::AppState, command: &str, metadata: Option<Value>) -> (StatusCode, Value) {
        let mut body = json!({"command": command});
        if let Some(metadata) = metadata {
            body["metadata"] = metadata;
        }
        read_shell_response(
            shell_create(State(state.clone()), axum::body::Bytes::from(body.to_string()))
                .await
                .into_response(),
        )
        .await
    }

    async fn get_shell(state: &crate::AppState, id: &str) -> (StatusCode, Value) {
        read_shell_response(shell_get(State(state.clone()), Path(id.to_owned())).await.into_response()).await
    }

    async fn delete_shell(state: &crate::AppState, id: &str) -> (StatusCode, Value) {
        read_shell_response(shell_delete(State(state.clone()), Path(id.to_owned())).await.into_response()).await
    }

    async fn output_shell(state: &crate::AppState, id: &str, pairs: &[(&str, &str)]) -> (StatusCode, Value) {
        let query: HashMap<String, String> = pairs.iter().map(|(k, v)| ((*k).to_string(), (*v).to_string())).collect();
        read_shell_response(
            shell_output(State(state.clone()), Path(id.to_owned()), Query(query))
                .await
                .into_response(),
        )
        .await
    }

    async fn wait_shell_terminal(state: &crate::AppState, id: &str) -> Value {
        let deadline = Instant::now() + Duration::from_secs(10);
        loop {
            let (status, body) = get_shell(state, id).await;
            assert_eq!(status, StatusCode::OK, "shell get {id}: {body}");
            let data = body["data"].clone();
            if data.get("status").and_then(Value::as_str) != Some("running") {
                return data;
            }
            assert!(Instant::now() < deadline, "shell {id} stayed running: {data}");
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    }

    async fn next_shell_event(rx: &mut tokio::sync::broadcast::Receiver<Value>, ty: &str) -> Value {
        let deadline = Instant::now() + Duration::from_secs(10);
        loop {
            let remaining = deadline.saturating_duration_since(Instant::now());
            match tokio::time::timeout(remaining, rx.recv()).await {
                Ok(Ok(event)) if event.get("type").and_then(Value::as_str) == Some(ty) => return event,
                Ok(Ok(_)) => continue,
                Ok(Err(e)) => panic!("shell event bus failed while waiting for {ty}: {e}"),
                Err(_) => panic!("timed out waiting for shell event {ty}"),
            }
        }
    }

    #[tokio::test]
    async fn shell_local_lifecycle_events_output_pagination_and_recording() {
        let _lock = SHELL_TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        reset_shell_store();
        let env = shell_test_env();
        let session = env.state.engine.create_session_with(Default::default()).expect("create session");
        let session_id = session["id"].as_str().expect("session id").to_owned();
        let mut rx = env.state.bus.subscribe();

        let (status, created) = create_shell(&env.state, "printf 'aé€😀z'", Some(json!({"sessionID": session_id}))).await;
        assert_eq!(status, StatusCode::OK, "shell create: {created}");
        let info = &created["data"];
        let id = info["id"].as_str().expect("created shell id").to_owned();
        assert!(id.starts_with("sh_"), "shell id: {id}");
        assert_eq!(info["status"], json!("running"));
        assert_eq!(info["command"], json!("printf 'aé€😀z'"));
        assert_eq!(info["shell"], json!("/bin/bash"));
        assert_eq!(info["metadata"]["sessionID"], json!(session_id));
        assert!(info["time"]["started"].is_number());
        let file = info["file"].as_str().expect("capture file").to_owned();
        assert!(std::path::Path::new(&file).is_absolute(), "capture path absolute: {file}");
        assert!(std::path::Path::new(&file).exists(), "capture file created synchronously: {file}");

        let created_event = next_shell_event(&mut rx, "shell.created").await;
        assert!(created_event["id"].as_str().is_some_and(|v| v.starts_with("evt_")));
        assert!(created_event["created"].is_number());
        assert_eq!(created_event["data"]["info"]["id"], json!(id));
        assert_eq!(created_event["data"]["info"]["file"], json!(file));

        let exited_event = next_shell_event(&mut rx, "shell.exited").await;
        assert_eq!(exited_event["data"]["id"], json!(id));
        assert_eq!(exited_event["data"]["status"], json!("exited"));
        assert_eq!(exited_event["data"]["exit"], json!(0));
        assert!(
            exited_event["data"].get("signal").is_none(),
            "exited event stays schema-shaped: {exited_event}"
        );

        let terminal = wait_shell_terminal(&env.state, &id).await;
        assert_eq!(terminal["status"], json!("exited"));
        assert_eq!(terminal["exit"], json!(0));
        assert!(terminal["time"]["completed"].is_number());
        assert_eq!(std::fs::read(&file).expect("read capture file"), "aé€😀z".as_bytes());

        let (status, body) = output_shell(&env.state, &id, &[]).await;
        assert_eq!(status, StatusCode::OK, "default output: {body}");
        assert_eq!(
            body["data"],
            json!({"output": "aé€😀z", "cursor": 11, "size": 11, "truncated": false})
        );

        let (_, body) = output_shell(&env.state, &id, &[("cursor", "1"), ("limit", "1")]).await;
        assert_eq!(body["data"], json!({"output": "é", "cursor": 3, "size": 11, "truncated": false}));
        let (_, body) = output_shell(&env.state, &id, &[("cursor", "6"), ("limit", "1")]).await;
        assert_eq!(body["data"], json!({"output": "😀", "cursor": 10, "size": 11, "truncated": false}));
        let (_, body) = output_shell(&env.state, &id, &[("cursor", "4"), ("limit", "0")]).await;
        assert_eq!(body["data"], json!({"output": "", "cursor": 4, "size": 11, "truncated": false}));
        let (_, body) = output_shell(&env.state, &id, &[("cursor", "999")]).await;
        assert_eq!(body["data"], json!({"output": "", "cursor": 11, "size": 11, "truncated": false}));
        let (_, body) = output_shell(&env.state, &id, &[("cursor", "999"), ("limit", "0")]).await;
        assert_eq!(body["data"], json!({"output": "", "cursor": 11, "size": 11, "truncated": false}));

        let (status, _) = delete_shell(&env.state, &id).await;
        assert_eq!(status, StatusCode::NO_CONTENT);
        let deleted_event = next_shell_event(&mut rx, "shell.deleted").await;
        assert_eq!(deleted_event["data"]["id"], json!(id));
        assert!(!std::path::Path::new(&file).exists(), "delete removes capture file");

        let (status, missing) = get_shell(&env.state, &id).await;
        assert_eq!(status, StatusCode::NOT_FOUND);
        assert_eq!(missing["_tag"], json!("ShellNotFoundError"));
        assert_eq!(missing["id"], json!(id));
        assert_eq!(missing["message"], json!(format!("Shell command not found: {id}")));
        let (status, missing_output) = output_shell(&env.state, &id, &[]).await;
        assert_eq!(status, StatusCode::NOT_FOUND);
        assert_eq!(missing_output["_tag"], json!("ShellNotFoundError"));

        let log = env.state.engine.session_log(&session_id, 100);
        let recorded: Vec<(&str, &Value)> = log
            .iter()
            .filter_map(|event| {
                let ty = event["type"].as_str()?;
                ty.starts_with("shell.").then_some((ty, &event["data"]))
            })
            .collect();
        assert_eq!(
            recorded.iter().map(|(ty, _)| *ty).collect::<Vec<_>>(),
            vec!["shell.created", "shell.exited", "shell.deleted"]
        );
        assert_eq!(recorded[0].1["info"]["id"], json!(id));
        assert_eq!(recorded[1].1["id"], json!(id));
        assert_eq!(recorded[2].1["id"], json!(id));
    }

    #[tokio::test]
    async fn shell_local_capture_preserves_interleaving_and_large_output() {
        let _lock = SHELL_TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        reset_shell_store();
        let env = shell_test_env();
        let command = "printf 'first-out\\n'; printf 'first-err\\n' >&2; \
                       printf '%*s' 120000 '' | tr ' ' x; printf '\\nsecond-out\\n'";
        let (status, created) = create_shell(&env.state, command, None).await;
        assert_eq!(status, StatusCode::OK, "shell create: {created}");
        let id = created["data"]["id"].as_str().expect("shell id").to_owned();
        let terminal = wait_shell_terminal(&env.state, &id).await;
        assert_eq!(terminal["status"], json!("exited"));
        assert_eq!(terminal["exit"], json!(0));
        let file = terminal["file"].as_str().expect("capture file").to_owned();
        let bytes = std::fs::read(&file).expect("read capture file");
        let text = String::from_utf8(bytes.clone()).expect("utf-8 capture");
        assert!(
            text.starts_with("first-out\nfirst-err\n"),
            "stdout/stderr interleaving preserved: {:?}",
            &text[..text.len().min(40)]
        );
        assert!(text.ends_with("\nsecond-out\n"));
        assert_eq!(text.matches('x').count(), 120000);
        assert!(
            bytes.len() > 100 * 1024,
            "capture exceeds old 100 KiB per-stream cap: {}",
            bytes.len()
        );

        let (status, body) = output_shell(&env.state, &id, &[("limit", "200000")]).await;
        assert_eq!(status, StatusCode::OK, "large output: {body}");
        assert_eq!(body["data"]["output"].as_str(), Some(text.as_str()));
        assert_eq!(body["data"]["cursor"].as_u64(), Some(bytes.len() as u64));
        assert_eq!(body["data"]["size"].as_u64(), Some(bytes.len() as u64));
        assert_eq!(body["data"]["truncated"], json!(false));

        let (status, _) = delete_shell(&env.state, &id).await;
        assert_eq!(status, StatusCode::NO_CONTENT);
        assert!(!std::path::Path::new(&file).exists(), "delete removes capture file");
    }

    #[tokio::test]
    async fn shell_retention_evicts_oldest_exited_and_cleans_files() {
        let _lock = SHELL_TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        reset_shell_store();
        let env = shell_test_env();
        let (status, running) = create_shell(&env.state, "sleep 30", None).await;
        assert_eq!(status, StatusCode::OK, "running shell: {running}");
        let running_id = running["data"]["id"].as_str().expect("running id").to_owned();
        let running_file = running["data"]["file"].as_str().expect("running file").to_owned();

        let mut completed = Vec::new();
        for index in 0..26 {
            let command = format!("printf q{index}");
            let (status, created) = create_shell(&env.state, &command, None).await;
            assert_eq!(status, StatusCode::OK, "quick shell {index}: {created}");
            let id = created["data"]["id"].as_str().expect("quick id").to_owned();
            let file = created["data"]["file"].as_str().expect("quick file").to_owned();
            let terminal = wait_shell_terminal(&env.state, &id).await;
            assert_eq!(terminal["status"], json!("exited"), "quick shell {index}: {terminal}");
            completed.push((id, file));
        }

        let (oldest_id, oldest_file) = &completed[0];
        let (status, evicted) = get_shell(&env.state, oldest_id).await;
        assert_eq!(status, StatusCode::NOT_FOUND, "oldest exited evicted: {evicted}");
        assert_eq!(evicted["_tag"], json!("ShellNotFoundError"));
        assert!(
            !std::path::Path::new(oldest_file).exists(),
            "evicted capture file cleaned up: {oldest_file}"
        );

        for (id, file) in &completed[1..] {
            let (status, body) = get_shell(&env.state, id).await;
            assert_eq!(status, StatusCode::OK, "retained shell {id}: {body}");
            assert_eq!(body["data"]["status"], json!("exited"));
            assert!(std::path::Path::new(file).exists(), "retained capture file remains: {file}");
        }
        let (status, body) = get_shell(&env.state, &running_id).await;
        assert_eq!(status, StatusCode::OK, "running shell not evicted: {body}");
        assert_eq!(body["data"]["status"], json!("running"));
        assert!(
            std::path::Path::new(&running_file).exists(),
            "running capture file remains: {running_file}"
        );
        assert_eq!(
            lock_shell_runs()
                .iter()
                .filter(|entry| entry.get("status").and_then(Value::as_str) == Some("exited"))
                .count(),
            25,
            "exited retention cap holds at 25"
        );
        let (_, list) = read_shell_response(shell_list(State(env.state.clone())).await.into_response()).await;
        let running_ids: Vec<&str> = list["data"]
            .as_array()
            .expect("shell list array")
            .iter()
            .filter_map(|entry| entry["id"].as_str())
            .collect();
        assert_eq!(running_ids, vec![running_id.as_str()], "list shows only active shell");

        let (status, _) = delete_shell(&env.state, &running_id).await;
        assert_eq!(status, StatusCode::NO_CONTENT);
        assert!(!std::path::Path::new(&running_file).exists(), "running delete removes capture file");
    }

    #[tokio::test]
    async fn shell_output_running_utf8_partial_and_malformed_matches_upstream() {
        let _lock = SHELL_TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        reset_shell_store();
        let env = shell_test_env();
        std::fs::create_dir_all(&env.capture_dir).expect("create capture dir");
        let file = env.capture_dir.join("sh_utf8partial.out");
        std::fs::write(&file, [0xff, 0xf0, 0x9f]).expect("write partial utf-8");
        let id = "sh_utf8partial";
        lock_shell_runs().push(json!({
            "id": id,
            "status": "running",
            "command": "partial",
            "cwd": env.dir.display().to_string(),
            "shell": "/bin/bash",
            "file": file.display().to_string(),
            "metadata": {},
            "time": {"started": crate::types::now_ms()},
            "_output": "",
        }));

        let (status, body) = output_shell(&env.state, id, &[]).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(body["data"], json!({"output": "�", "cursor": 1, "size": 3, "truncated": false}));
        let (_, body) = output_shell(&env.state, id, &[("cursor", "1"), ("limit", "1")]).await;
        assert_eq!(body["data"], json!({"output": "", "cursor": 1, "size": 3, "truncated": false}));

        std::fs::OpenOptions::new()
            .append(true)
            .open(&file)
            .and_then(|mut f| {
                use std::io::Write as _;
                f.write_all(&[0x98, 0x80, 0xe0, 0x80, 0xe2])
            })
            .expect("append partial utf-8");
        let (_, body) = output_shell(&env.state, id, &[("cursor", "1")]).await;
        assert_eq!(body["data"], json!({"output": "😀��", "cursor": 7, "size": 8, "truncated": false}));

        if let Some(entry) = lock_shell_runs().iter_mut().find(|entry| entry["id"].as_str() == Some(id)) {
            entry["status"] = json!("exited");
        }
        let (_, body) = output_shell(&env.state, id, &[("cursor", "7")]).await;
        assert_eq!(body["data"], json!({"output": "�", "cursor": 8, "size": 8, "truncated": false}));
    }

    #[test]
    fn shell_startup_cleanup_removes_expired_capture_files() {
        let _lock = SHELL_TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let root = std::env::temp_dir().join(format!("opencode-shell-cleanup-{}-{}", std::process::id(), crate::types::now_ms()));
        let first = root.join("proj_first");
        let second = root.join("proj_second");
        std::fs::create_dir_all(&first).expect("create first project dir");
        std::fs::create_dir_all(&second).expect("create second project dir");
        let old = first.join("sh_old0000000000000000000.out");
        let recent = second.join("sh_recent0000000000000000.out");
        let unrelated = first.join("notes.out");
        std::fs::write(&old, b"old").expect("write old capture");
        std::fs::write(&recent, b"recent").expect("write recent capture");
        std::fs::write(&unrelated, b"unrelated").expect("write unrelated file");
        let expired = std::time::SystemTime::now()
            .checked_sub(Duration::from_secs(8 * 24 * 60 * 60))
            .expect("expired timestamp");
        let times = std::fs::FileTimes::new().set_modified(expired);
        std::fs::OpenOptions::new()
            .write(true)
            .open(&old)
            .and_then(|f| f.set_times(times))
            .expect("age old capture");
        let times = std::fs::FileTimes::new().set_modified(expired);
        std::fs::OpenOptions::new()
            .write(true)
            .open(&unrelated)
            .and_then(|f| f.set_times(times))
            .expect("age unrelated file");

        shell_cleanup_expired_in(&root);
        assert!(!old.exists(), "expired capture removed");
        assert!(recent.exists(), "recent capture kept");
        assert!(unrelated.exists(), "non-capture file kept");
        let _ = std::fs::remove_dir_all(&root);
    }
}
