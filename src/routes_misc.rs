use axum::{extract::State, routing::{get, post, put}, Json, Router};
use serde_json::{json, Value};

fn located(dir: &str, data: Value) -> Value {
    json!({"location": {"directory": dir}, "data": data})
}

macro_rules! stub_get {
    ($name:ident, $data:expr) => {
        async fn $name(State(s): State<crate::AppState>) -> Json<Value> {
            Json(located(&s.directory, $data))
        }
    };
}

stub_get!(list_plugins, json!([]));
stub_get!(list_mcp, json!([]));
stub_get!(list_commands2, json!([]));
stub_get!(list_skills2, json!([]));
stub_get!(list_permissions, json!([]));
stub_get!(saved_permissions, json!([]));
stub_get!(list_forms, json!([]));
stub_get!(list_flats, json!([]));
stub_get!(list_pty, json!([]));
stub_get!(list_shell, json!([]));
stub_get!(list_references, json!([]));
stub_get!(list_worktrees, json!([]));
stub_get!(list_flags_out, json!({}));
stub_get!(voice_models, json!([]));
stub_get!(search_providers, json!([]));
stub_get!(usage_limits, json!({"meters":[]}));
stub_get!(migration_status, json!({"status":"done"}));
stub_get!(debug_locations, json!([]));

async fn credential_list() -> Json<Value> { Json(json!({"data": []})) }
async fn project_list(State(s): State<crate::AppState>) -> Json<Value> {
    Json(json!([{"id":"global","canonical":s.directory,"time":{"created":crate::types::now_ms(),"updated":crate::types::now_ms()},"sandboxes":[]}]))
}
async fn vcs_info(State(s): State<crate::AppState>) -> Json<Value> { Json(located(&s.directory, json!({"branch":{}}))) }
async fn vcs_status(State(s): State<crate::AppState>) -> Json<Value> { Json(located(&s.directory, json!({"files":[]}))) }
async fn vcs_branches(State(s): State<crate::AppState>) -> Json<Value> { Json(located(&s.directory, json!([]))) }
async fn vcs_diff(State(s): State<crate::AppState>) -> Json<Value> { Json(located(&s.directory, json!([]))) }
async fn vcs_base(State(s): State<crate::AppState>) -> Json<Value> { Json(located(&s.directory, json!({}))) }
async fn config_shell(State(s): State<crate::AppState>) -> Json<Value> { Json(located(&s.directory, json!([{"id":"bash","path":"/bin/bash"}]))) }

async fn accept_empty(State(s): State<crate::AppState>) -> Json<Value> {
    Json(located(&s.directory, json!({})))
}
async fn accept_list(State(s): State<crate::AppState>) -> Json<Value> {
    Json(located(&s.directory, json!([])))
}
async fn generate_stub() -> Json<Value> {
    Json(json!({"text":"","usage":{"inputTokens":0,"outputTokens":0}}))
}

pub fn router() -> Router<crate::AppState> {
    Router::new()
        .route("/api/plugin", get(list_plugins))
        .route("/api/plugin/gui", get(accept_empty))
        .route("/api/plugin/check", post(accept_empty))
        .route("/api/plugin/update", post(accept_empty))
        .route("/api/mcp", get(list_mcp))
        .route("/api/mcp/resource", get(accept_list))
        .route("/api/credential", get(credential_list).post(accept_empty))
        .route("/api/project", get(project_list))
        .route("/api/form", get(list_forms))
        .route("/api/permission/request", get(list_permissions))
        .route("/api/permission/saved", get(saved_permissions))
        .route("/api/fs/list", get(accept_list).post(accept_list))
        .route("/api/fs/find", get(accept_list))
        .route("/api/pty", get(list_pty).post(accept_empty))
        .route("/api/shell", get(list_shell).post(accept_empty))
        .route("/api/reference", get(list_references))
        .route("/api/worktree", get(list_worktrees).post(accept_empty))
        .route("/api/vcs", get(vcs_info))
        .route("/api/vcs/status", get(vcs_status))
        .route("/api/vcs/branch", get(vcs_branches))
        .route("/api/vcs/diff", get(vcs_diff))
        .route("/api/vcs/base", get(vcs_base))
        .route("/api/vcs/init", post(accept_empty))
        .route("/api/config/shell", get(config_shell))
        .route("/api/websearch/provider", get(search_providers))
        .route("/api/websearch", post(accept_list))
        .route("/api/experimental/usage/limits", get(usage_limits))
        .route("/api/experimental/flag", get(list_flags_out))
        .route("/api/experimental/migration/v1", get(migration_status))
        .route("/api/experimental/voice/models", get(voice_models))
        .route("/api/experimental/voice/session", post(accept_empty))
        .route("/api/experimental/generate/text", post(generate_stub))
        .route("/api/experimental/generate", post(generate_stub))
        .route("/api/experimental/generate/image", post(generate_stub))
        .route("/api/experimental/generate/speech", post(generate_stub))
        .route("/api/experimental/generate/transcription", post(generate_stub))
        .route("/api/experimental/generate/video", post(generate_stub))
        .route("/api/experimental/generate/decisions", post(generate_stub))
        .route("/api/experimental/blob", get(accept_list).post(accept_empty))
        .route("/api/experimental/automation", get(accept_list).post(accept_empty))
        .route("/api/experimental/artifacts", get(accept_list).post(accept_empty))
        .route("/api/experimental/artifacts/providers", get(accept_list))
        .route("/api/experimental/job", get(accept_list))
        .route("/api/experimental/machine", get(accept_list).post(accept_empty))
        .route("/api/experimental/machine/link", get(accept_empty))
        .route("/api/experimental/secret", get(accept_list).put(accept_empty).delete(accept_empty))
        .route("/api/experimental/push/settings", put(accept_empty))
        .route("/api/integration", get(accept_list))
        .route("/api/debug/location", get(debug_locations).delete(accept_empty))
        .route("/api/debug/heap-dump", post(accept_empty))
}
