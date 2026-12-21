use super::*;

// --- experimental MCP routes ---
// Port of protocol/groups/mcp.ts routes + handlers/mcp.ts error mapping.
// Configured/runtime-added local stdio servers are backed by
// `mcp_runtime` (spawn + handshake + tools/list cache); the in-memory store
// below remains for MCP Apps bookkeeping and legacy fixtures.

pub(crate) fn mcp_not_found(server: &str) -> axum::response::Response {
    err_status(
        StatusCode::NOT_FOUND,
        crate::types::not_found("McpServerNotFoundError", "server", server),
    )
}

pub(crate) fn mcp_configured(state_dir: &str, server: &str) -> bool {
    crate::mcp_runtime::server_configured(state_dir, server)
}

pub(crate) fn mcp_apps_enabled(state_dir: &str) -> bool {
    if let Some(value) = dir_config_raw(state_dir)
        .pointer("/experimental/mcp_apps")
        .and_then(|v| v.as_bool())
    {
        return value;
    }
    crate::config::feature_flag_enabled(state_dir, "mcp_apps")
}

pub(crate) fn mcp_mapped_tool_name(server: &str, tool: &str) -> String {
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

pub(crate) fn mcp_tool_offered_to_app(tool: &Value) -> bool {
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

pub(crate) fn mcp_tool_offered_for_legacy_entry(entry: &Value, tool_name: &str) -> bool {
    let connected = entry.get("_connected").and_then(Value::as_bool).unwrap_or(false);
    let offered = entry
        .pointer("/config/tools")
        .and_then(Value::as_array)
        .is_some_and(|tools| tools.iter().any(|tool| tool.as_str() == Some(tool_name)));
    connected && offered
}

pub(crate) async fn mcp_list(State(s): State<crate::AppState>) -> Json<Value> {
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

pub(crate) async fn mcp_add(State(s): State<crate::AppState>, Path(server): Path<String>, body: axum::body::Bytes) -> impl IntoResponse {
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

pub(crate) async fn mcp_remove(State(s): State<crate::AppState>, Path(server): Path<String>) -> impl IntoResponse {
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

pub(crate) async fn mcp_connect(State(s): State<crate::AppState>, Path(server): Path<String>) -> impl IntoResponse {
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

pub(crate) async fn mcp_disconnect(State(s): State<crate::AppState>, Path(server): Path<String>) -> impl IntoResponse {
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

pub(crate) fn mcp_app_forbidden(message: &str) -> axum::response::Response {
    err_status(StatusCode::FORBIDDEN, crate::types::err_body("ForbiddenError", message, Vec::new()))
}

pub(crate) async fn mcp_app_call(
    State(s): State<crate::AppState>,
    Path(server): Path<String>,
    body: axum::body::Bytes,
) -> impl IntoResponse {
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
            metadata: serde_json::json!({}),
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

pub(crate) async fn mcp_app_resource(
    State(s): State<crate::AppState>,
    Path(server): Path<String>,
    body: axum::body::Bytes,
) -> impl IntoResponse {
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

pub(crate) async fn mcp_server_capabilities_route(State(s): State<crate::AppState>, Path(server): Path<String>) -> impl IntoResponse {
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
