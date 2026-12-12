#![forbid(unsafe_code)]
mod catalog;
mod config;
mod events;
mod location_tracker;
mod machine;
mod oauth_callback;
mod pairing;
mod providers;
mod pty_ws;
mod routes_misc;
mod session;
mod space;
mod storage;
mod tools;
mod types;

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

pub fn http_client() -> reqwest::Client {
    reqwest::Client::builder()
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
    /// Serialized full model list (built once; avoids cloning the whole
    /// catalog per request).
    pub models_json: Arc<std::sync::RwLock<String>>,
    pub pty_hub: Arc<pty_ws::PtyHub>,
    pub pty_tickets: Arc<pty_ws::TicketStore>,
    pub pty_persistent: Arc<pty_ws::PersistentPtyHub>,
    pub space_store: Arc<space::SpaceStore>,
    pub password: Option<String>,
    pub pairing: Arc<pairing::PairingStore>,
}

fn located<T: serde::Serialize>(dir: &str, data: T) -> Json<Value> {
    Json(json!({
        "location": {"directory": dir},
        "data": serde_json::to_value(data).unwrap_or(Value::Null)
    }))
}


async fn pair_create(State(s): State<AppState>) -> Json<Value> {
    Json(s.pairing.create())
}

async fn pair_connect(State(s): State<AppState>, Path(code): Path<String>) -> impl IntoResponse {
    match s.pairing.redeem(&code) {
        Ok(session) => Json(session).into_response(),
        Err(e) if e == pairing::ERR_ALREADY_REDEEMED => (
            StatusCode::FORBIDDEN,
            Json(crate::types::err_body("ForbiddenError", "pairing code already redeemed", vec![])),
        ).into_response(),
        Err(e) if e == pairing::ERR_EXPIRED_CODE => (
            StatusCode::UNAUTHORIZED,
            Json(crate::types::err_body("UnauthorizedError", "Authentication required", vec![])),
        ).into_response(),
        Err(e) => (
            StatusCode::BAD_REQUEST,
            Json(crate::types::err_body("InvalidRequestError", &e, vec![])),
        ).into_response(),
    }
}

async fn info(State(_s): State<AppState>) -> Json<Value> {
    let port = std::env::var("OPENCODE_RUST_PORT").unwrap_or_else(|_| "4096".into());
    Json(json!({
        "version": std::env::var("OPENCODE_RUST_VERSION").ok().filter(|v| !v.is_empty()).unwrap_or_else(|| env!("CARGO_PKG_VERSION").to_string()),
        "pid": std::process::id(),
        "hostname": hostname(),
        "urls": [format!("http://127.0.0.1:{port}")],
        "paths": {"tmp": "/tmp/opencode"},
        "capabilities": {"persistentPty": true}
    }))
}

fn hostname() -> String {
    std::fs::read_to_string("/proc/sys/kernel/hostname")
        .map(|s| s.trim().to_string())
        .unwrap_or_else(|_| "localhost".into())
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
fn request_dir(s: &AppState, pairs: &[(String, String)], headers: &axum::http::HeaderMap) -> String {
    let dir = if query_one(pairs, "location[directory]").is_some_and(|v| !v.is_empty()) {
        config::resolve_location_dir(&s.directory, pairs)
    } else if let Some(h) = headers.get("x-opencode-directory").and_then(|v| v.to_str().ok()).filter(|v| !v.is_empty()) {
        let decoded = percent_decode_or_raw(h);
        config::resolve_location_dir(&s.directory, &[("location[directory]".to_string(), decoded)])
    } else {
        s.directory.clone()
    };
    location_tracker::register(&dir);
    dir
}

fn loc_gate(dir: &str) -> Option<axum::response::Response> {
    config::location_error(dir).map(|v| (StatusCode::NOT_FOUND, Json(v)).into_response())
}

async fn location(
    State(s): State<AppState>,
    axum::extract::RawQuery(raw): axum::extract::RawQuery,
    headers: axum::http::HeaderMap,
) -> impl IntoResponse {
    let pairs = parse_raw_query(raw.as_deref().unwrap_or(""));
    let dir = request_dir(&s, &pairs, &headers);
    if let Some(g) = loc_gate(&dir) { return g; }
    Json(json!({
        "directory": dir,
        "project": {"id":"global","directory":dir,"canonical":dir}
    })).into_response()
}

async fn location_reload(State(_s): State<AppState>) -> impl IntoResponse {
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

async fn list_models(
    State(s): State<AppState>,
    axum::extract::RawQuery(raw): axum::extract::RawQuery,
    headers: axum::http::HeaderMap,
) -> impl IntoResponse {
    let pairs = parse_raw_query(raw.as_deref().unwrap_or(""));
    let types = query_vals(&pairs, "types");
    let dir_holder = request_dir(&s, &pairs, &headers);
    let dir = dir_holder.as_str();
    if let Some(g) = loc_gate(dir) { return g; }
    if types.is_empty() && dir == s.directory {
        // Pre-serialized cache: per-request cost is a memcpy of the body.
        let body = s.models_json.read().map(|g| g.clone()).unwrap_or_default();
        return axum::response::Response::builder()
            .status(StatusCode::OK)
            .header("content-type", "application/json")
            .body(axum::body::Body::from(body.clone()))
            .unwrap_or_else(|_| StatusCode::INTERNAL_SERVER_ERROR.into_response());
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
    if let Some(g) = loc_gate(&dir) { return g; }
    let (pid, mid) = s.engine.default_model();
    match s.registry.model(&pid, &mid) {
        Some(m) => located(&dir, m).into_response(),
        None => located(&dir, s.registry.models_snapshot().first().cloned()).into_response(),
    }
}

async fn list_providers(
    State(s): State<AppState>,
    axum::extract::RawQuery(raw): axum::extract::RawQuery,
    headers: axum::http::HeaderMap,
) -> impl IntoResponse {
    let pairs = parse_raw_query(raw.as_deref().unwrap_or(""));
    let dir = request_dir(&s, &pairs, &headers);
    if let Some(g) = loc_gate(&dir) { return g; }
    located(&dir, s.registry.infos.clone()).into_response()
}

async fn get_provider(
    State(s): State<AppState>,
    Path(id): Path<String>,
    axum::extract::RawQuery(raw): axum::extract::RawQuery,
    headers: axum::http::HeaderMap,
) -> impl IntoResponse {
    let pairs = parse_raw_query(raw.as_deref().unwrap_or(""));
    let dir = request_dir(&s, &pairs, &headers);
    if let Some(g) = loc_gate(&dir) { return g; }
    match s.registry.infos.iter().find(|p| p.id == id) {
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
    if let Some(g) = loc_gate(&dir) { return g; }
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
                        if !perms.contains(rule) { perms.push(rule.clone()); }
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
    let dir = request_dir(&s, &pairs, &headers);
    if let Some(g) = loc_gate(&dir) { return g; }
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
    if let Some(g) = loc_gate(&dir) { return g; }
    let all = agents_for_dir(&s, &dir);
    let found = all.iter().find(|x| x.get("id").and_then(|v| v.as_str()) == Some(id.as_str())).cloned();
    Json(json!({"location":{"directory":dir},"data":found})).into_response()
}

async fn list_commands(
    State(s): State<AppState>,
    axum::extract::RawQuery(raw): axum::extract::RawQuery,
    headers: axum::http::HeaderMap,
) -> impl IntoResponse {
    let pairs = parse_raw_query(raw.as_deref().unwrap_or(""));
    let dir = request_dir(&s, &pairs, &headers);
    if let Some(g) = loc_gate(&dir) { return g; }
    located(&dir, config::discover_commands(&dir)).into_response()
}

async fn list_skills(
    State(s): State<AppState>,
    axum::extract::RawQuery(raw): axum::extract::RawQuery,
    headers: axum::http::HeaderMap,
) -> impl IntoResponse {
    let pairs = parse_raw_query(raw.as_deref().unwrap_or(""));
    let dir = request_dir(&s, &pairs, &headers);
    if let Some(g) = loc_gate(&dir) { return g; }
    located(&dir, config::discover_skills(&dir)).into_response()
}

async fn skill_file_route(State(s): State<AppState>, Path((skill_id, rel)): Path<(String, String)>) -> impl IntoResponse {
    let known = config::discover_skills(&s.directory)
        .iter()
        .any(|sk| sk.get("id").and_then(|v| v.as_str()) == Some(skill_id.as_str()));
    if !known {
        return (
            StatusCode::NOT_FOUND,
            Json(crate::types::not_found("SkillNotFoundError", "skill", &skill_id)),
        )
            .into_response();
    }
    match config::skill_file(&s.directory, &skill_id, &rel) {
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
    }
}

// ---- sessions ----

#[derive(serde::Deserialize, Default)]
#[serde(rename_all = "camelCase")]
struct CreateSession {
    agent: Option<String>,
    model: Option<Value>,
    title: Option<String>,
}

async fn create_session(State(s): State<AppState>, body: Option<Json<Value>>) -> impl IntoResponse {
    let b = body.map(|j| j.0).unwrap_or(json!({}));
    let input = session::CreateSessionInput {
        parent_id: b.get("parentID").and_then(|v| v.as_str()).map(|x| x.to_string()),
        location: b.get("location").cloned(),
        agent: b.get("agent").and_then(|v| v.as_str()).map(|x| x.to_string()),
        model: b.get("model").cloned(),
        title: b.get("title").and_then(|v| v.as_str()).map(|x| x.to_string()),
        metadata: b.get("metadata").cloned(),
        permissions: b.get("permissions").cloned(),
    };
    match s.engine.create_session_with(input) {
        Ok(info) => Json(json!({"data": crate::types::session_info_wire(&info)})).into_response(),
        Err(session::SessionError::NotFound(id)) => (
            StatusCode::NOT_FOUND,
            Json(json!({"_tag": "SessionNotFoundError", "sessionID": id})),
        )
            .into_response(),
        Err(e) => (StatusCode::BAD_REQUEST, Json(crate::types::invalid_request(&e.to_string()))).into_response(),
    }
}

async fn list_sessions(State(s): State<AppState>, axum::extract::RawQuery(raw): axum::extract::RawQuery) -> Json<Value> {
    let pairs = parse_raw_query(raw.as_deref().unwrap_or(""));
    let parent_raw = query_one(&pairs, "parentID");
    let parent = match parent_raw.as_deref() {
        None => session::ParentFilter::Any,
        Some("null") => session::ParentFilter::Root,
        Some(id) => session::ParentFilter::ChildrenOf(id),
    };
    let archived = match query_one(&pairs, "archived").as_deref() {
        Some("true") => Some(true),
        Some("false") => Some(false),
        _ => None,
    };
    Json(
        json!({"data": s.engine.list_filtered(parent, archived).iter().map(crate::types::session_info_wire).collect::<Vec<_>>(), "cursor": {"previous": null, "next": null}}),
    )
}

async fn get_session(State(s): State<AppState>, Path(id): Path<String>) -> impl IntoResponse {
    match s.engine.get(&id) {
        Some(v) => Json(json!({"data": crate::types::session_info_wire(&v)})).into_response(),
        None => (StatusCode::NOT_FOUND, Json(json!({"_tag":"SessionNotFoundError","sessionID":id}))).into_response(),
    }
}

async fn delete_session(State(s): State<AppState>, Path(id): Path<String>) -> impl IntoResponse {
    if s.engine.delete(&id) {
        routes_misc::purge_session_interactions(&id);
        StatusCode::NO_CONTENT.into_response()
    } else {
        (StatusCode::NOT_FOUND, Json(json!({"_tag":"SessionNotFoundError","sessionID":id}))).into_response()
    }
}

async fn patch_session(State(s): State<AppState>, Path(id): Path<String>, Json(body): Json<Value>) -> impl IntoResponse {
    // Title generation (empty title) resolves the session location upstream;
    // a deleted session directory surfaces LocationNotFoundError there.
    if body.get("title").and_then(|v| v.as_str()) == Some("") {
        if let Some(info) = s.engine.get(&id) {
            let loc = info.pointer("/location/directory").and_then(|v| v.as_str())
                .or_else(|| info.get("directory").and_then(|v| v.as_str()))
                .unwrap_or(&s.directory);
            if let Some(err) = config::location_error(loc) {
                return (StatusCode::NOT_FOUND, Json(err)).into_response();
            }
        }
    }
    match s.engine.patch_session(&id, &body) {
        Ok(_) => StatusCode::NO_CONTENT.into_response(),
        Err(session::SessionError::NotFound(id)) => {
            (StatusCode::NOT_FOUND, Json(json!({"_tag":"SessionNotFoundError", "sessionID": id}))).into_response()
        }
        Err(e) => (StatusCode::BAD_REQUEST, Json(crate::types::invalid_request(&e.to_string()))).into_response(),
    }
}



async fn session_revert_stage(State(s): State<AppState>, Path(id): Path<String>, Json(body): Json<Value>) -> impl IntoResponse {
    let Some(message_id) = body.get("messageID").and_then(|v| v.as_str()).map(|x| x.to_string()).filter(|x| !x.is_empty()) else {
        return (StatusCode::BAD_REQUEST, Json(crate::types::invalid_request("missing messageID"))).into_response();
    };
    match s.engine.stage_revert(&id, &message_id) {
        Ok(revert) => Json(json!({"data": revert})).into_response(),
        Err(session::SessionError::NotFound(sid)) => (StatusCode::NOT_FOUND, Json(crate::types::not_found("SessionNotFoundError", "sessionID", &sid))).into_response(),
        Err(session::SessionError::MessageNotFound(mid)) => (StatusCode::NOT_FOUND, Json(json!({"_tag": "MessageNotFoundError", "sessionID": id, "messageID": mid, "message": format!("message not found: {mid}")}))).into_response(),
        Err(e) => (StatusCode::BAD_REQUEST, Json(crate::types::invalid_request(&e.to_string()))).into_response(),
    }
}

async fn session_revert_clear(State(s): State<AppState>, Path(id): Path<String>) -> impl IntoResponse {
    match s.engine.clear_revert(&id) {
        Ok(_) => StatusCode::NO_CONTENT.into_response(),
        Err(session::SessionError::NotFound(sid)) => (StatusCode::NOT_FOUND, Json(crate::types::not_found("SessionNotFoundError", "sessionID", &sid))).into_response(),
        Err(e) => (StatusCode::BAD_REQUEST, Json(crate::types::invalid_request(&e.to_string()))).into_response(),
    }
}

async fn session_revert_commit(State(s): State<AppState>, Path(id): Path<String>) -> impl IntoResponse {
    match s.engine.commit_revert(&id) {
        Ok(_) => StatusCode::NO_CONTENT.into_response(),
        Err(session::SessionError::NotFound(sid)) => (StatusCode::NOT_FOUND, Json(crate::types::not_found("SessionNotFoundError", "sessionID", &sid))).into_response(),
        Err(session::SessionError::MessageNotFound(mid)) => (StatusCode::NOT_FOUND, Json(json!({"_tag": "MessageNotFoundError", "sessionID": id, "messageID": mid, "message": format!("message not found: {mid}")}))).into_response(),
        Err(e) => (StatusCode::BAD_REQUEST, Json(crate::types::invalid_request(&e.to_string()))).into_response(),
    }
}

async fn session_move(State(s): State<AppState>, Path(id): Path<String>, Json(body): Json<Value>) -> impl IntoResponse {
    let Some(directory) = body.get("directory").and_then(|v| v.as_str()).map(|x| x.to_string()).filter(|x| !x.trim().is_empty()) else {
        return (StatusCode::BAD_REQUEST, Json(crate::types::invalid_request("missing directory"))).into_response();
    };
    match s.engine.move_session(&id, directory) {
        Ok(_) => {
            routes_misc::purge_session_interactions(&id);
            StatusCode::NO_CONTENT.into_response()
        }
        Err(session::SessionError::NotFound(mid)) => (
            StatusCode::NOT_FOUND,
            Json(crate::types::not_found("SessionNotFoundError", "sessionID", &mid)),
        ).into_response(),
        Err(e @ (session::SessionError::DirMissing(_) | session::SessionError::NotDir(_))) => (
            StatusCode::BAD_REQUEST,
            Json(crate::types::invalid_request(&e.to_string())),
        ).into_response(),
        Err(e) => (StatusCode::BAD_REQUEST, Json(crate::types::invalid_request(&e.to_string()))).into_response(),
    }
}

async fn session_shell(State(s): State<AppState>, Path(id): Path<String>, Json(body): Json<Value>) -> impl IntoResponse {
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
    let cwd_s = info
        .pointer("/location/directory")
        .and_then(|v| v.as_str())
        .or_else(|| info.get("directory").and_then(|v| v.as_str()))
        .unwrap_or(&s.directory)
        .to_string();
    let (cmd2, cwd2) = (command.clone(), std::path::PathBuf::from(cwd_s));
    let joined = tokio::task::spawn_blocking(move || tools::run_shell_capture(&cmd2, &cwd2)).await;
    match joined {
        Ok(Ok((output, code))) => {
            let text = tools::session_shell_virtual_text(&command, &output, code);
            let _ = s.engine.add_synthetic(&id, text);
            StatusCode::NO_CONTENT.into_response()
        }
        Ok(Err(e)) => (
            StatusCode::SERVICE_UNAVAILABLE,
            Json(crate::types::err_body(
                "ServiceUnavailableError",
                &e,
                vec![("service", json!("shell"))],
            )),
        )
            .into_response(),
        Err(e) => (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(crate::types::err_body("UnknownError", &e.to_string(), vec![])),
        )
            .into_response(),
    }
}

async fn session_synthetic(State(s): State<AppState>, Path(id): Path<String>, Json(body): Json<Value>) -> impl IntoResponse {
    let text = body.get("text").and_then(|v| v.as_str()).unwrap_or("").to_string();
    let delivery = body.get("delivery").and_then(|v| v.as_str()).unwrap_or("steer").to_string();
    match s.engine.add_synthetic(&id, text.clone()) {
        Ok(msg) => {
            let item_id = msg.get("id").and_then(|v| v.as_str()).unwrap_or("").to_string();
            let created = msg.pointer("/time/created").cloned().unwrap_or(json!(crate::types::now_ms()));
            // deliver through inbox machinery so list/patch/cancel see it
            let item = s.engine.enqueue(&id, "synthetic", json!({"text": text}), &delivery);
            Json(json!({"data": {
                "id": if item_id.is_empty() { item.id.clone() } else { item.id.clone() },
                "sessionID": id,
                "time": {"created": created},
                "type": "synthetic",
                "payload": {"text": text},
                "delivery": delivery,
            }})).into_response()
        }
        Err(_) => (
            StatusCode::NOT_FOUND,
            Json(crate::types::not_found("SessionNotFoundError", "sessionID", &id)),
        ).into_response(),
    }
}

async fn session_inbox_list(State(s): State<AppState>, Path(id): Path<String>) -> impl IntoResponse {
    if !s.engine.exists(&id) {
        return (StatusCode::NOT_FOUND, Json(crate::types::not_found("SessionNotFoundError", "sessionID", &id))).into_response();
    }
    Json(json!({"data": s.engine.list_inbox(&id)})).into_response()
}

async fn session_inbox_patch(State(s): State<AppState>, Path((id, inbox_id)): Path<(String, String)>, Json(body): Json<Value>) -> impl IntoResponse {
    let delivery = body.get("delivery").and_then(|v| v.as_str()).unwrap_or("steer");
    if s.engine.patch_inbox(&id, &inbox_id, delivery) {
        let item = s.engine.list_inbox(&id).into_iter().find(|i| i.get("id").and_then(|v| v.as_str()) == Some(inbox_id.as_str()));
        Json(json!({"data": item})).into_response()
    } else {
        (StatusCode::NOT_FOUND, Json(crate::types::err_body("InvalidRequestError", "inbox item not found", vec![]))).into_response()
    }
}

async fn session_inbox_delete(State(s): State<AppState>, Path((id, inbox_id)): Path<(String, String)>) -> impl IntoResponse {
    if s.engine.cancel_inbox(&id, &inbox_id) {
        StatusCode::NO_CONTENT.into_response()
    } else {
        (StatusCode::NOT_FOUND, Json(crate::types::err_body("InvalidRequestError", "inbox item not found", vec![]))).into_response()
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

async fn session_prompt(State(s): State<AppState>, Path(id): Path<String>, Json(body): Json<Value>) -> impl IntoResponse {
    if s.engine.get(&id).is_none() {
        return (StatusCode::NOT_FOUND, Json(json!({"_tag":"SessionNotFoundError","sessionID":id}))).into_response();
    }
    if let Some(m) = body.get("model") {
        if let Some(sess) = s.engine.sessions.lock().unwrap().get_mut(&id) {
            sess.info["model"] = m.clone();
        }
    }
    let text = prompt_text(&body).await;
    // V2 semantics: enqueue inbox item first (its id becomes the stored
    // user message id), return it immediately; execution async.
    let delivery = body.get("delivery").and_then(|v| v.as_str()).unwrap_or("steer");
    let mut payload = json!({"text": text.clone()});
    if let Some(files) = body.get("files") { payload["files"] = files.clone(); }
    let item = s.engine.enqueue(&id, "user", payload, delivery);
    let wire = item.to_wire();
    let engine = s.engine.clone();
    let sid = id.clone();
    let run_text = text.clone();
    tokio::spawn(async move {
        if let Err(e) = engine.run_prompt(&sid, run_text).await {
            engine
                .bus
                .session_event("session.execution.failed", &sid, json!({"error": e.to_string()}));
        }
    });
    Json(json!({"data": wire})).into_response()
}

async fn session_import(State(s): State<AppState>, Json(body): Json<Value>) -> impl IntoResponse {
    let loc_owned;
    let location: &Value = match body.get("location") {
        Some(l) => l,
        None => {
            loc_owned = json!({"directory": s.directory});
            &loc_owned
        }
    };
    match s.engine.db.import_session_at(&body, Some(location)) {
        Ok(id) => match s.engine.db.get_session(&id) {
            Ok(Some(info)) => {
                let messages = s.engine.db.list_messages(&id).unwrap_or_default();
                s.engine.sessions.lock().unwrap().insert(
                    id.clone(),
                    session::SessionState {
                        info: info.clone(),
                        messages,
                    },
                );
                Json(json!({"data": info})).into_response()
            }
            _ => (
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(crate::types::err_body("UnknownError", "imported session not readable", vec![])),
            )
                .into_response(),
        },
        Err(storage::ImportError::Conflict { session_id }) => (
            StatusCode::CONFLICT,
            Json(crate::types::err_body(
                "ConflictError",
                &format!("Session already exists: {session_id}"),
                vec![("resource", json!(session_id))],
            )),
        )
            .into_response(),
        Err(storage::ImportError::MessageConflict { session_id }) => (
            StatusCode::CONFLICT,
            Json(crate::types::err_body(
                "ConflictError",
                &format!("Session messages already exist: {session_id}"),
                vec![("resource", json!(session_id))],
            )),
        )
            .into_response(),
        Err(storage::ImportError::ParentNotFound { parent_id }) => (
            StatusCode::NOT_FOUND,
            Json(crate::types::not_found("SessionNotFoundError", "sessionID", &parent_id)),
        )
            .into_response(),
        Err(storage::ImportError::Invalid { message }) => (
            StatusCode::BAD_REQUEST,
            Json(crate::types::err_body(
                "InvalidRequestError",
                &message,
                vec![("kind", json!("Payload"))],
            )),
        )
            .into_response(),
        Err(storage::ImportError::Storage(m)) => (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(crate::types::err_body("UnknownError", &m, vec![])),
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
        Ok(Some(data)) => Json(json!({"data": data})).into_response(),
        Ok(None) => (
            StatusCode::NOT_FOUND,
            Json(crate::types::not_found("SessionNotFoundError", "sessionID", &id)),
        )
            .into_response(),
        Err(e) => (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(crate::types::err_body("UnknownError", &e.to_string(), vec![])),
        )
            .into_response(),
    }
}


async fn session_fork(State(s): State<AppState>, Path(id): Path<String>) -> impl IntoResponse {
    let last_msg = s.engine.messages(&id).last().and_then(|m| m.get("id")).and_then(|v| v.as_str()).map(|x| x.to_string());
    match s.engine.fork_session(&id) {
        Ok(mut info) => {
            let new_id = info.get("id").and_then(|v| v.as_str()).unwrap_or_default().to_string();
            info["parentID"] = json!(id);
            let boundary = match &last_msg {
                Some(mid) => json!({"type": "through", "messageID": mid}),
                None => json!({"type": "through", "messageID": crate::types::gen_id("msg")}),
            };
            info["fork"] = json!({"sessionID": id, "boundary": boundary});
            if let Some(sess) = s.engine.sessions.lock().unwrap().get_mut(&new_id) {
                sess.info = info.clone();
            }
            s.engine.db.upsert_session(&info).ok();
            Json(json!({"data": crate::types::session_info_wire(&info)})).into_response()
        }
        Err(_) => (StatusCode::NOT_FOUND, Json(crate::types::not_found("SessionNotFoundError", "sessionID", &id))).into_response(),
    }
}

async fn session_switch_agent(State(s): State<AppState>, Path(id): Path<String>, Json(body): Json<Value>) -> impl IntoResponse {
    let Some(agent) = body.get("agent").and_then(|v| v.as_str()) else {
        return (StatusCode::BAD_REQUEST, Json(crate::types::invalid_request("missing agent"))).into_response();
    };
    if !s.engine.exists(&id) {
        return (StatusCode::NOT_FOUND, Json(crate::types::not_found("SessionNotFoundError", "sessionID", &id))).into_response();
    }
    let _ = s.engine.switch_agent(&id, json!(agent));
    StatusCode::NO_CONTENT.into_response()
}

async fn session_switch_model(State(s): State<AppState>, Path(id): Path<String>, Json(body): Json<Value>) -> impl IntoResponse {
    let Some(model) = body.get("model") else {
        return (StatusCode::BAD_REQUEST, Json(crate::types::invalid_request("missing model"))).into_response();
    };
    if !s.engine.exists(&id) {
        return (StatusCode::NOT_FOUND, Json(crate::types::not_found("SessionNotFoundError", "sessionID", &id))).into_response();
    }
    let _ = s.engine.switch_model(&id, model.clone());
    StatusCode::NO_CONTENT.into_response()
}

async fn session_compact(State(s): State<AppState>, Path(id): Path<String>) -> impl IntoResponse {
    match s.engine.compact(&id) {
        Ok(msg) => {
            let delivery = "steer";
            Json(json!({"data": {
                "id": msg.get("id").cloned().unwrap_or(Value::Null),
                "sessionID": id,
                "time": {"created": msg.pointer("/time/created").cloned().unwrap_or(json!(crate::types::now_ms()))},
                "type": "compaction",
                "payload": {"summary": msg.get("summary").cloned().unwrap_or(json!(""))},
                "delivery": delivery,
            }})).into_response()
        }
        Err(session::SessionError::NotFound(mid)) => (StatusCode::NOT_FOUND, Json(crate::types::not_found("SessionNotFoundError", "sessionID", &mid))).into_response(),
        Err(e) => (StatusCode::BAD_REQUEST, Json(crate::types::invalid_request(&e.to_string()))).into_response(),
    }
}

async fn session_context(State(s): State<AppState>, Path(id): Path<String>) -> impl IntoResponse {
    if !s.engine.exists(&id) {
        return (StatusCode::NOT_FOUND, Json(crate::types::not_found("SessionNotFoundError", "sessionID", &id))).into_response();
    }
    Json(json!({"data": s.engine.context_messages(&id).iter().map(crate::types::message_wire).collect::<Vec<_>>()})).into_response()
}

async fn session_diff(
    State(s): State<AppState>,
    Path(id): Path<String>,
    axum::extract::RawQuery(raw): axum::extract::RawQuery,
) -> impl IntoResponse {
    if !s.engine.exists(&id) {
        return (StatusCode::NOT_FOUND, Json(crate::types::not_found("SessionNotFoundError", "sessionID", &id))).into_response();
    }
    let pairs = parse_raw_query(raw.as_deref().unwrap_or(""));
    if let Some(from_id) = query_one(&pairs, "from") {
        let msgs = s.engine.messages(&id);
        match msgs.iter().find(|m| m.get("id").and_then(|v| v.as_str()) == Some(from_id.as_str())) {
            Some(m) => {
                let ty = m.get("type").and_then(|v| v.as_str()).unwrap_or("");
                if ty != "user" {
                    return (StatusCode::BAD_REQUEST, Json(crate::types::invalid_request("diff `from` must be a user message"))).into_response();
                }
            }
            None => {
                return (StatusCode::BAD_REQUEST, Json(crate::types::invalid_request("diff `from` message not found"))).into_response();
            }
        }
    }
    let data = match query_one(&pairs, "from") {
        Some(from_id) => s.engine.diff_for_turn(&id, &from_id),
        None => s.engine.diff_turns(&id),
    };
    Json(json!({"data": data})).into_response()
}

async fn session_context_usage(State(s): State<AppState>, Path(id): Path<String>) -> impl IntoResponse {
    if !s.engine.exists(&id) {
        return (StatusCode::NOT_FOUND, Json(crate::types::not_found("SessionNotFoundError", "sessionID", &id))).into_response();
    }
    Json(json!({"data": s.engine.context_usage(&id)})).into_response()
}


async fn session_view(State(s): State<AppState>, Path(id): Path<String>, body: Option<Json<Value>>) -> impl IntoResponse {
    if let Some(b) = &body {
        if let Some(idle) = b.get("idle") {
            if !idle.is_boolean() {
                return (StatusCode::BAD_REQUEST, Json(crate::types::invalid_request("idle must be a boolean"))).into_response();
            }
        }
    }
    if !s.engine.exists(&id) {
        return (StatusCode::NOT_FOUND, Json(crate::types::not_found("SessionNotFoundError", "sessionID", &id))).into_response();
    }
    let now = crate::types::now_ms();
    if let Some(sess) = s.engine.sessions.lock().unwrap().get_mut(&id) {
        sess.info["time"]["viewed"] = json!(now);
    }
    if let Ok(Some(mut info)) = s.engine.db.get_session(&id) {
        info["time"]["viewed"] = json!(now);
        s.engine.db.upsert_session(&info).ok();
    }
    StatusCode::NO_CONTENT.into_response()
}

async fn session_messages(
    State(s): State<AppState>,
    Path(id): Path<String>,
    axum::extract::RawQuery(raw): axum::extract::RawQuery,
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
    match s.engine.list_messages_page_ordered(&id, type_filter, limit, order, cursor) {
        Err(session::MessageListError::InvalidCursor(m)) => (
            StatusCode::BAD_REQUEST,
            Json(json!({"_tag": "InvalidCursorError", "message": m})),
        ).into_response(),
        Err(session::MessageListError::InvalidType(t)) => invalid(format!("unknown message type: {t:?}")).into_response(),
        Err(session::MessageListError::InvalidOrder(o)) => invalid(format!("unknown message order: {o:?}")).into_response(),
        Ok((data, previous, next)) if !s.engine.exists(&id) => (
            StatusCode::NOT_FOUND,
            Json(json!({"_tag": "SessionNotFoundError", "sessionID": id})),
        ).into_response(),
        Ok((data, previous, next)) => Json(json!({"data": data.iter().map(crate::types::message_wire).collect::<Vec<_>>(), "cursor": {"previous": previous, "next": next}})).into_response(),
    }
}

async fn session_interrupt(State(s): State<AppState>, Path(id): Path<String>) -> impl IntoResponse {
    if !s.engine.exists(&id) {
        return (StatusCode::NOT_FOUND, Json(crate::types::not_found("SessionNotFoundError", "sessionID", &id))).into_response();
    }
    s.engine.cancelled.lock().unwrap().insert(id.clone());
    Json(json!({"cancelled": true})).into_response()
}

async fn active_sessions(State(s): State<AppState>) -> Json<Value> {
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

async fn event_stream(
    State(s): State<AppState>,
    axum::extract::RawQuery(raw): axum::extract::RawQuery,
) -> impl IntoResponse {
    use futures_util::StreamExt as _;
    let pairs = parse_raw_query(raw.as_deref().unwrap_or(""));
    let types = events::parse_event_types(&pairs);
    if let Some(vals) = &types {
        if let Err(e) = events::validate_event_type_values(vals) {
            return (StatusCode::BAD_REQUEST, Json(crate::types::invalid_request(&e))).into_response();
        }
    }
    let stream_id = events::stream_id();
    s.bus.register_stream(&stream_id);
    let store_rx = s.space_store.register_stream(&stream_id);
    let mut rx = s.bus.subscribe();
    let seed = s.bus.connected_envelope(&stream_id);
    let seed_ev = Event::default().json_data(seed).unwrap_or_else(|_| Event::default().data("{}"));
    let guard = StreamGuard { registry: s.bus.streams.clone(), store: s.space_store.clone(), id: stream_id.clone() };
    let init = (rx, store_rx, types, guard);
    let rest = futures_util::stream::unfold(init, |(mut rx, mut store_rx, types, guard)| async move {
        loop {
            tokio::select! {
                biased;
                main = rx.recv() => {
                    match main {
                        Ok(v) => {
                            let ty = v.get("type").and_then(|x| x.as_str()).unwrap_or("");
                            if !events::matches_types(ty, &types) { continue; }
                            return Some((Ok::<Event, std::convert::Infallible>(Event::default().json_data(v).unwrap_or_else(|_| Event::default().data("{}"))), (rx, store_rx, types, guard)));
                        }
                        Err(_) => return None,
                    }
                }
                catchup = store_rx.recv() => {
                    match catchup {
                        Some(v) => return Some((Ok::<Event, std::convert::Infallible>(Event::default().json_data(v).unwrap_or_else(|_| Event::default().data("{}"))), (rx, store_rx, types, guard))),
                        None => {
                            // store sender dropped (detach raced): wait on main only by
                            // parking store_rx branch — emulate with long pending recv via main loop:
                            match rx.recv().await {
                                Ok(v) => {
                                    let ty = v.get("type").and_then(|x| x.as_str()).unwrap_or("");
                                    if !events::matches_types(ty, &types) { continue; }
                                    return Some((Ok::<Event, std::convert::Infallible>(Event::default().json_data(v).unwrap_or_else(|_| Event::default().data("{}"))), (rx, store_rx, types, guard)));
                                }
                                Err(_) => return None,
                            }
                        }
                    }
                }
            }
        }
    });
    let stream = futures_util::stream::once(async move { Ok(seed_ev) }).chain(rest);
    Sse::new(stream).keep_alive(KeepAlive::new().interval(std::time::Duration::from_secs(15)).text("ping")).into_response()
}


async fn fallback_html() -> Html<&'static str> {
    Html("<!doctype html><html><head><title>opencode-rust</title></head><body>opencode-rust</body></html>")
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


fn b64_encode(data: &[u8]) -> String {
    const T: &[u8] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::new();
    for chunk in data.chunks(3) {
        let b = [chunk[0], *chunk.get(1).unwrap_or(&0), *chunk.get(2).unwrap_or(&0)];
        let n = ((b[0] as u32) << 16) | ((b[1] as u32) << 8) | b[2] as u32;
        out.push(T[(n >> 18) as usize & 63] as char);
        out.push(T[(n >> 12) as usize & 63] as char);
        out.push(if chunk.len() > 1 { T[(n >> 6) as usize & 63] as char } else { '=' });
        out.push(if chunk.len() > 2 { T[n as usize & 63] as char } else { '=' });
    }
    out
}


fn b64_decode(s: &str) -> Option<Vec<u8>> {
    fn val(c: u8) -> Option<u32> {
        match c {
            b'A'..=b'Z' => Some((c - b'A') as u32),
            b'a'..=b'z' => Some((c - b'a' + 26) as u32),
            b'0'..=b'9' => Some((c - b'0' + 52) as u32),
            b'+' => Some(62),
            b'/' => Some(63),
            _ => None,
        }
    }
    let mut out = Vec::new();
    let bytes: Vec<u8> = s.bytes().filter(|b| *b != b'=').collect();
    for chunk in bytes.chunks(4) {
        let mut n: u32 = 0;
        for (i, c) in chunk.iter().enumerate() {
            n |= val(*c)? << (18 - 6 * i);
        }
        out.push((n >> 16) as u8);
        if chunk.len() > 2 { out.push((n >> 8) as u8); }
        if chunk.len() > 3 { out.push(n as u8); }
    }
    Some(out)
}

async fn cors_and_site_middleware(
    State(s): State<AppState>,
    req: axum::extract::Request,
    next: axum::middleware::Next,
) -> impl IntoResponse {
    let extra: Vec<String> = config::cors_origins(&s.directory);
    // Basic auth (upstream ServerAuth): when a server password is configured,
    // /api/* requires Authorization: Basic opencode:<password> (session
    // tokens issued by pairing are also accepted upstream; not minted here).
    if let Some(pw) = &s.password {
        let path_now = req.uri().path();
        let is_preflight_now = req.method() == axum::http::Method::OPTIONS && req.headers().contains_key("access-control-request-method");
        if (path_now == "/api" || path_now.starts_with("/api/")) && !path_now.starts_with("/auth/") && !is_preflight_now {
            let expected = format!("Basic {}", b64_encode(format!("opencode:{pw}").as_bytes()));
            let provided = req.headers().get("authorization").and_then(|v| v.to_str().ok()).unwrap_or("");
            // Also accept a pairing session token as the Basic password.
            let token_ok = provided.strip_prefix("Basic ").and_then(|b| b64_decode(b.trim()))
                .and_then(|raw| String::from_utf8(raw).ok())
                .and_then(|cred| cred.split_once(':').map(|(user, pass)| (user.to_string(), pass.to_string())))
                .map(|(user, pass)| user == "opencode" && s.pairing.validate_token(&pass))
                .unwrap_or(false);
            if provided != expected && !token_ok {
                return (StatusCode::UNAUTHORIZED, Json(json!({"_tag": "UnauthorizedError", "message": "Authentication required"}))).into_response();
            }
        }
    }
    let origin = req.headers().get("origin").and_then(|v| v.to_str().ok()).map(|x| x.to_string());
    let host = req.headers().get("host").and_then(|v| v.to_str().ok()).map(|x| x.to_string());
    let site = req.headers().get("sec-fetch-site").and_then(|v| v.to_str().ok()).unwrap_or("").to_string();
    let path = req.uri().path().to_lowercase();
    let is_api = path == "/api" || path.starts_with("/api/");
    let artifact_view = path.starts_with("/api/experimental/artifacts/") && (path.len() > "/api/experimental/artifacts/".len() + 1) && path["/api/experimental/artifacts/".len()..].split('/').count() >= 1 && path.ends_with("/view") || path.contains("/view/");
    if (site == "cross-site" || site == "same-site") && is_api && !artifact_view {
        let mode_navigate = req.headers().get("sec-fetch-mode").and_then(|v| v.to_str().ok()) == Some("navigate");
        let reject = mode_navigate
            || origin.as_deref().is_some_and(|o| !is_allowed_request_origin(o, host.as_deref(), &extra));
        if reject {
            return (StatusCode::FORBIDDEN, Json(json!({"_tag": "ForbiddenError", "message": "Cross-site requests to the API are not allowed"}))).into_response();
        }
    }
    let is_preflight = req.method() == axum::http::Method::OPTIONS
        && origin.is_some()
        && req.headers().contains_key("access-control-request-method");
    if is_preflight {
        let o = origin.clone().unwrap();
        if is_allowed_cors_origin(&o, &extra) {
            let acao = axum::http::HeaderValue::from_str(&o).unwrap_or_else(|_| axum::http::HeaderValue::from_static("*"));
            return axum::response::Response::builder()
                .status(StatusCode::NO_CONTENT)
                .header("access-control-allow-origin", acao)
                .header("access-control-allow-methods", "GET,POST,PUT,PATCH,DELETE,OPTIONS")
                .header("access-control-allow-headers", "Content-Type,Authorization,x-opencode-password,x-opencode-directory")
                .header("access-control-max-age", "86400")
                .header("vary", "Origin")
                .body(axum::body::Body::empty())
                .unwrap_or_else(|_| StatusCode::INTERNAL_SERVER_ERROR.into_response());
        }
        // disallowed preflight: fall through without ACAO (upstream cors middleware behavior)
    }
    let mut resp = next.run(req).await;
    if let Some(o) = &origin {
        if is_allowed_cors_origin(o, &extra) {
            if let Ok(v) = axum::http::HeaderValue::from_str(o) {
                resp.headers_mut().insert("access-control-allow-origin", v);
                resp.headers_mut().insert("vary", axum::http::HeaderValue::from_static("Origin"));
            }
        }
    }
    resp
}

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    tracing_subscriber::fmt()
        .with_env_filter(tracing_subscriber::EnvFilter::try_from_default_env().unwrap_or_else(|_| "info".into()))
        .init();

    let args: Vec<String> = std::env::args().collect();
    let port: u16 = std::env::var("OPENCODE_RUST_PORT")
        .ok()
        .and_then(|v| v.parse().ok())
        .or_else(|| {
            args.iter()
                .position(|a| a == "--port")
                .and_then(|i| args.get(i + 1))
                .and_then(|v| v.parse().ok())
        })
        .unwrap_or(4096);
    let host = std::env::var("OPENCODE_RUST_HOST").unwrap_or_else(|_| "127.0.0.1".into());
    let directory = std::env::var("OPENCODE_RUST_DIRECTORY").unwrap_or_else(|_| {
        std::env::current_dir()
            .map(|p| p.display().to_string())
            .unwrap_or_else(|_| ".".into())
    });

    let db_path = std::env::var("OPENCODE_RUST_DB").map(std::path::PathBuf::from).unwrap_or_else(|_| {
        let base = std::env::var("XDG_DATA_HOME").unwrap_or_else(|_| format!("{}/.local/share", std::env::var("HOME").unwrap_or_default()));
        std::path::PathBuf::from(base).join("opencode-rust/opencode-rust.db")
    });
    let db = Arc::new(storage::Db::open(&db_path)?);

    let mut registry = providers::build_registry();
    {
        let cached = catalog::load_cached_models();
        if !cached.is_empty() {
            registry.replace_models(cached);
        }
    }
    {
        let cfg = config::load(&directory);
        registry.merge_config(&cfg.raw);
        // Policy gate: `provider.use` deny rules remove providers (and their
        // models) entirely (upstream integration-policy semantics).
        let denied_all = cfg.raw.get("policies").and_then(|v| v.as_array()).map(|rules| {
            rules.iter().any(|r| r.get("action").and_then(|v| v.as_str()) == Some("provider.use")
                && r.get("effect").and_then(|v| v.as_str()) == Some("deny")
                && r.get("resource").and_then(|v| v.as_str()) == Some("*"))
        }).unwrap_or(false);
        if denied_all {
            registry.infos.retain(|p| false);
            if let Ok(mut g) = registry.models.write() { g.retain(|_| false); }
        }
    }
    let registry = Arc::new(registry);
    let bus = EventBus::new();
    let engine = Arc::new(session::Engine::new(registry.clone(), bus.clone(), db, directory.clone()));
    let models_json = Arc::new(std::sync::RwLock::new(
        serde_json::to_string(&json!({"location": {"directory": directory}, "data": registry.models_snapshot()})).unwrap_or_default(),
    ));
    let state = AppState {
        registry,
        engine,
        bus,
        directory,
        models_json,
        pty_hub: Arc::new(pty_ws::PtyHub::default()),
        pty_tickets: Arc::new(pty_ws::TicketStore::default()),
        pty_persistent: Arc::new(pty_ws::PersistentPtyHub::default()),
        space_store: Arc::new(space::SpaceStore::new()),
        password: std::env::var("OPENCODE_RUST_PASSWORD").ok().filter(|v| !v.is_empty()),
        pairing: Arc::new(pairing::PairingStore::default()),
    };

    // Background catalog refresh loop: listener binds immediately with the
    // fallback catalog; live models.dev data swaps in when ready (config
    // merge reapplied each cycle, failures back off).
    {
        let reg = state.registry.clone();
        let cache = state.models_json.clone();
        let dir = state.directory.clone();
        tokio::spawn(async move {
            catalog::refresh_loop(&reg, &cache, dir.clone(), dir).await;
        });
    }

    state.space_store.set_bus(state.bus.space_bus.clone());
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
        .route("/api/session/{sessionID}/inbox/{inboxID}", patch(session_inbox_patch).delete(session_inbox_delete))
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
        .fallback(get(fallback_html))
        .with_state(state.clone())
        .layer(axum::middleware::from_fn_with_state(state, cors_and_site_middleware));

    let listener = tokio::net::TcpListener::bind(format!("{host}:{port}")).await?;
    tracing::info!("opencode-rust listening on http://{host}:{port} db={}", db_path.display());
    axum::serve(listener, app).await?;
    Ok(())
}
