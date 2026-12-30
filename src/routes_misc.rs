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
    let mut inventory: Vec<Value> = crate::builtin_plugins::BUILTIN_PLUGIN_PRE
        .iter()
        .map(|id| {
            json!({
                "id": id,
                "source": {"type": "builtin"},
                "features": {"server": true},
                "state": {"status": "active"},
            })
        })
        .collect();
    for plugin in crate::plugin_rpc::loaded_plugins(location) {
        let mut features = serde_json::Map::new();
        features.insert("server".to_string(), json!(true));
        features.insert("rpc".to_string(), json!(true));
        if plugin.gui_manifest.is_some() {
            features.insert("gui".to_string(), json!(true));
        }
        inventory.push(json!({
            "id": plugin.id,
            "source": {"type": "local", "path": plugin.source_path.display().to_string()},
            "features": Value::Object(features),
            "state": {"status": "active"},
        }));
    }
    inventory.extend(crate::builtin_plugins::BUILTIN_PLUGIN_POST.iter().map(|id| {
        json!({
            "id": id,
            "source": {"type": "builtin"},
            "features": {"server": true},
            "state": {"status": "active"},
        })
    }));
    for failure in crate::plugin_rpc::failed_plugins(location) {
        let mut state = serde_json::Map::new();
        state.insert("status".to_string(), json!("failed"));
        state.insert("error".to_string(), json!(failure.error));
        if let Some(ref_id) = failure.ref_id {
            state.insert("ref".to_string(), json!(ref_id));
        }
        let mut entry = serde_json::Map::new();
        if let Some(id) = failure.id {
            entry.insert("id".to_string(), json!(id));
        }
        entry.insert(
            "source".to_string(),
            json!({"type": "local", "path": failure.source_path.display().to_string()}),
        );
        entry.insert("features".to_string(), json!({"server": true}));
        entry.insert("state".to_string(), Value::Object(state));
        inventory.push(Value::Object(entry));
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
    let include = match crate::query_one(&pairs, "include").as_deref() {
        None => None,
        Some("files") => Some("files"),
        Some(_) => {
            return payload_error("include must be one of: files").into_response();
        }
    };
    let client_revision = crate::query_one(&pairs, "revision");
    match crate::plugin_rpc::gui_bundle(&directory, &id, include == Some("files"), client_revision.as_deref()) {
        crate::plugin_rpc::GuiBundleLookup::Found {
            directory: gui_dir,
            manifest,
            revision,
            options,
            files,
            files_error,
        } => {
            let mut data = serde_json::Map::new();
            data.insert("directory".to_string(), json!(gui_dir));
            data.insert("manifest".to_string(), json!(manifest));
            data.insert("revision".to_string(), json!(revision));
            data.insert("options".to_string(), options);
            if let Some(files) = files {
                data.insert(
                    "files".to_string(),
                    Value::Array(
                        files
                            .into_iter()
                            .map(|file| json!({"path": file.path, "content": file.content}))
                            .collect(),
                    ),
                );
            }
            if let Some(error) = files_error {
                data.insert("filesError".to_string(), json!(error));
            }
            Json(located(&directory, Value::Object(data))).into_response()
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
/// Whether a stored active credential for `provider` is a usable voice
/// connection (upstream `findConnection`, `voice.ts:67-73`): key-type
/// credentials always count; OAuth counts only where the caller allows it
/// (the hosted OpenCode connection for `openai-live`).
fn voice_stored_connection(provider: &str, allow_oauth: bool) -> bool {
    let Some(entry) = active_credential_entry(provider) else {
        return false;
    };
    let raw = entry.get("value").unwrap_or(&entry);
    let value = match raw {
        Value::String(text) => match serde_json::from_str::<Value>(text) {
            Ok(parsed) => parsed,
            Err(_) => json!({"type": "key", "key": text}),
        },
        other => other.clone(),
    };
    let ty = value.get("type").and_then(Value::as_str).unwrap_or("");
    (ty == "key" || (allow_oauth && ty == "oauth")) && crate::providers::credential_entry_secret(&entry).is_some()
}

fn voice_env_connection(vars: &[&str]) -> bool {
    vars.iter().any(|var| std::env::var(var).is_ok_and(|value| !value.is_empty()))
}

fn voice_connection(provider: &str, env_vars: &[&str], allow_oauth: bool) -> bool {
    voice_stored_connection(provider, allow_oauth) || voice_env_connection(env_vars)
}

struct VoiceEngineSpec {
    id: &'static str,
    provider: &'static str,
    api: &'static str,
    transports: &'static [&'static str],
}

/// Upstream `Realtime.engines` order (`packages/ai/src/experimental/realtime.ts`):
/// one entry list per engine, filtered to voices speaking its API.
const VOICE_ENGINES: [VoiceEngineSpec; 4] = [
    VoiceEngineSpec {
        id: "openai-live",
        provider: "openai",
        api: "live",
        transports: &["webrtc"],
    },
    VoiceEngineSpec {
        id: "openai-realtime",
        provider: "openai",
        api: "realtime",
        transports: &["webrtc", "websocket"],
    },
    VoiceEngineSpec {
        id: "xai-realtime",
        provider: "xai",
        api: "realtime",
        transports: &["websocket"],
    },
    VoiceEngineSpec {
        id: "gemini-live",
        provider: "google",
        api: "bidi-generate-content",
        transports: &["websocket"],
    },
];

fn voice_entry(model: &str, name: &str, engine: &VoiceEngineSpec, provider: &str, available: bool) -> Value {
    json!({
        "model": model,
        "name": name,
        "engine": engine.id,
        "provider": provider,
        "transports": engine.transports,
        "available": available,
    })
}

fn voice_provider_connection(provider: &str) -> bool {
    match provider {
        "opencode" => voice_connection("opencode", &["OPENCODE_API_KEY"], true),
        "openai" => voice_connection("openai", &["OPENAI_API_KEY"], false),
        "xai" => voice_connection("xai", &["XAI_API_KEY"], false),
        "google" | "google-vertex" => voice_connection(
            provider,
            &["GOOGLE_API_KEY", "GOOGLE_GENERATIVE_AI_API_KEY", "GEMINI_API_KEY"],
            false,
        ),
        other => voice_connection(other, &[], false),
    }
}

fn config_str_field<'a>(value: &'a Value, key: &str) -> Option<&'a str> {
    value.get(key).and_then(Value::as_str).filter(|text| !text.is_empty())
}

/// Configured realtime models (`realtime.protocol` on a provider model) from
/// the request location's merged config, mirroring upstream `Voice.offered`
/// custom entries. Returns `(engine index, entry JSON, available)`.
fn config_realtime_voice_entries(cfg: &Value) -> Vec<(usize, Value, bool)> {
    let mut out: Vec<(usize, Value, bool)> = Vec::new();
    for section in ["providers", "provider"] {
        let Some(providers) = cfg.get(section).and_then(Value::as_object) else {
            continue;
        };
        for (provider_id, provider) in providers {
            if provider_id.is_empty() || !provider.is_object() {
                continue;
            }
            let Some(raw_models) = provider.get("models") else {
                continue;
            };
            let entries: Vec<(Option<&str>, &Value)> = match raw_models {
                Value::Object(map) => map.iter().map(|(key, model)| (Some(key.as_str()), model)).collect(),
                Value::Array(items) => items.iter().map(|model| (None, model)).collect(),
                _ => continue,
            };
            for (key, raw) in entries {
                if !raw.is_object() {
                    continue;
                }
                let Some(realtime) = raw.get("realtime").filter(|value| value.is_object()) else {
                    continue;
                };
                let Some(protocol) = config_str_field(realtime, "protocol") else {
                    continue;
                };
                let Some(engine_index) = VOICE_ENGINES.iter().position(|engine| engine.id == protocol) else {
                    continue;
                };
                let engine = &VOICE_ENGINES[engine_index];
                let transports: Vec<String> = realtime
                    .get("transports")
                    .and_then(Value::as_array)
                    .map(|items| {
                        items
                            .iter()
                            .filter_map(Value::as_str)
                            .filter(|transport| engine.transports.contains(transport))
                            .map(str::to_owned)
                            .collect()
                    })
                    .unwrap_or_else(|| engine.transports.iter().map(|value| (*value).to_owned()).collect());
                if transports.is_empty() {
                    continue;
                }
                let Some(id) = raw
                    .get("id")
                    .and_then(Value::as_str)
                    .filter(|value| !value.is_empty())
                    .or_else(|| raw.get("modelID").and_then(Value::as_str).filter(|value| !value.is_empty()))
                    .or_else(|| key.filter(|value| !value.is_empty()))
                    .map(str::to_owned)
                else {
                    continue;
                };
                let name = config_str_field(raw, "name").unwrap_or(&id).to_owned();
                let model_settings = raw.get("settings").filter(|value| value.is_object());
                let provider_settings = provider.get("settings").filter(|value| value.is_object());
                let base_url = model_settings
                    .and_then(|settings| config_str_field(settings, "baseURL").or_else(|| config_str_field(settings, "base_url")))
                    .or_else(|| config_str_field(raw, "baseURL").or_else(|| config_str_field(raw, "base_url")))
                    .or_else(|| {
                        provider_settings
                            .and_then(|settings| config_str_field(settings, "baseURL").or_else(|| config_str_field(settings, "base_url")))
                    })
                    .or_else(|| config_str_field(provider, "baseURL").or_else(|| config_str_field(provider, "base_url")));
                let configured_key = model_settings
                    .and_then(|settings| config_str_field(settings, "apiKey").or_else(|| config_str_field(settings, "api_key")))
                    .or_else(|| config_str_field(raw, "apiKey").or_else(|| config_str_field(raw, "api_key")))
                    .or_else(|| {
                        provider_settings
                            .and_then(|settings| config_str_field(settings, "apiKey").or_else(|| config_str_field(settings, "api_key")))
                    })
                    .or_else(|| config_str_field(provider, "apiKey").or_else(|| config_str_field(provider, "api_key")));
                let auth = config_str_field(realtime, "auth").unwrap_or("ephemeral");
                let has_endpoint = provider_id == engine.provider || base_url.is_some();
                let has_credential =
                    auth == "none" || configured_key.is_some() || (voice_provider_connection(provider_id) && auth != "direct");
                let available = has_endpoint && has_credential;
                let entry = json!({
                    "model": format!("{provider_id}/{id}"),
                    "name": name,
                    "engine": engine.id,
                    "provider": provider_id,
                    "transports": transports,
                    "available": available,
                });
                out.push((engine_index, entry, available));
            }
        }
    }
    out
}

async fn voice_models(
    State(s): State<crate::AppState>,
    axum::extract::RawQuery(raw): axum::extract::RawQuery,
    headers: HeaderMap,
) -> impl IntoResponse {
    // Fake-service seam (`voice.test.ts`): protocol success for this route
    // is bare `{data}` with no location sibling (exact-body assertion
    // upstream), unlike the native located envelope below.
    if let Some(over) = voice_override() {
        if let Some(error) = over.get("modelsError") {
            let tag = error.get("tag").and_then(Value::as_str).unwrap_or("");
            let message = error.get("message").and_then(Value::as_str).unwrap_or("voice request failed");
            let service = error.get("service").and_then(Value::as_str);
            return voice_failure_response(tag, message, service);
        }
        if let Some(models) = over.get("models") {
            return Json(json!({"data": models})).into_response();
        }
    }
    // Voice discovery resolves in the request's workspace location (v2.6):
    // query `location[directory]` / `x-opencode-directory` selects the
    // config merged into the offered realtime models, and errors map to
    // LocationNotFound before provider discovery.
    let pairs = crate::parse_raw_query(raw.as_deref().unwrap_or(""));
    let dir = crate::request_dir(&s, &pairs, &headers);
    if let Some(gate) = crate::loc_gate(&dir) {
        return gate;
    }
    // Upstream core `voice.ts` `source()`/`offered()`/`models()`:
    // each engine's voices come from the models.dev snapshot, filtered to
    // the API that engine speaks (`live`, `realtime`,
    // `bidi-generate-content`). Without a provider connection they list
    // unavailable sorted by `releaseDate` newest first; with a connection
    // they list the enabled realtime models the model service offers,
    // newest first (config models override snapshot entries). Custom
    // realtime models (`realtime.protocol`) come first when available and
    // last when not. An engine is available when its provider has a
    // connection (active stored credential first, then a non-empty env var);
    // `openai-live` additionally falls back to the hosted OpenCode Console
    // connection (key or OAuth sign-in), which also becomes the entry's
    // provider. `default` is the first available model, omitted when none is.
    let openai_conn = voice_connection("openai", &["OPENAI_API_KEY"], false);
    let hosted_conn = voice_connection("opencode", &["OPENCODE_API_KEY"], true);
    let xai_conn = voice_connection("xai", &["XAI_API_KEY"], false);
    let google_conn = voice_connection(
        "google",
        &["GOOGLE_API_KEY", "GOOGLE_GENERATIVE_AI_API_KEY", "GEMINI_API_KEY"],
        false,
    );
    let catalog = crate::catalog::voices_snapshot();
    let location_config = crate::config::load(&dir).raw;
    let custom = config_realtime_voice_entries(&location_config);
    let location_models = crate::catalog::config_models(&location_config);
    let registry_models_owned = if location_models.is_empty() {
        s.registry.models_snapshot()
    } else {
        crate::catalog::merge_models(s.registry.models_snapshot(), location_models)
    };
    let registry_models: &[crate::types::ModelInfo] = &registry_models_owned;

    struct VoiceOffer {
        voice_id: String,
        model: String,
        name: String,
        release_date: String,
        enabled: bool,
    }

    let mut entries: Vec<Value> = custom
        .iter()
        .filter(|(_, _, available)| *available)
        .map(|(_, entry, _)| entry.clone())
        .collect();
    for engine in &VOICE_ENGINES {
        let (found, provider) = match engine.id {
            "openai-live" => {
                if openai_conn {
                    (true, "openai")
                } else if hosted_conn {
                    (true, "opencode")
                } else {
                    (false, "openai")
                }
            }
            "openai-realtime" => (openai_conn, "openai"),
            "xai-realtime" => (xai_conn, "xai"),
            "gemini-live" => (google_conn, "google"),
            _ => (false, engine.provider),
        };
        let voices: Vec<&crate::catalog::VoiceInfo> = catalog
            .get(provider)
            .map(|list| list.iter().filter(|voice| voice.api == engine.api).collect())
            .unwrap_or_default();
        if !found {
            let mut sorted = voices;
            sorted.sort_by(|left, right| right.release_date.cmp(&left.release_date));
            for voice in sorted {
                entries.push(voice_entry(&voice.id, &voice.name, engine, provider, false));
            }
            continue;
        }
        let mut offers: Vec<VoiceOffer> = voices
            .iter()
            .map(|voice| VoiceOffer {
                voice_id: voice.id.clone(),
                model: voice.id.clone(),
                name: voice.name.clone(),
                release_date: voice.release_date.clone(),
                enabled: true,
            })
            .collect();
        // Config models merged for this location override snapshot
        // entries (including enabled:false hiding a voice while connected),
        // but only models whose modelID is a models.dev voice qualify.
        for model in registry_models {
            if model.provider_id != provider || model.model_type != "realtime" {
                continue;
            }
            let Some(voice) = voices.iter().find(|voice| voice.id == model.model_id) else {
                continue;
            };
            if let Some(offer) = offers.iter_mut().find(|offer| offer.voice_id == voice.id) {
                offer.model = model.id.clone();
                offer.name = model.name.clone();
                offer.enabled = model.enabled;
            } else {
                offers.push(VoiceOffer {
                    voice_id: voice.id.clone(),
                    model: model.id.clone(),
                    name: model.name.clone(),
                    release_date: voice.release_date.clone(),
                    enabled: model.enabled,
                });
            }
        }
        offers.retain(|offer| offer.enabled && voices.iter().any(|voice| voice.id == offer.voice_id));
        offers.sort_by(|left, right| right.release_date.cmp(&left.release_date));
        for offer in offers {
            entries.push(voice_entry(&offer.model, &offer.name, engine, provider, true));
        }
    }
    entries.extend(
        custom
            .iter()
            .filter(|(_, _, available)| !*available)
            .map(|(_, entry, _)| entry.clone()),
    );
    let default = entries
        .iter()
        .find(|entry| entry.get("available").and_then(Value::as_bool) == Some(true))
        .and_then(|entry| entry.get("model").and_then(Value::as_str))
        .map(str::to_owned);
    let mut data = json!({"models": entries});
    if let Some(default) = default
        && let Some(object) = data.as_object_mut()
    {
        object.insert("default".to_owned(), json!(default));
    }
    Json(located(&dir, data)).into_response()
}
/// Active stored credential entry for an integration (used by websearch
/// providers to resolve keys and account-scoped `integration.use` policy).
/// Active credentials win; if no entry carries an `active` flag (older
/// in-memory fixtures), fall back to the newest matching entry.
/// Upstream MCP integration/method id (`mcp_` + first 16 hex chars of
/// sha1(name + NUL + url)).
pub(crate) fn mcp_integration_id(name: &str, url: &str) -> String {
    use sha1::{Digest as _, Sha1};
    let mut hasher = Sha1::new();
    hasher.update(format!("{name}\u{0}{url}").as_bytes());
    let digest = hasher.finalize();
    let mut hex = String::with_capacity(40);
    for byte in digest {
        hex.push_str(&format!("{byte:02x}"));
    }
    format!("mcp_{}", &hex[..16])
}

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
    // Upstream test service replacement seam (`usage.test.ts`): the shim
    // reports the injected UsageLimits outcome; Rust owns the wire mapping.
    if let Some(over) = usage_override() {
        match over.get("mode").and_then(Value::as_str) {
            Some("limits") => {
                return Json(located(&s.directory, over.get("data").cloned().unwrap_or(Value::Null))).into_response();
            }
            Some("null") => return Json(located(&s.directory, Value::Null)).into_response(),
            Some("unavailable") => {
                let message = over.get("message").and_then(Value::as_str).unwrap_or("Usage limits unavailable");
                let (status, body) = crate::providers::usage_unavailable_wire(message);
                return (StatusCode::from_u16(status).unwrap_or(StatusCode::SERVICE_UNAVAILABLE), Json(body)).into_response();
            }
            _ => {}
        }
    }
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
async fn migration_status() -> Json<Value> {
    Json(json!({"status": "completed"}))
}
async fn debug_locations() -> Json<Value> {
    crate::location_tracker::register(&crate::config::resolved_global_config_dir().display().to_string());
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
static MCP_SERVERS: Mutex<Vec<Value>> = Mutex::new(Vec::new());
/// In-memory shell records (local and machine). Terminal entries are bounded
/// at 25 (oldest exit evicted, capture file removed); running entries are
/// never evicted. Limitation vs upstream: Rust has no shell process daemon, so
/// running/retained exited shells do not survive a server restart; expired
/// capture files (7 days) are swept at startup.
static SHELL_RUNS: Mutex<Vec<Value>> = Mutex::new(Vec::new());
static HEAP_LOCK: Mutex<()> = Mutex::new(());

/// Env-gated upstream-test service overrides (`OPENCODE_RUST_TEST_SEAMS=1`).
/// The upstream shim turns in-process `Generate`/`UsageLimits` Effect
/// replacements into these override records; Rust routes own the resulting
/// HTTP status/body/error shapes and encoding/decoding failures.
static GENERATE_OVERRIDE: Mutex<Option<Value>> = Mutex::new(None);
static USAGE_OVERRIDE: Mutex<Option<Value>> = Mutex::new(None);

pub(crate) fn set_generate_override(value: Option<Value>) {
    *GENERATE_OVERRIDE.lock().unwrap_or_else(|e| e.into_inner()) = value;
}

pub(crate) fn generate_override() -> Option<Value> {
    GENERATE_OVERRIDE.lock().unwrap_or_else(|e| e.into_inner()).clone()
}

static VIDEO_OVERRIDE: Mutex<Option<Value>> = Mutex::new(None);

pub(crate) fn set_video_override(value: Option<Value>) {
    *VIDEO_OVERRIDE.lock().unwrap_or_else(|e| e.into_inner()) = value;
}

pub(crate) fn video_override() -> Option<Value> {
    VIDEO_OVERRIDE.lock().unwrap_or_else(|e| e.into_inner()).clone()
}

static VOICE_OVERRIDE: Mutex<Option<Value>> = Mutex::new(None);

pub(crate) fn set_voice_override(value: Option<Value>) {
    *VOICE_OVERRIDE.lock().unwrap_or_else(|e| e.into_inner()) = value;
}

pub(crate) fn voice_override() -> Option<Value> {
    VOICE_OVERRIDE.lock().unwrap_or_else(|e| e.into_inner()).clone()
}

/// Map an injected fake Voice failure (`Voice.*Error` tag/message/service)
/// to the upstream handler wire shape: `*Unavailable*` -> 503
/// `ServiceUnavailableError`, anything else -> 400 `InvalidRequestError`.
pub(crate) fn voice_failure_response(tag: &str, message: &str, service: Option<&str>) -> axum::response::Response {
    if tag.contains("Unavailable") {
        err_status(
            StatusCode::SERVICE_UNAVAILABLE,
            crate::types::err_body(
                "ServiceUnavailableError",
                message,
                vec![("service", json!(service.unwrap_or("voice")))],
            ),
        )
    } else {
        err_status(
            StatusCode::BAD_REQUEST,
            crate::types::err_body("InvalidRequestError", message, Vec::new()),
        )
    }
}

/// Per-request job snapshot reported by the shim for injected TS
/// `Job.Service` jobs (see `shim_job_override`): consumed once by the next
/// `GET /api/experimental/job`, so a failed seam POST can never serve a
/// stale snapshot.
pub(crate) enum JobOverride {
    Snapshot(Vec<crate::job::JobInfo>),
    Failure,
}

static JOB_OVERRIDE: Mutex<Option<JobOverride>> = Mutex::new(None);

pub(crate) fn set_job_override(value: Option<JobOverride>) {
    *JOB_OVERRIDE.lock().unwrap_or_else(|e| e.into_inner()) = value;
}

pub(crate) fn take_job_override() -> Option<JobOverride> {
    JOB_OVERRIDE.lock().unwrap_or_else(|e| e.into_inner()).take()
}

/// Per-request VCS provider outcome reported by the shim for injected
/// SdkPlugins providers (`vcs.test.ts` fake legs): consumed once by the
/// next matching `vcs_init`/`vcs_base` request. Raw seam JSON is stored
/// verbatim; handlers interpret `mode` ("init" | "base").
static VCS_OVERRIDE: Mutex<Option<Value>> = Mutex::new(None);

pub(crate) fn set_vcs_override(value: Option<Value>) {
    *VCS_OVERRIDE.lock().unwrap_or_else(|e| e.into_inner()) = value;
}

pub(crate) fn take_vcs_override() -> Option<Value> {
    VCS_OVERRIDE.lock().unwrap_or_else(|e| e.into_inner()).take()
}

/// Per-request RPC handler outcome reported by the shim for in-memory
/// SdkPlugins `ctx.rpc.register` captures (`rpc-handler-errors.test.ts`):
/// peeked by the next matching `rpc_plugin_dispatch`, consumed on match.
static RPC_OVERRIDE: Mutex<Option<Value>> = Mutex::new(None);

pub(crate) fn set_rpc_override(value: Option<Value>) {
    *RPC_OVERRIDE.lock().unwrap_or_else(|e| e.into_inner()) = value;
}

pub(crate) fn rpc_override() -> Option<Value> {
    RPC_OVERRIDE.lock().unwrap_or_else(|e| e.into_inner()).clone()
}

pub(crate) fn clear_rpc_override() {
    *RPC_OVERRIDE.lock().unwrap_or_else(|e| e.into_inner()) = None;
}

/// Seam-only `Status.make()` instances (service-status.test.ts): each id
/// maps to an independent Rust `SharedServiceStatus` state machine.
pub(crate) static SERVICE_STATUS_INSTANCES: std::sync::LazyLock<Mutex<HashMap<String, crate::service_status::SharedServiceStatus>>> =
    std::sync::LazyLock::new(|| Mutex::new(HashMap::new()));

/// TEMP-shadow arm for `sessions` reads (`defect-response.test.ts` leg 2),
/// set only via the env-gated defect seam.
pub(crate) static DEFECT_SHADOW_SESSIONS: Mutex<bool> = Mutex::new(false);

pub(crate) fn defect_shadow_sessions() -> bool {
    *DEFECT_SHADOW_SESSIONS.lock().unwrap_or_else(|e| e.into_inner())
}

pub(crate) fn set_defect_shadow_sessions(value: bool) {
    *DEFECT_SHADOW_SESSIONS.lock().unwrap_or_else(|e| e.into_inner()) = value;
}

/// One-shot armed session-log mid-stream failure (test seam): the next
/// `session_log` read for this session emits the reserved SSE failure
/// event instead of `log.synced`, then disarms.
pub(crate) static SESSION_LOG_FAILURE: Mutex<Option<(String, String)>> = Mutex::new(None);

pub(crate) fn arm_session_log_failure(session_id: &str, message: &str) {
    *SESSION_LOG_FAILURE.lock().unwrap_or_else(|e| e.into_inner()) = Some((session_id.to_string(), message.to_string()));
}

pub(crate) fn take_session_log_failure(session_id: &str) -> Option<String> {
    let mut guard = SESSION_LOG_FAILURE.lock().unwrap_or_else(|e| e.into_inner());
    match guard.as_ref() {
        Some((armed_id, _)) if armed_id == session_id => guard.take().map(|(_, message)| message),
        _ => None,
    }
}

pub(crate) fn set_usage_override(value: Option<Value>) {
    *USAGE_OVERRIDE.lock().unwrap_or_else(|e| e.into_inner()) = value;
}

pub(crate) fn usage_override() -> Option<Value> {
    USAGE_OVERRIDE.lock().unwrap_or_else(|e| e.into_inner()).clone()
}

macro_rules! lock_store {
    ($name:ident, $store:ident) => {
        pub(crate) fn $name() -> MutexGuard<'static, Vec<Value>> {
            $store.lock().unwrap_or_else(|e| e.into_inner())
        }
    };
}
lock_store!(lock_permission_requests, PERMISSION_REQUESTS);
lock_store!(lock_saved_permissions, SAVED_PERMISSIONS);
lock_store!(lock_forms, FORM_REQUESTS);
lock_store!(lock_automations, AUTOMATIONS);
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
const MAX_DURATION_MS: i64 = 100 * 365 * 86_400_000;

fn duration_ms_component(value: f64, mult: f64) -> Option<i64> {
    if !value.is_finite() || value < 0.0 {
        return None;
    }
    let ms = value * mult;
    if !ms.is_finite() || ms > MAX_DURATION_MS as f64 {
        return None;
    }
    Some(ms as i64)
}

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
                total = total.checked_add(duration_ms_component(v, mult)?)?;
                if total > MAX_DURATION_MS {
                    return None;
                }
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
        return duration_ms_component(v, mult as f64);
    }
    while let Some(tok) = tokens.next() {
        let v: f64 = tok.parse().ok()?;
        let u = tokens.next()?;
        let mult = unit_ms(u)?;
        total = total.checked_add(duration_ms_component(v, mult as f64)?)?;
        if total > MAX_DURATION_MS {
            return None;
        }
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
            return now.checked_add(delay);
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
    let docs = crate::config::policy_documents_shared(directory);
    policy_match_effect_in_documents(&docs, action, resource)
}

/// [`policy_match_effect`] against already-loaded raw policy documents, for
/// callers evaluating several actions/resources in one request without
/// re-walking and re-parsing every config file each time.
pub(crate) fn policy_match_effect_in_documents(docs: &[Value], action: &str, resource: &str) -> Option<String> {
    policy_match_effect_in_documents_with_aliases(docs, action, resource, None)
}

/// Like [`policy_match_effect_in_documents`], matching each rule against the
/// resource and any extra candidate forms (relative file paths resolved to
/// absolute aliases, upstream `PermissionPolicy.candidates`).
pub(crate) fn policy_match_effect_in_documents_with_aliases(
    docs: &[Value],
    action: &str,
    resource: &str,
    aliases: Option<&dyn Fn(&str) -> Vec<String>>,
) -> Option<String> {
    let candidates = crate::permission_policy::candidate_resources(resource, aliases);
    for doc in docs {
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
                if candidates.iter().any(|candidate| glob_match(rule_resource, candidate)) {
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

/// Upstream `ManagedPolicy.opaqueShellDenied`: for an unanalyzable shell
/// command, true when the earliest-loaded policy document with a broad shell
/// rule (`*` / `shell:*` allow, or `*` / any `shell:`-prefixed rule) ends on
/// a deny for `action`.
pub(crate) fn opaque_shell_denied(directory: &str, action: &str) -> bool {
    let docs = crate::config::policy_documents_shared(directory);
    opaque_shell_denied_in_documents(&docs, action)
}

/// [`opaque_shell_denied`] against already-loaded raw policy documents.
pub(crate) fn opaque_shell_denied_in_documents(docs: &[Value], action: &str) -> bool {
    for doc in docs.iter() {
        let mut matched: Option<String> = None;
        for section in [doc.pointer("/experimental/policies"), doc.get("policies")] {
            let Some(rules) = section.and_then(|v| v.as_array()) else {
                continue;
            };
            for rule in rules {
                if rule.get("action").and_then(Value::as_str) != Some(action) {
                    continue;
                }
                let Some(resource) = rule.get("resource").and_then(Value::as_str) else {
                    continue;
                };
                let Some(effect) = rule.get("effect").and_then(Value::as_str) else {
                    continue;
                };
                let broad = if effect == "allow" {
                    resource == "*" || resource == "shell:*"
                } else {
                    resource == "*" || resource.starts_with("shell:")
                };
                if broad {
                    matched = Some(effect.to_owned());
                }
            }
        }
        if let Some(effect) = matched {
            return effect == "deny";
        }
    }
    false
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
    // Fetch-bridge console probe (env-gated test seam +
    // `fetch-option.test.ts`): when outbound delegation is configured, the
    // console config fetch routes through the embedder fetch. Outcome is
    // deliberately ignored here (credential creation already succeeded).
    if crate::fetch_bridge::enabled() {
        if let (Some(server), Some(key)) = (
            body.pointer("/value/metadata/server")
                .and_then(Value::as_str)
                .filter(|v| !v.is_empty()),
            body.pointer("/value/key").and_then(Value::as_str).filter(|v| !v.is_empty()),
        ) {
            let url = format!("{}/api/v2/config", server.trim_end_matches('/'));
            let headers = vec![
                ("authorization".to_string(), format!("Bearer {key}")),
                ("accept".to_string(), "application/json".to_string()),
            ];
            let _ = crate::fetch_bridge::outbound_fetch("GET", &url, &headers, &[], std::time::Duration::from_secs(5)).await;
        }
    }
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
    let payload_error = |message: &str| {
        err_status(
            StatusCode::BAD_REQUEST,
            crate::types::err_body("InvalidRequestError", message, vec![("kind", json!("Payload"))]),
        )
        .into_response()
    };
    let patch: Value = match serde_json::from_slice(&body) {
        Ok(value) => value,
        Err(_) => return payload_error("request body must be valid JSON"),
    };
    let Some(object) = patch.as_object() else {
        return payload_error("credential patch must be a JSON object");
    };
    if !object.get("label").is_some_and(Value::is_string) {
        return payload_error("label is required and must be a string");
    }
    if object.keys().any(|key| key != "label") {
        return payload_error("unknown field in credential patch");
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

// Domain modules split from the former monolithic route file.
pub(crate) use crate::session::base64_decode;
mod filesystem;
pub(crate) use filesystem::*;
mod permissions;
pub(crate) use permissions::*;
mod config_patch;
pub(crate) use config_patch::*;
mod automation;
pub(crate) use automation::*;
mod env_heap;
pub(crate) use env_heap::*;
mod mcp_routes;
pub(crate) use mcp_routes::*;
mod media;
pub(crate) use media::*;
mod pty_routes;
pub(crate) use pty_routes::*;
mod integrations;
pub(crate) use integrations::*;
mod vcs;
pub(crate) use vcs::*;
mod forms;
pub(crate) use forms::*;
mod artifact;
pub(crate) use artifact::*;
mod machines;
pub(crate) use machines::*;
mod sessions;
pub(crate) use sessions::*;
mod session_asset;
pub(crate) use session_asset::*;
pub(crate) mod codemode;
pub(crate) use codemode::codemode_host_fetch;
pub(crate) use codemode::*;

pub fn router() -> Router<crate::AppState> {
    let mut router = Router::new()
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
        .route("/api/experimental/session/{sessionID}/asset", get(session_asset_list))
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
        .route(
            "/api/experimental/session/{sessionID}/side",
            get(session_side_list).post(session_side_create),
        )
        .route("/api/experimental/session/{sessionID}/side/metadata", get(session_side_metadata))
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
        .route("/api/experimental/generate/transcription", post(generate_transcription_handler))
        .route("/api/experimental/generate/speech", post(generate_speech_handler))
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
            get(automation_get).delete(automation_delete).patch(automation_update),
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
        .route(
            "/api/experimental/integration/wellknown",
            get(integration_wellknown_get).post(integration_wellknown),
        )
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
        .route("/api/debug/heap-dump", post(heap_dump));
    if crate::types::env_var_compat("OPENCODE_RUST_TEST_SEAMS").is_ok_and(|v| v == "1") {
        router = router.merge(artifact::test_seam_router());
    }
    router
}

#[cfg(test)]
mod tests;
