use axum::{
    Json, Router,
    extract::{Path, Query, State},
    http::StatusCode,
    response::IntoResponse,
    routing::{delete, get, patch, post, put},
};
use serde_json::{Value, json};
use std::{
    collections::HashMap,
    path::{Component, PathBuf},
    sync::{Mutex, MutexGuard},
};

fn located(dir: &str, data: Value) -> Value {
    json!({"location": {"directory": dir}, "data": data})
}

fn err_body(status: StatusCode, tag: &str, message: String) -> (StatusCode, Json<Value>) {
    (
        status,
        Json(json!({"_tag": tag, "name": tag, "message": message.clone(), "data": {"message": message}})),
    )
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

// --- in-memory stores (no seeded secrets) ---

static CREDENTIALS: Mutex<Vec<Value>> = Mutex::new(Vec::new());
static PERMISSION_REQUESTS: Mutex<Vec<Value>> = Mutex::new(Vec::new());
static SAVED_PERMISSIONS: Mutex<Vec<Value>> = Mutex::new(Vec::new());
static FORM_REQUESTS: Mutex<Vec<Value>> = Mutex::new(Vec::new());

macro_rules! lock_store {
    ($name:ident, $store:ident) => {
        fn $name() -> MutexGuard<'static, Vec<Value>> {
            $store.lock().unwrap_or_else(|e| e.into_inner())
        }
    };
}
lock_store!(lock_credentials, CREDENTIALS);
lock_store!(lock_permission_requests, PERMISSION_REQUESTS);
lock_store!(lock_saved_permissions, SAVED_PERMISSIONS);
lock_store!(lock_forms, FORM_REQUESTS);

fn body_json(body: &[u8]) -> Value {
    serde_json::from_slice(body).unwrap_or_else(|_| json!({}))
}

async fn no_content() -> StatusCode {
    StatusCode::NO_CONTENT
}

// --- credential ---

async fn credential_list() -> Json<Value> {
    let data = lock_credentials().clone();
    Json(json!({"data": data}))
}

async fn credential_create(Json(body): Json<Value>) -> impl IntoResponse {
    let Some(integration_id) = body
        .get("integrationID")
        .or_else(|| body.get("integrationId"))
        .and_then(|v| v.as_str())
        .map(|s| s.to_owned())
    else {
        return err_body(
            StatusCode::BAD_REQUEST,
            "InvalidRequestError",
            "integrationID is required".to_string(),
        )
        .into_response();
    };
    let Some(value_raw) = body.get("value") else {
        return err_body(StatusCode::BAD_REQUEST, "InvalidRequestError", "value is required".to_string()).into_response();
    };
    let value = match value_raw {
        Value::String(s) => json!({"type": "key", "key": s}),
        other => other.clone(),
    };
    let id = body
        .get("id")
        .and_then(|v| v.as_str())
        .filter(|s| !s.is_empty())
        .map(|s| s.to_owned())
        .unwrap_or_else(|| crate::types::gen_id("cred"));
    let label = body.get("label").and_then(|v| v.as_str()).unwrap_or("").to_owned();
    let activate = body.get("activate").and_then(|v| v.as_bool()).unwrap_or(false);
    let entry = json!({
        "id": id,
        "integrationID": integration_id,
        "label": label,
        "active": activate,
        "value": value,
    });
    {
        let mut guard = lock_credentials();
        if activate {
            for existing in guard.iter_mut() {
                if let Some(obj) = existing.as_object_mut() {
                    obj.insert("active".to_string(), Value::Bool(false));
                }
            }
        }
        guard.push(entry.clone());
    }
    Json(json!({"data": entry})).into_response()
}

async fn credential_delete(Path(id): Path<String>) -> StatusCode {
    let mut guard = lock_credentials();
    guard.retain(|e| e.get("id").and_then(|v| v.as_str()) != Some(id.as_str()));
    StatusCode::NO_CONTENT
}

async fn credential_patch(Path(id): Path<String>, body: axum::body::Bytes) -> StatusCode {
    let patch = body_json(&body);
    if let Some(label) = patch.get("label").and_then(|v| v.as_str()) {
        let mut guard = lock_credentials();
        for entry in guard.iter_mut() {
            if entry.get("id").and_then(|v| v.as_str()) == Some(id.as_str()) {
                if let Some(obj) = entry.as_object_mut() {
                    obj.insert("label".to_string(), Value::String(label.to_owned()));
                }
            }
        }
    }
    StatusCode::NO_CONTENT
}

async fn credential_activate(Path(id): Path<String>) -> StatusCode {
    let mut guard = lock_credentials();
    for entry in guard.iter_mut() {
        let is_target = entry.get("id").and_then(|v| v.as_str()) == Some(id.as_str());
        if let Some(obj) = entry.as_object_mut() {
            obj.insert("active".to_string(), Value::Bool(is_target));
        }
    }
    StatusCode::NO_CONTENT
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

async fn fs_list(State(s): State<crate::AppState>, Query(q): Query<HashMap<String, String>>, body: axum::body::Bytes) -> impl IntoResponse {
    let mut rel = q.get("path").cloned();
    if rel.is_none() && !body.is_empty() {
        let parsed = body_json(&body);
        rel = parsed.get("path").and_then(|v| v.as_str()).map(|v| v.to_owned());
    }
    let rel = rel.unwrap_or_else(|| ".".to_string());
    let target = match confine(&s.directory, &rel) {
        Ok(p) => p,
        Err(e) => {
            return err_body(StatusCode::BAD_REQUEST, "InvalidRequestError", e).into_response();
        }
    };
    if !target.exists() {
        return err_body(StatusCode::NOT_FOUND, "FileNotFoundError", format!("not found: {rel}")).into_response();
    }
    let base = base_path(&s.directory);
    if target.is_file() {
        return Json(located(&s.directory, json!([fs_entry(&base, &target)]))).into_response();
    }
    match std::fs::read_dir(&target) {
        Ok(rd) => {
            let mut entries: Vec<PathBuf> = rd.filter_map(|e| e.ok().map(|e| e.path())).collect();
            entries.sort();
            let data: Vec<Value> = entries.iter().map(|p| fs_entry(&base, p)).collect();
            Json(located(&s.directory, json!(data))).into_response()
        }
        Err(e) => err_body(StatusCode::INTERNAL_SERVER_ERROR, "UnknownError", e.to_string()).into_response(),
    }
}

async fn fs_read(State(s): State<crate::AppState>, Path(path): Path<String>) -> impl IntoResponse {
    let target = match confine(&s.directory, &path) {
        Ok(p) => p,
        Err(e) => {
            return err_body(StatusCode::BAD_REQUEST, "InvalidRequestError", e).into_response();
        }
    };
    if !target.exists() {
        return err_body(StatusCode::NOT_FOUND, "FileNotFoundError", format!("not found: {path}")).into_response();
    }
    if target.is_dir() {
        return err_body(StatusCode::BAD_REQUEST, "InvalidRequestError", format!("is a directory: {path}")).into_response();
    }
    match std::fs::read(&target) {
        Ok(bytes) => (StatusCode::OK, [("content-type", "application/octet-stream")], bytes).into_response(),
        Err(e) => err_body(StatusCode::INTERNAL_SERVER_ERROR, "UnknownError", e.to_string()).into_response(),
    }
}

async fn fs_find(State(s): State<crate::AppState>, Query(q): Query<HashMap<String, String>>) -> impl IntoResponse {
    let pattern = q
        .get("pattern")
        .or_else(|| q.get("query"))
        .or_else(|| q.get("q"))
        .cloned()
        .unwrap_or_default();
    let limit = q.get("limit").and_then(|v| v.parse::<usize>().ok()).unwrap_or(100).clamp(1, 1000);
    let rel = q.get("path").cloned().unwrap_or_else(|| ".".to_string());
    let root = match confine(&s.directory, &rel) {
        Ok(p) => p,
        Err(e) => {
            return err_body(StatusCode::BAD_REQUEST, "InvalidRequestError", e).into_response();
        }
    };
    if !root.exists() {
        return err_body(StatusCode::NOT_FOUND, "FileNotFoundError", format!("not found: {rel}")).into_response();
    }
    let base = base_path(&s.directory);
    let mut data: Vec<Value> = Vec::new();
    if root.is_file() {
        data.push(fs_entry(&base, &root));
    } else {
        walk_files(&root, &base, &mut data, &pattern, q.get("type").map(|v| v.as_str()), limit);
    }
    Json(located(&s.directory, json!(data))).into_response()
}

async fn fs_write(
    State(s): State<crate::AppState>,
    Query(q): Query<HashMap<String, String>>,
    body: axum::body::Bytes,
) -> impl IntoResponse {
    let mut content = body.to_vec();
    let mut raw_path = q.get("path").cloned();
    // Accept either spec-style raw body + ?path=, or a JSON {path, content} body.
    if let Ok(Value::Object(map)) = serde_json::from_slice::<Value>(&body) {
        let keys_ok = map
            .keys()
            .all(|k| matches!(k.as_str(), "path" | "content" | "contents" | "data" | "text" | "directory"));
        if keys_ok {
            let field = ["content", "contents", "text", "data"]
                .iter()
                .find_map(|k| map.get(*k).and_then(|v| v.as_str()));
            if let Some(text) = field {
                content = text.as_bytes().to_vec();
            }
            if raw_path.is_none() {
                raw_path = map.get("path").and_then(|v| v.as_str()).map(|v| v.to_owned());
            }
        }
    }
    let Some(raw_path) = raw_path.filter(|p| !p.is_empty()) else {
        return err_body(StatusCode::BAD_REQUEST, "InvalidRequestError", "path is required".to_string()).into_response();
    };
    let target = match confine(&s.directory, &raw_path) {
        Ok(p) => p,
        Err(e) => {
            return err_body(StatusCode::BAD_REQUEST, "InvalidRequestError", e).into_response();
        }
    };
    if let Some(parent) = target.parent() {
        if !parent.as_os_str().is_empty() {
            if let Err(e) = std::fs::create_dir_all(parent) {
                return err_body(StatusCode::INTERNAL_SERVER_ERROR, "UnknownError", e.to_string()).into_response();
            }
        }
    }
    match std::fs::write(&target, &content) {
        Ok(()) => Json(located(&s.directory, json!({"path": target.display().to_string()}))).into_response(),
        Err(e) => err_body(StatusCode::INTERNAL_SERVER_ERROR, "UnknownError", e.to_string()).into_response(),
    }
}

// --- permission ---

fn payload_error(message: &str) -> (StatusCode, Json<Value>) {
    (
        StatusCode::BAD_REQUEST,
        Json(json!({
            "_tag": "InvalidRequestError",
            "name": "InvalidRequestError",
            "kind": "Payload",
            "message": message,
            "data": {"message": message},
        })),
    )
}

fn permission_not_found(request_id: &str) -> (StatusCode, Json<Value>) {
    let message = format!("Permission request not found: {request_id}");
    (
        StatusCode::NOT_FOUND,
        Json(json!({
            "_tag": "PermissionNotFoundError",
            "name": "PermissionNotFoundError",
            "requestID": request_id,
            "message": message.clone(),
            "data": {"message": message, "requestID": request_id},
        })),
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
                Json(json!({
                    "_tag": "ConflictError",
                    "name": "ConflictError",
                    "resource": id.clone(),
                    "message": message.clone(),
                    "data": {"message": message, "resource": id},
                })),
            )
                .into_response();
        }
        guard.push(entry);
    }
    Json(json!({"data": {"id": id, "effect": effect}})).into_response()
}

async fn permission_list_for_session(Path(session_id): Path<String>) -> Json<Value> {
    let guard = lock_permission_requests();
    let data: Vec<Value> = guard
        .iter()
        .filter(|e| e.get("sessionID").and_then(|v| v.as_str()) == Some(session_id.as_str()))
        .cloned()
        .collect();
    Json(json!({"data": data}))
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

async fn permission_reply(Path((session_id, request_id)): Path<(String, String)>, body: axum::body::Bytes) -> impl IntoResponse {
    // Absent/empty body keeps legacy default "once"; present-but-invalid is a payload error.
    let decision = if body.is_empty() {
        "once".to_string()
    } else {
        let parsed: Value = match serde_json::from_slice(&body) {
            Ok(v) => v,
            Err(_) => return payload_error("request body must be valid JSON").into_response(),
        };
        match parsed.get("decision") {
            None | Some(Value::Null) => "once".to_string(),
            Some(Value::String(s)) if matches!(s.as_str(), "once" | "always" | "reject") => s.clone(),
            Some(_) => return payload_error("decision must be one of: once, always, reject").into_response(),
        }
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
            Json(json!({
                "_tag": "PermissionSavedNotFoundError",
                "name": "PermissionSavedNotFoundError",
                "id": id.clone(),
                "message": message.clone(),
                "data": {"message": message, "id": id},
            })),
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
            Json(json!({
                "_tag": "ConflictError",
                "name": "ConflictError",
                "resource": id.clone(),
                "message": message.clone(),
                "data": {"message": message, "resource": id},
            })),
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

// --- pty / shell shape stubs ---

fn pty_shape(id: &str, dir: &str, title: &str, command: &str, args: Value, status: &str) -> Value {
    json!({
        "id": id,
        "title": title,
        "command": command,
        "args": args,
        "cwd": dir,
        "status": status,
        "pid": 0,
    })
}

async fn pty_create(State(s): State<crate::AppState>, body: axum::body::Bytes) -> Json<Value> {
    let parsed = body_json(&body);
    let id = crate::types::gen_id("pty");
    let title = parsed.get("title").and_then(|v| v.as_str()).unwrap_or("pty");
    let command = parsed.get("command").and_then(|v| v.as_str()).unwrap_or("");
    let cwd = parsed.get("cwd").and_then(|v| v.as_str()).unwrap_or(&s.directory);
    let args = parsed.get("args").cloned().unwrap_or_else(|| json!([]));
    Json(located(&s.directory, pty_shape(&id, cwd, title, command, args, "running")))
}

async fn pty_get(State(s): State<crate::AppState>, Path(id): Path<String>) -> Json<Value> {
    Json(located(&s.directory, pty_shape(&id, &s.directory, "", "", json!([]), "exited")))
}

async fn pty_update(State(s): State<crate::AppState>, Path(id): Path<String>, body: axum::body::Bytes) -> Json<Value> {
    let parsed = body_json(&body);
    let title = parsed.get("title").and_then(|v| v.as_str()).unwrap_or("");
    Json(located(&s.directory, pty_shape(&id, &s.directory, title, "", json!([]), "exited")))
}

async fn pty_delete(Path(_id): Path<String>) -> StatusCode {
    StatusCode::NO_CONTENT
}

async fn pty_connect_token(State(s): State<crate::AppState>, Path(_id): Path<String>) -> Json<Value> {
    Json(located(
        &s.directory,
        json!({"ticket": crate::types::gen_id("ticket"), "expires_in": 300}),
    ))
}

fn shell_shape(id: &str, dir: &str, command: &str, status: &str) -> Value {
    json!({
        "id": id,
        "status": status,
        "command": command,
        "cwd": dir,
        "shell": "/bin/bash",
        "file": "",
        "metadata": {},
        "time": {"started": crate::types::now_ms()},
    })
}

async fn shell_create(State(s): State<crate::AppState>, body: axum::body::Bytes) -> Json<Value> {
    let parsed = body_json(&body);
    let id = crate::types::gen_id("sh");
    let command = parsed.get("command").and_then(|v| v.as_str()).unwrap_or("");
    let cwd = parsed.get("cwd").and_then(|v| v.as_str()).unwrap_or(&s.directory);
    Json(located(&s.directory, shell_shape(&id, cwd, command, "running")))
}

async fn shell_get(State(s): State<crate::AppState>, Path(id): Path<String>) -> Json<Value> {
    Json(located(&s.directory, shell_shape(&id, &s.directory, "", "exited")))
}

async fn shell_delete(Path(_id): Path<String>) -> StatusCode {
    StatusCode::NO_CONTENT
}

async fn shell_output(State(s): State<crate::AppState>, Path(_id): Path<String>) -> Json<Value> {
    Json(located(
        &s.directory,
        json!({"output": "", "cursor": 0, "size": 0, "truncated": false}),
    ))
}

async fn worktree_refresh(_body: axum::body::Bytes) -> StatusCode {
    StatusCode::NO_CONTENT
}

async fn project_list(State(s): State<crate::AppState>) -> Json<Value> {
    Json(
        json!([{"id":"global","canonical":s.directory,"time":{"created":crate::types::now_ms(),"updated":crate::types::now_ms()},"sandboxes":[]}]),
    )
}
async fn vcs_info(State(s): State<crate::AppState>) -> Json<Value> {
    Json(located(&s.directory, json!({"branch":{}})))
}
async fn vcs_status(State(s): State<crate::AppState>) -> Json<Value> {
    Json(located(&s.directory, json!({"files":[]})))
}
async fn vcs_branches(State(s): State<crate::AppState>) -> Json<Value> {
    Json(located(&s.directory, json!([])))
}
async fn vcs_diff(State(s): State<crate::AppState>) -> Json<Value> {
    Json(located(&s.directory, json!([])))
}
async fn vcs_base(State(s): State<crate::AppState>) -> Json<Value> {
    Json(located(&s.directory, json!({})))
}
async fn config_shell(State(s): State<crate::AppState>) -> Json<Value> {
    Json(located(&s.directory, json!([{"id":"bash","path":"/bin/bash"}])))
}

async fn accept_empty(State(s): State<crate::AppState>) -> Json<Value> {
    Json(located(&s.directory, json!({})))
}
async fn accept_list(State(s): State<crate::AppState>) -> Json<Value> {
    Json(located(&s.directory, json!([])))
}
async fn generate_stub() -> Json<Value> {
    Json(json!({"text":"","usage":{"inputTokens":0,"outputTokens":0}}))
}


async fn mcp_resource_catalog(State(s): State<crate::AppState>) -> Json<Value> {
    Json(located(&s.directory, json!({"resources": [], "templates": []})))
}

async fn rpc_call(
    axum::extract::Path((_rpc_id, _method)): axum::extract::Path<(String, String)>,
) -> impl axum::response::IntoResponse {
    (
        axum::http::StatusCode::BAD_REQUEST,
        Json(json!({"_tag": "RpcError", "type": "rpc.unavailable", "message": "no plugin RPC handlers registered", "data": null})),
    )
}


pub fn purge_session_interactions(session_id: &str) {
    lock_permission_requests().retain(|r| r.get("sessionID").and_then(|v| v.as_str()) != Some(session_id));
    lock_forms().retain(|r| r.get("sessionID").and_then(|v| v.as_str()) != Some(session_id));
}

async fn list_forms(State(s): State<crate::AppState>) -> Json<Value> {
    Json(located(&s.directory, Value::Array(lock_forms().clone())))
}

async fn session_forms(State(s): State<crate::AppState>, axum::extract::Path(id): axum::extract::Path<String>) -> Json<Value> {
    let rows: Vec<Value> = lock_forms().iter().filter(|r| r.get("sessionID").and_then(|v| v.as_str()) == Some(id.as_str())).cloned().collect();
    Json(located(&s.directory, Value::Array(rows)))
}

async fn create_form(
    State(s): State<crate::AppState>,
    axum::extract::Path(id): axum::extract::Path<String>,
    Json(body): Json<Value>,
) -> Json<Value> {
    let form = json!({
        "id": crate::types::gen_id("form"),
        "sessionID": id,
        "title": body.get("title").cloned().unwrap_or(json!("")),
        "fields": body.get("fields").cloned().unwrap_or(json!([])),
        "time": {"created": crate::types::now_ms()},
    });
    lock_forms().push(form.clone());
    Json(json!({"data": form}))
}

async fn delete_form(axum::extract::Path((_sid, fid)): axum::extract::Path<(String, String)>) -> impl axum::response::IntoResponse {
    lock_forms().retain(|r| r.get("id").and_then(|v| v.as_str()) != Some(fid.as_str()));
    axum::http::StatusCode::NO_CONTENT
}

pub fn router() -> Router<crate::AppState> {
    Router::new()
        .route("/api/plugin", get(list_plugins))
        .route("/api/plugin/gui", get(accept_empty))
        .route("/api/plugin/check", post(accept_empty))
        .route("/api/plugin/update", post(accept_empty))
        .route("/api/mcp", get(list_mcp))
        .route("/api/rpc/{rpcID}/{method}", post(rpc_call))
        .route("/api/mcp/resource", get(mcp_resource_catalog))
        .route("/api/credential", get(credential_list).post(credential_create))
        .route("/api/credential/{credentialID}", patch(credential_patch).delete(credential_delete))
        .route("/api/credential/{credentialID}/activate", post(credential_activate))
        .route("/api/project", get(project_list))
        .route("/api/form", get(list_forms))
        .route("/api/session/{sessionID}/form", get(session_forms).post(create_form))
        .route("/api/session/{sessionID}/form/{formID}", axum::routing::delete(delete_form))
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
        .route("/api/fs/list", get(fs_list).post(fs_list))
        .route("/api/fs/find", get(fs_find))
        .route("/api/fs/read/{*path}", get(fs_read))
        .route("/api/experimental/fs/write", post(fs_write))
        .route("/api/pty", get(list_pty).post(pty_create))
        .route("/api/pty/{ptyID}", get(pty_get).put(pty_update).delete(pty_delete))
        .route("/api/pty/{ptyID}/connect-token", post(pty_connect_token))
        .route("/api/shell", get(list_shell).post(shell_create))
        .route("/api/shell/{id}", get(shell_get).delete(shell_delete))
        .route("/api/shell/{id}/output", get(shell_output))
        .route("/api/reference", get(list_references))
        .route("/api/worktree", get(list_worktrees).post(accept_empty).delete(no_content))
        .route("/api/worktree/refresh", post(worktree_refresh))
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
