#![forbid(unsafe_code)]
mod catalog;
mod config;
mod events;
mod providers;
mod routes_misc;
mod session;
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
}

fn located<T: serde::Serialize>(dir: &str, data: T) -> Json<Value> {
    Json(json!({
        "location": {"directory": dir},
        "data": serde_json::to_value(data).unwrap_or(Value::Null)
    }))
}

async fn info(State(_s): State<AppState>) -> Json<Value> {
    let port = std::env::var("OPENCODE_RUST_PORT").unwrap_or_else(|_| "4096".into());
    Json(json!({
        "version": env!("CARGO_PKG_VERSION"),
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

async fn location(State(s): State<AppState>) -> Json<Value> {
    Json(json!({
        "directory": s.directory,
        "project": {"id":"global","directory":s.directory,"canonical":s.directory}
    }))
}

async fn location_reload(State(s): State<AppState>) -> Json<Value> {
    let cfg = config::load(&s.directory);
    located(&s.directory, cfg.raw)
}

async fn list_models(State(s): State<AppState>) -> Json<Value> {
    located(&s.directory, s.registry.models.clone())
}

async fn default_model(State(s): State<AppState>) -> Json<Value> {
    let (pid, mid) = s.engine.default_model();
    match s.registry.model(&pid, &mid) {
        Some(m) => located(&s.directory, m),
        None => located(&s.directory, s.registry.models.first().cloned()),
    }
}

async fn list_providers(State(s): State<AppState>) -> Json<Value> {
    located(&s.directory, s.registry.infos.clone())
}

async fn get_provider(State(s): State<AppState>, Path(id): Path<String>) -> impl IntoResponse {
    match s.registry.infos.iter().find(|p| p.id == id) {
        Some(p) => located(&s.directory, p.clone()).into_response(),
        None => (
            StatusCode::NOT_FOUND,
            Json(json!({"_tag":"ProviderNotFoundError","message":format!("provider not found: {id}")})),
        )
            .into_response(),
    }
}

async fn get_config(State(s): State<AppState>) -> Json<Value> {
    let cfg = config::load(&s.directory);
    Json(json!([{"type":"document","info": cfg.raw}]))
}

async fn list_agents(State(s): State<AppState>) -> Json<Value> {
    located(&s.directory, config::discover_agents(&s.directory))
}

async fn get_agent(State(s): State<AppState>, Path(id): Path<String>) -> Json<Value> {
    let all = list_agents(State(s.clone())).await;
    let arr = all.0.get("data").cloned().unwrap_or(json!([]));
    let found = arr.as_array().and_then(|a| {
        a.iter()
            .find(|x| x.get("id").and_then(|v| v.as_str()) == Some(id.as_str()))
            .cloned()
    });
    Json(json!({"location":{"directory":s.directory},"data":found}))
}

async fn list_commands(State(s): State<AppState>) -> Json<Value> {
    located(&s.directory, json!([{"name":"init","description":"guided AGENTS.md setup"}]))
}

async fn list_skills(State(s): State<AppState>) -> Json<Value> {
    located(&s.directory, Vec::<Value>::new())
}

// ---- sessions ----

#[derive(serde::Deserialize, Default)]
#[serde(rename_all = "camelCase")]
struct CreateSession {
    agent: Option<String>,
    model: Option<Value>,
    title: Option<String>,
}

async fn create_session(State(s): State<AppState>, body: Option<Json<Value>>) -> Json<Value> {
    let b = body.map(|j| j.0).unwrap_or(json!({}));
    let info = s.engine.create_session(
        b.get("agent").and_then(|v| v.as_str()).map(|x| x.to_string()),
        b.get("model").cloned(),
        b.get("title").and_then(|v| v.as_str()).map(|x| x.to_string()),
    );
    Json(json!({"data": info}))
}

async fn list_sessions(State(s): State<AppState>) -> Json<Value> {
    Json(json!({"data": s.engine.list(), "cursor": {"previous": null, "next": null}}))
}

async fn get_session(State(s): State<AppState>, Path(id): Path<String>) -> impl IntoResponse {
    match s.engine.get(&id) {
        Some(v) => Json(json!({"data": v})).into_response(),
        None => (StatusCode::NOT_FOUND, Json(json!({"_tag":"SessionNotFoundError"}))).into_response(),
    }
}

async fn delete_session(State(s): State<AppState>, Path(id): Path<String>) -> impl IntoResponse {
    if s.engine.delete(&id) {
        StatusCode::NO_CONTENT.into_response()
    } else {
        StatusCode::NOT_FOUND.into_response()
    }
}

async fn patch_session(State(s): State<AppState>, Path(id): Path<String>, Json(body): Json<Value>) -> impl IntoResponse {
    let mut guard = s.engine.sessions.lock().unwrap();
    if let Some(sess) = guard.get_mut(&id) {
        if let Some(t) = body.get("title") {
            sess.info["title"] = t.clone();
        }
        if let Some(a) = body.get("agent") {
            sess.info["agent"] = a.clone();
        }
        if let Some(m) = body.get("model") {
            sess.info["model"] = m.clone();
        }
        let info = sess.info.clone();
        drop(guard);
        s.engine.db.upsert_session(&info).ok();
        return StatusCode::NO_CONTENT.into_response();
    }
    (StatusCode::NOT_FOUND, Json(json!({"_tag":"SessionNotFoundError"}))).into_response()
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
        return (StatusCode::NOT_FOUND, Json(json!({"_tag":"SessionNotFoundError"}))).into_response();
    }
    if let Some(m) = body.get("model") {
        if let Some(sess) = s.engine.sessions.lock().unwrap().get_mut(&id) {
            sess.info["model"] = m.clone();
        }
    }
    let text = prompt_text(&body).await;
    // V2 semantics: prompt enqueues an inbox item, returns immediately; execution async.
    let engine = s.engine.clone();
    let sid = id.clone();
    let run_text = text.clone();
    tokio::spawn(async move {
        if let Err(e) = engine.run_prompt(&sid, run_text).await {
            engine.bus.session_event("session.execution.failed", &sid, json!({"error": e.to_string()}));
        }
    });
    Json(json!({"data": {
        "id": crate::types::gen_id("msg"),
        "sessionID": id,
        "time": {"created": crate::types::now_ms()},
        "type": "user",
        "payload": {"text": text},
        "delivery": "steer"
    }}))
    .into_response()
}

async fn session_messages(State(s): State<AppState>, Path(id): Path<String>) -> Json<Value> {
    Json(json!({"data": s.engine.messages(&id), "cursor": {"previous": null, "next": null}}))
}

async fn session_interrupt(State(s): State<AppState>, Path(id): Path<String>) -> Json<Value> {
    s.engine.cancelled.lock().unwrap().insert(id.clone());
    Json(json!({"cancelled": true}))
}

async fn active_sessions(State(s): State<AppState>) -> Json<Value> {
    Json(json!({"data": {}}))
}

async fn event_stream(State(s): State<AppState>) -> Sse<impl futures_util::Stream<Item = Result<Event, std::convert::Infallible>>> {
    let mut rx = s.bus.subscribe();
    // seed hello like V2: server connected event comes from client libs; keep stream open
    let stream = futures_util::stream::unfold(rx, |mut rx| async move {
        match rx.recv().await {
            Ok(v) => Some((
                Ok(Event::default().json_data(v).unwrap_or_else(|_| Event::default().data("{}"))),
                rx,
            )),
            Err(tokio::sync::broadcast::error::RecvError::Closed) => None,
            Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => Some((Ok(Event::default().data("{}")), rx)),
        }
    });
    Sse::new(stream).keep_alive(KeepAlive::new().interval(std::time::Duration::from_secs(15)).text("ping"))
}

async fn fallback_html() -> Html<&'static str> {
    Html("<!doctype html><html><head><title>opencode-rust</title></head><body>opencode-rust</body></html>")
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
    match tokio::time::timeout(std::time::Duration::from_secs(3), catalog::refresh(&registry.models)).await {
        Ok(models) if !models.is_empty() => registry.models = models,
        _ => {}
    }
    let registry = Arc::new(registry);
    let bus = EventBus::new();
    let engine = Arc::new(session::Engine::new(registry.clone(), bus.clone(), db, directory.clone()));
    let state = AppState {
        registry,
        engine,
        bus,
        directory,
    };

    let app = Router::new()
        .route("/api/info", get(info))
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
        .route("/api/session", get(list_sessions).post(create_session))
        .route("/api/session/active", get(active_sessions))
        .route(
            "/api/session/{sessionID}",
            get(get_session).delete(delete_session).patch(patch_session),
        )
        .route("/api/session/{sessionID}/message", get(session_messages))
        .route("/api/session/{sessionID}/prompt", post(session_prompt))
        .route("/api/session/{sessionID}/interrupt", post(session_interrupt))
        .route("/api/event", get(event_stream))
        .merge(routes_misc::router())
        .fallback(get(fallback_html))
        .with_state(state);

    let listener = tokio::net::TcpListener::bind(format!("{host}:{port}")).await?;
    tracing::info!("opencode-rust listening on http://{host}:{port} db={}", db_path.display());
    axum::serve(listener, app).await?;
    Ok(())
}
