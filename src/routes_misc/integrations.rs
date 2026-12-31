use super::*;

// --- integration registry (docs/spec/openapi.json Integration.*) ---

pub(crate) static INTEGRATION_ATTEMPTS: Mutex<Vec<Value>> = Mutex::new(Vec::new());
pub(crate) static WELLKNOWN_URLS: Mutex<Vec<String>> = Mutex::new(Vec::new());

pub(crate) fn lock_integration_attempts() -> MutexGuard<'static, Vec<Value>> {
    INTEGRATION_ATTEMPTS.lock().unwrap_or_else(|e| e.into_inner())
}

pub(crate) fn known_integration(id: &str) -> Option<(&'static str, Value)> {
    match id {
        "openrouter" => Some((
            "OpenRouter",
            json!([{"type": "key"}, {"type": "env", "names": ["OPENROUTER_API_KEY"]}]),
        )),
        "vercel" => Some((
            "Vercel AI Gateway",
            json!([{"type": "key"}, {"type": "env", "names": ["AI_GATEWAY_API_KEY", "VERCEL_OIDC_TOKEN"]}]),
        )),
        "refuseless" => Some((
            "Refuseless",
            json!([{"type": "key"}, {"type": "env", "names": ["REFUSELESS_API_KEY"]}]),
        )),
        "opencode" => Some((
            "OpenCode",
            json!([{"id": "oauth", "type": "oauth", "label": "Sign in to OpenCode"}, {"type": "key"}]),
        )),
        "openai" => Some((
            "OpenAI",
            json!([{"id": "chatgpt-browser", "type": "oauth", "label": "Codex browser"}, {"type": "key"}]),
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
pub(crate) fn mcp_integrations_for(directory: &str) -> Vec<(String, String)> {
    let raw = dir_config_raw(directory);
    let mut out: Vec<(String, String)> = Vec::new();
    let mut policy_docs: Option<Vec<Value>> = None;
    let mut consider = |name: &str, cfg: &Value, out: &mut Vec<(String, String)>| {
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
        let docs = policy_docs.get_or_insert_with(|| crate::config::policy_documents(directory));
        if policy_match_effect_in_documents(docs, "mcp.use", name).as_deref() == Some("deny") {
            return;
        }
        let id = crate::routes_misc::mcp_integration_id(name, url);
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

pub(crate) fn is_mcp_integration(directory: &str, id: &str) -> bool {
    id.starts_with("mcp_") && mcp_integrations_for(directory).iter().any(|(mid, _)| mid == id)
}

pub(crate) fn integration_info(db: &crate::storage::Db, directory: &str, id: &str) -> Option<Value> {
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
        let mut connections = connections;
        if let Some(items) = methods.as_array() {
            for method in items
                .iter()
                .filter(|method| method.get("type").and_then(Value::as_str) == Some("env"))
            {
                if let Some(names) = method.get("names").and_then(Value::as_array) {
                    for env_name in names.iter().filter_map(Value::as_str) {
                        if std::env::var(env_name).ok().is_some_and(|value| !value.trim().is_empty()) {
                            let connection = json!({"type": "env", "name": env_name});
                            if !connections.contains(&connection) {
                                connections.push(connection);
                            }
                        }
                    }
                }
            }
        }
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

pub(crate) fn integration_not_found(id: &str) -> axum::response::Response {
    err_status(
        StatusCode::NOT_FOUND,
        crate::types::err_body(
            "IntegrationNotFoundError",
            &format!("Integration not found: {id}"),
            vec![("integrationID", json!(id))],
        ),
    )
}

pub(crate) fn integration_attempt_not_found(integration_id: &str, attempt_id: &str) -> axum::response::Response {
    err_status(
        StatusCode::NOT_FOUND,
        crate::types::err_body(
            "IntegrationAttemptNotFoundError",
            &format!("Integration attempt not found: {attempt_id}"),
            vec![("integrationID", json!(integration_id)), ("attemptID", json!(attempt_id))],
        ),
    )
}

pub(crate) fn attempt_times(entry: &Value) -> Value {
    json!({"created": entry.get("created").cloned().unwrap_or(json!(0)), "expires": entry.get("expires").cloned().unwrap_or(json!(0))})
}

pub(crate) fn new_attempt(integration_id: &str, kind: &str, method_id: &str, label: &str) -> Value {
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

pub(crate) fn find_attempt<'a>(guard: &'a [Value], integration_id: &str, attempt_id: &str, kind: &str) -> Option<&'a Value> {
    guard.iter().find(|e| {
        e.get("integrationID").and_then(|v| v.as_str()) == Some(integration_id)
            && e.get("attemptID").and_then(|v| v.as_str()) == Some(attempt_id)
            && e.get("kind").and_then(|v| v.as_str()) == Some(kind)
    })
}

pub(crate) async fn integration_list(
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
    let policy_docs = crate::config::policy_documents(&dir);
    let mut data: Vec<Value> = [
        "openrouter",
        "opencode",
        "vercel",
        "refuseless",
        "openai",
        "exa",
        "firecrawl",
        "parallel",
        "tavily",
        "tinyfish",
    ]
    .iter()
    .filter(|id| policy_match_effect_in_documents(&policy_docs, "integration.connect", id).as_deref() != Some("deny"))
    .filter_map(|id| integration_info(&s.engine.db, &dir, id))
    .collect();
    for (mid, _) in mcp_integrations_for(&dir) {
        if let Some(info) = integration_info(&s.engine.db, &dir, &mid) {
            data.push(info);
        }
    }
    Json(located(&dir, json!(data))).into_response()
}

pub(crate) async fn integration_get(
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

/// GET on the wellknown route is not a method for this endpoint; upstream
/// answers an empty 404 (matching an unknown route) instead of 405.
pub(crate) async fn integration_wellknown_get() -> impl IntoResponse {
    (StatusCode::NOT_FOUND, "").into_response()
}

pub(crate) async fn integration_wellknown(State(s): State<crate::AppState>, body: axum::body::Bytes) -> impl IntoResponse {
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

pub(crate) async fn integration_connect_external(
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
pub(crate) enum OAuthAttemptState {
    Pending,
    Processing,
    Complete,
    Failed,
    Expired,
}

pub(crate) struct OAuthAttempt {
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

pub(crate) static OAUTH_ATTEMPTS: Mutex<Vec<OAuthAttempt>> = Mutex::new(Vec::new());

pub(crate) const OAUTH_ATTEMPT_RETENTION_MS: i64 = 300_000;
pub(crate) const OAUTH_MAX_ATTEMPTS: usize = 128;

pub(crate) fn lock_oauth_attempts() -> MutexGuard<'static, Vec<OAuthAttempt>> {
    OAUTH_ATTEMPTS.lock().unwrap_or_else(|error| error.into_inner())
}

pub(crate) enum OAuthCompleteError {
    NotFound,
    InvalidState(String),
    Exchange(String),
    Storage,
}

pub(crate) fn integration_method_not_found(integration_id: &str, method_id: &str) -> axum::response::Response {
    err_status(
        StatusCode::NOT_FOUND,
        crate::types::err_body(
            "IntegrationMethodNotFoundError",
            &format!("Integration method not found: {method_id}"),
            vec![("integrationID", json!(integration_id)), ("methodID", json!(method_id))],
        ),
    )
}

pub(crate) fn oauth_method_from_info(info: &Value, method_id: &str) -> Option<Value> {
    info.get("methods")?.as_array()?.iter().find_map(|method| {
        (method.get("id").and_then(Value::as_str) == Some(method_id) && method.get("type").and_then(Value::as_str) == Some("oauth"))
            .then(|| method.clone())
    })
}

pub(crate) fn expire_oauth_attempt_locked(attempt: &mut OAuthAttempt) -> Option<tokio::task::JoinHandle<()>> {
    if !matches!(attempt.state, OAuthAttemptState::Pending | OAuthAttemptState::Processing) {
        return None;
    }
    attempt.state = OAuthAttemptState::Expired;
    attempt.message = None;
    attempt.oauth_state.clear();
    attempt.verifier.clear();
    attempt.callback_task.take()
}

pub(crate) fn expire_oauth_attempt_by_id(attempt_id: &str) {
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

pub(crate) async fn abort_oauth_task(handle: Option<tokio::task::JoinHandle<()>>) {
    if let Some(handle) = handle {
        handle.abort();
        let _ = handle.await;
    }
}

pub(crate) fn prune_oauth_attempts() {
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

pub(crate) fn oauth_attempt_status_value(attempt: &OAuthAttempt) -> Value {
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

pub(crate) enum OAuthCallbackPrepareError {
    BothBusy(Vec<u16>),
    Io(String),
}

pub(crate) struct PreparedOAuthCallback {
    redirect_uri: String,
    receiver: Option<tokio::sync::oneshot::Receiver<Result<crate::oauth_callback::CallbackQuery, String>>>,
    task: Option<tokio::task::JoinHandle<()>>,
}

pub(crate) async fn oauth_bind_with_retry(
    port: u16,
    attempts: usize,
    delay: std::time::Duration,
) -> std::io::Result<tokio::net::TcpListener> {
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

pub(crate) async fn cancel_stale_oauth_listener(port: u16) {
    if let Ok(client) = crate::client_builder()
        .timeout(std::time::Duration::from_secs(2))
        .redirect(reqwest::redirect::Policy::none())
        .build()
    {
        let _ = client.get(format!("http://localhost:{port}/cancel")).send().await;
    }
}

pub(crate) fn start_validated_callback(
    listener: tokio::net::TcpListener,
    path: String,
    state: &str,
) -> (
    tokio::sync::oneshot::Receiver<Result<crate::oauth_callback::CallbackQuery, String>>,
    tokio::task::JoinHandle<()>,
) {
    crate::oauth_callback::start_validated_callback_server_on(listener, path, state.to_owned())
}

fn registered_loopback_port(client: &Value, path: &str) -> Option<u16> {
    client
        .get("redirect_uris")
        .and_then(Value::as_array)?
        .iter()
        .filter_map(Value::as_str)
        .filter_map(|value| reqwest::Url::parse(value).ok())
        .find(|url| url.host_str() == Some("127.0.0.1") && url.path() == path && url.port().is_some())
        .and_then(|url| url.port())
}

pub(crate) async fn prepare_oauth_callback(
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
        OAuthCallbackPlan::EphemeralPreferred { path, port } => {
            let preferred = tokio::net::TcpListener::bind((std::net::Ipv4Addr::LOCALHOST, port)).await;
            let (listener, actual_port) = match preferred {
                Ok(listener) => (listener, port),
                Err(_) => {
                    let listener = tokio::net::TcpListener::bind((std::net::Ipv4Addr::LOCALHOST, 0))
                        .await
                        .map_err(|error| OAuthCallbackPrepareError::Io(error.to_string()))?;
                    let actual = listener
                        .local_addr()
                        .map_err(|error| OAuthCallbackPrepareError::Io(error.to_string()))?
                        .port();
                    (listener, actual)
                }
            };
            let (receiver, task) = start_validated_callback(listener, path.clone(), oauth_state);
            Ok(PreparedOAuthCallback {
                redirect_uri: crate::oauth_callback::callback_url(actual_port, &path),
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

pub(crate) fn openai_oauth_both_busy_message(ports: &[u16]) -> String {
    if ports == [1455, 1457] {
        "OpenAI browser login needs local port 1455 or 1457, but both are already in use. Stop the processes using those ports or choose Codex device code, then try again.".to_owned()
    } else if let [first, second] = ports {
        format!(
            "OpenAI browser login needs local port {first} or {second}, but both are already in use. Stop the processes using those ports or choose Codex device code, then try again."
        )
    } else if let [first] = ports {
        format!(
            "OpenAI browser login needs local port {first}, but it is already in use. Stop the process using that port or choose Codex device code, then try again."
        )
    } else {
        "OpenAI browser login needs a local callback port, but the configured ports are already in use. Stop the processes using those ports or choose Codex device code, then try again.".to_owned()
    }
}

pub(crate) fn fail_oauth_attempt_by_id(attempt_id: &str, message: String) {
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

pub(crate) fn spawn_oauth_callback_monitor(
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

pub(crate) fn spawn_oauth_expiry_task(attempt_id: String, ttl_ms: i64) {
    let wait_ms = u64::try_from(ttl_ms.max(1)).unwrap_or(600_000);
    tokio::spawn(async move {
        tokio::time::sleep(std::time::Duration::from_millis(wait_ms)).await;
        expire_oauth_attempt_by_id(&attempt_id);
    });
}

pub(crate) async fn complete_oauth_attempt_exchange(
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

pub(crate) async fn integration_oauth_begin(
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
    let mut provider = match OAuthProviderConfig::for_method(&integration_id, method_id, &dir, mcp_name.as_deref()) {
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
    let existing_client = if integration_id.starts_with("mcp_") {
        s.engine
            .db
            .list_credentials_for(&integration_id)
            .ok()
            .and_then(|entries| entries.last().cloned())
            .and_then(|entry| entry.pointer("/value/metadata/client").cloned())
    } else {
        None
    };
    if let Some(client) = existing_client.as_ref()
        && let crate::oauth_flow::OAuthCallbackPlan::Ephemeral { path } = &provider.callback
        && provider.redirect_uri.is_none()
        && let Some(port) = registered_loopback_port(client, path)
    {
        provider.callback = crate::oauth_flow::OAuthCallbackPlan::EphemeralPreferred { path: path.clone(), port };
    }
    let mut prepared = match prepare_oauth_callback(&provider, &oauth_state).await {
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
    if integration_id.starts_with("mcp_") {
        if let Err(message) = provider
            .resolve_mcp_discovery(&prepared.redirect_uri, existing_client.as_ref())
            .await
        {
            abort_oauth_task(prepared.task.take()).await;
            return err_status(
                StatusCode::BAD_REQUEST,
                crate::types::err_body("InvalidRequestError", &message, vec![("kind", json!("integration_authorization"))]),
            )
            .into_response();
        }
    }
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

pub(crate) async fn integration_oauth_status(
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

pub(crate) async fn integration_oauth_complete(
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

pub(crate) async fn integration_oauth_cancel(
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

pub(crate) async fn integration_command_begin(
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

pub(crate) async fn integration_command_status(
    State(s): State<crate::AppState>,
    Path((integration_id, attempt_id)): Path<(String, String)>,
) -> impl IntoResponse {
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

pub(crate) async fn integration_command_cancel(
    State(s): State<crate::AppState>,
    Path((integration_id, attempt_id)): Path<(String, String)>,
) -> impl IntoResponse {
    let _ = s;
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
pub(crate) static SHELL_MACHINE_HANDLES: std::sync::LazyLock<Mutex<HashMap<String, crate::machine_driver::ProcessHandle>>> =
    std::sync::LazyLock::new(|| Mutex::new(HashMap::new()));

pub(crate) fn lock_shell_machine_handles() -> MutexGuard<'static, HashMap<String, crate::machine_driver::ProcessHandle>> {
    SHELL_MACHINE_HANDLES.lock().unwrap_or_else(|e| e.into_inner())
}

pub(crate) fn shell_machine_handle_insert(id: &str, handle: crate::machine_driver::ProcessHandle) {
    lock_shell_machine_handles().insert(id.to_owned(), handle);
}

pub(crate) fn shell_machine_handle_take(id: &str) -> Option<crate::machine_driver::ProcessHandle> {
    lock_shell_machine_handles().remove(id)
}

pub(crate) fn shell_machine_handle_remove(id: &str) {
    lock_shell_machine_handles().remove(id);
}

/// Machine-cwd candidate for `shell_create`: the historic
/// `<machine>:/abs` prefix (`machine_prefix`) plus the files leg's
/// `<machine>:~` / `<machine>:~/…` rests (`parse_machine_path`, round43
/// §3 gate & parse). Returns `(machine, rest)`.
pub(crate) fn shell_machine_candidate(cwd_raw: &str) -> Option<(String, String)> {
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

pub(crate) fn shell_entry_exists(id: &str) -> bool {
    lock_shell_runs().iter().any(|e| e.get("id").and_then(|v| v.as_str()) == Some(id))
}

/// Append the not-yet-seen tail of a driver output snapshot to the
/// watcher buffer (capped at `CAPTURE_CAP_BYTES`, round43 §3). A
/// snapshot shorter than `seen` is a driver retraction: restart from it.
pub(crate) fn shell_machine_buf_append(buf: &mut Vec<u8>, seen: &mut usize, snapshot: &[u8]) {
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
pub(crate) fn shell_machine_write_output(id: &str, buf: &[u8]) -> bool {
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

pub(crate) fn shell_publish(bus: &crate::events::EventBus, ty: &str, data: Value) {
    bus.publish(bus.envelope(ty, None, data));
}

/// `metadata.sessionID` is the only session association upstream's Shell service understands.
pub(crate) fn shell_metadata_session_id(metadata: &Value) -> Option<String> {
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
pub(crate) fn shell_emit(s: &crate::AppState, ty: &str, data: Value, session_id: Option<&str>) {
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

pub(crate) const SHELL_EXITED_LIMIT: usize = 25;
pub(crate) const SHELL_CAPTURE_MAX_BYTES: usize = 64 * 1024 * 1024;
pub(crate) const SHELL_RETENTION_MS: u64 = 7 * 24 * 60 * 60 * 1000;
pub(crate) static SHELL_EXIT_SEQ: AtomicU64 = AtomicU64::new(0);

pub(crate) fn shell_next_exit_order() -> u64 {
    SHELL_EXIT_SEQ.fetch_add(1, Ordering::Relaxed) + 1
}

/// Upstream `Global.data` layout: `$XDG_DATA_HOME/opencode/shell/<project>/<id>.out`
/// (or `~/.local/share/opencode/shell/...`). Overridable for tests/deployments.
pub(crate) fn shell_data_root() -> PathBuf {
    let root = crate::types::env_var_os_compat("OPENCODE_RUST_SHELL_DIR")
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

pub(crate) fn shell_project_key(directory: &str) -> String {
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

pub(crate) fn shell_output_dir(directory: &str) -> PathBuf {
    shell_data_root().join(shell_project_key(directory))
}

pub(crate) fn shell_ensure_output_dir(dir: &std::path::Path) -> std::io::Result<()> {
    std::fs::create_dir_all(dir)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        let _ = std::fs::set_permissions(dir, std::fs::Permissions::from_mode(0o700));
    }
    Ok(())
}

pub(crate) fn shell_capture_file(directory: &str, id: &str) -> Result<(String, std::fs::File), String> {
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

pub(crate) fn shell_is_capture_name(name: &str) -> bool {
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

pub(crate) fn shell_cleanup_expired_in(root: &std::path::Path) {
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

pub(crate) fn shell_remove_capture_file(file: &str) {
    if file.is_empty() {
        return;
    }
    let path = std::path::Path::new(file);
    let _ = std::fs::remove_file(path);
    if let Some(parent) = path.parent() {
        let _ = std::fs::remove_dir(parent);
    }
}

pub(crate) struct ShellEviction {
    id: String,
    file: Option<String>,
    session_id: Option<String>,
}

/// Evict terminal shells past the 25-entry retention cap, oldest exit first.
/// Running shells are never considered. The caller drops the store lock before
/// deleting files and publishing `shell.deleted`.
pub(crate) fn shell_enforce_retention_locked(guard: &mut Vec<Value>) -> Vec<ShellEviction> {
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

/// Register a session-owned shell record in the process-local shell table.
pub(crate) fn shell_register(entry: Value) {
    let mut guard = lock_shell_runs();
    guard.push(entry);
    let evicted = shell_enforce_retention_locked(&mut guard);
    drop(guard);
    for item in evicted {
        if let Some(file) = &item.file {
            shell_remove_capture_file(file);
        }
    }
}

/// Mark a registered shell finished and return its updated wire `Info`.
pub(crate) fn shell_mark_finished(id: &str, status: &str, exit: Option<i32>, output: &str) -> Option<Value> {
    let mut guard = lock_shell_runs();
    let pos = guard.iter().position(|e| e.get("id").and_then(Value::as_str) == Some(id))?;
    let started = guard[pos]
        .pointer("/time/started")
        .cloned()
        .unwrap_or_else(|| json!(crate::types::now_ms()));
    if let Some(obj) = guard[pos].as_object_mut() {
        obj.insert("_output".to_string(), Value::String(output.to_string()));
        obj.insert("status".to_string(), json!(status));
        if let Some(code) = exit {
            obj.insert("exit".to_string(), json!(code));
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
    let info = shell_info(&guard[pos]);
    let _evicted = shell_enforce_retention_locked(&mut guard);
    Some(info)
}

pub(crate) fn shell_info(entry: &Value) -> Value {
    let mut out = entry.clone();
    if let Some(obj) = out.as_object_mut() {
        obj.retain(|k, _| !k.starts_with('_'));
    }
    out
}

pub(crate) struct ShellCaptureOutcome {
    status: &'static str,
    exit: Option<i32>,
    spawn_error: Option<String>,
}

/// Bounded, file-backed, merged stdout+stderr capture for a local shell run.
/// The caller creates/open the capture file synchronously so `Info.file` is
/// valid before the response returns; output arrives in the file as the
/// process runs (bounded at `SHELL_CAPTURE_MAX_BYTES`), preserving the OS
/// write interleaving of stdout and stderr.
pub(crate) fn run_shell_capture_to_file(
    program: &str,
    args: &[String],
    cwd: &std::path::Path,
    timeout_ms: u64,
    mut file: std::fs::File,
    on_pid: impl FnOnce(u32),
) -> ShellCaptureOutcome {
    use std::io::{Read as _, Write as _};

    let mut command = std::process::Command::new(program);
    command
        .args(args)
        .current_dir(cwd)
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::null());
    crate::tools::apply_non_interactive_env(&mut command);
    let mut child = match command.spawn() {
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
                        break;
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
            crate::tools::join_reader_grace(reader);
            ShellCaptureOutcome {
                status: "exited",
                exit: code,
                spawn_error: None,
            }
        }
        Ok(Err(e)) => {
            crate::tools::join_reader_grace(reader);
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
            crate::tools::join_reader_grace(reader);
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
pub(crate) fn shell_finish_local(s: &crate::AppState, id: &str, outcome: ShellCaptureOutcome) {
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

pub(crate) fn shell_not_found(id: &str) -> axum::response::Response {
    err_status(
        StatusCode::NOT_FOUND,
        crate::types::err_body(
            "ShellNotFoundError",
            &format!("Shell command not found: {id}"),
            vec![("id", json!(id))],
        ),
    )
}

pub(crate) fn shell_unavailable(message: &str) -> axum::response::Response {
    err_status(
        StatusCode::SERVICE_UNAVAILABLE,
        crate::types::err_body("ServiceUnavailableError", message, vec![("service", json!("shell"))]),
    )
}

/// `<machine>:<absolute-path>` prefix detection (upstream machine cwd form).
pub(crate) fn machine_prefix(cwd: &str) -> Option<(String, String)> {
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

pub(crate) async fn shell_list(State(s): State<crate::AppState>) -> Json<Value> {
    // Upstream lists only still-running commands.
    let data: Vec<Value> = lock_shell_runs()
        .iter()
        .filter(|e| e.get("status").and_then(|v| v.as_str()) == Some("running"))
        .map(shell_info)
        .collect();
    Json(located(&s.directory, json!(data)))
}

pub(crate) fn shell_run_pid(id: &str) -> Option<u32> {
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

pub(crate) fn shell_kill_run(id: &str) {
    if let Some(pid) = shell_run_pid(id) {
        crate::job::terminate_pid(pid);
    }
}

/// Session owner for a shell job: `metadata.sessionID` (opaque shell
/// metadata) or a top-level `sessionID`, falling back to the location-scoped
/// synthetic owner used by job listings without a session filter.
pub(crate) fn shell_job_session(parsed: &Value, metadata: &Value) -> String {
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
pub(crate) async fn shell_machine_watcher(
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
pub(crate) async fn shell_create_on_machine(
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

pub(crate) async fn shell_create(State(s): State<crate::AppState>, body: axum::body::Bytes) -> impl IntoResponse {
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
    if crate::types::env_var_compat("OPENCODE_RUST_NO_EXECUTION_PLANE").is_ok_and(|v| v == "1") {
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

pub(crate) async fn shell_get(State(s): State<crate::AppState>, Path(id): Path<String>) -> impl IntoResponse {
    let found = lock_shell_runs()
        .iter()
        .find(|e| e.get("id").and_then(|v| v.as_str()) == Some(id.as_str()))
        .map(shell_info);
    match found {
        Some(info) => Json(located(&s.directory, info)).into_response(),
        None => shell_not_found(&id).into_response(),
    }
}

pub(crate) async fn shell_delete(State(s): State<crate::AppState>, Path(id): Path<String>) -> impl IntoResponse {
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

pub(crate) fn shell_read_file_range(path: &str, start: usize, len: usize) -> Vec<u8> {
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
pub(crate) fn shell_split_character(bytes: &[u8], cut: usize, running: bool) -> Option<(usize, Option<usize>)> {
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

pub(crate) async fn shell_output(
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

pub(crate) static WORKTREE_INVENTORY: std::sync::LazyLock<Mutex<HashMap<String, Vec<Value>>>> =
    std::sync::LazyLock::new(|| Mutex::new(HashMap::new()));

pub(crate) fn lock_worktree_inventory() -> MutexGuard<'static, HashMap<String, Vec<Value>>> {
    WORKTREE_INVENTORY.lock().unwrap_or_else(|e| e.into_inner())
}

/// `(directory, is_main)` per `git worktree list --porcelain` entry.
/// Index 0 is the main worktree (mirrors upstream `Git.worktree.list`
/// kind assignment: `index === 0 ? "main" : "linked"`), even when the
/// command runs from a linked worktree.
pub(crate) fn git_worktree_entries(root: &str) -> Vec<(String, bool)> {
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
pub(crate) fn git_main_worktree(dir: &str) -> Option<String> {
    git_worktree_entries(dir).into_iter().next().map(|(d, _)| d)
}

pub(crate) fn worktree_entry(directory: &str, strategy: Option<&str>) -> Value {
    match strategy {
        Some(s) => json!({"directory": directory, "strategy": s}),
        None => json!({"directory": directory}),
    }
}

/// Insert-or-claim mirroring upstream `ops.create` conflict rules:
/// a plain (unowned) row is claimed by a strategy discovery, an owned
/// row is never downgraded or re-owned, and a root discovery never
/// overwrites an existing row.
pub(crate) fn worktree_upsert(entries: &mut Vec<Value>, directory: &str, strategy: Option<&str>) {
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
pub(crate) fn git_origin_key(origin: &str) -> Option<String> {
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

pub(crate) fn origins_match(a: &str, b: &str) -> bool {
    match (git_origin_key(a), git_origin_key(b)) {
        (Some(x), Some(y)) => x == y,
        _ => a.trim() == b.trim(),
    }
}

pub(crate) fn git_origin(root: &str) -> Option<String> {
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

pub(crate) fn worktree_error_body(message: &str) -> Value {
    json!({"_tag": "WorktreeError", "name": "WorktreeError", "data": {"message": message}})
}

pub(crate) fn worktree_error_body_force(message: &str) -> Value {
    json!({"_tag": "WorktreeError", "name": "WorktreeError", "data": {"message": message, "forceRequired": true}})
}

/// True iff `git -C <dir> status --porcelain` succeeds and reports any
/// modified/untracked entries (upstream git-strategy dirty test).
pub(crate) fn git_status_dirty(dir: &str) -> bool {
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
pub(crate) fn git_worktree_prune(repo: &str) {
    let _ = std::process::Command::new("git").args(["-C", repo, "worktree", "prune"]).output();
}

pub(crate) fn worktree_project_known(s: &crate::AppState, pid: &str) -> bool {
    if lock_worktree_inventory().contains_key(pid) {
        return true;
    }
    s.engine
        .list()
        .iter()
        .any(|i| i.get("projectID").and_then(|v| v.as_str()) == Some(pid))
}

fn worktree_read_json_file(path: &std::path::Path) -> Option<Value> {
    let text = std::fs::read_to_string(path).ok()?;
    serde_json::from_str::<Value>(&text).ok().filter(Value::is_object)
}

fn worktree_plugin_roots(entries: &[Value]) -> Vec<String> {
    entries
        .iter()
        .filter(|e| e.get("strategy").and_then(|v| v.as_str()).is_none())
        .filter_map(|e| e.get("directory").and_then(|v| v.as_str()).map(|d| d.to_string()))
        .collect()
}

fn worktree_plugin_config_root(roots: &[String]) -> Option<String> {
    for root in roots {
        let path = std::path::Path::new(root).join("opencode.json");
        if let Some(config) = worktree_read_json_file(&path) {
            if config
                .get("plugins")
                .and_then(|v| v.as_array())
                .is_some_and(|items| !items.is_empty())
            {
                return Some(root.clone());
            }
        }
    }
    None
}

fn worktree_resolve_configured_dir(base: &str, raw: &str) -> String {
    let path = std::path::Path::new(raw);
    if path.is_absolute() {
        raw.to_string()
    } else {
        std::path::Path::new(base).join(path).display().to_string()
    }
}

fn worktree_plugin_destination(roots: &[String], config_dir: &str) -> String {
    for root in roots {
        let path = std::path::Path::new(root).join("opencode.json");
        if let Some(config) = worktree_read_json_file(&path) {
            if let Some(dir) = config
                .pointer("/worktree/directory")
                .and_then(|v| v.as_str())
                .filter(|v| !v.trim().is_empty())
            {
                return worktree_resolve_configured_dir(root, dir);
            }
        }
    }
    let global_path = std::path::Path::new(config_dir).join("opencode.json");
    if let Some(config) = worktree_read_json_file(&global_path) {
        if let Some(dir) = config
            .pointer("/worktree/directory")
            .and_then(|v| v.as_str())
            .filter(|v| !v.trim().is_empty())
        {
            return worktree_resolve_configured_dir(config_dir, dir);
        }
    }
    std::path::Path::new(config_dir).join("worktrees").display().to_string()
}

fn worktree_boot_meta(s: &crate::AppState, pid: &str, roots: &[String], config_root: &str) -> Value {
    let destination = worktree_plugin_destination(roots, &s.directory);
    json!({
        "projectID": pid,
        "configDirectory": s.directory,
        "roots": roots,
        "destination": destination,
        "location": {
            "directory": config_root,
            "project": {
                "id": pid,
                "directory": config_root,
                "canonical": config_root,
            },
        },
    })
}

struct WorktreePluginContext {
    config_root: String,
    boot: Value,
    state: Value,
}

fn worktree_selected_strategy(state: &Value) -> Option<String> {
    let selected = state.get("selected").and_then(|v| v.as_str())?;
    if selected.is_empty() {
        return None;
    }
    let registered = state
        .get("strategies")
        .and_then(|v| v.as_array())
        .is_some_and(|items| items.iter().any(|item| item.as_str() == Some(selected)));
    registered.then(|| selected.to_string())
}

fn worktree_merge_rows_into(entries: &mut Vec<Value>, source: &Value) {
    for key in ["rows", "entries"] {
        let Some(rows) = source.get(key).and_then(|v| v.as_array()) else {
            continue;
        };
        for row in rows {
            let Some(directory) = row.get("directory").and_then(|v| v.as_str()) else {
                continue;
            };
            let strategy = row.get("strategy").and_then(|v| v.as_str()).filter(|v| !v.is_empty());
            worktree_upsert(entries, directory, strategy);
        }
    }
}

fn worktree_merge_plugin_rows(pid: &str, source: &Value) {
    let mut guard = lock_worktree_inventory();
    let entries = guard.entry(pid.to_string()).or_default();
    worktree_merge_rows_into(entries, source);
}

fn worktree_plugin_error_response(result: &Value) -> axum::response::Response {
    let message = result
        .get("message")
        .and_then(|v| v.as_str())
        .filter(|v| !v.is_empty())
        .unwrap_or("Worktree operation failed");
    let force_required = result.get("forceRequired").and_then(|v| v.as_bool()) == Some(true);
    let body = if force_required {
        worktree_error_body_force(message)
    } else {
        worktree_error_body(message)
    };
    err_status(StatusCode::BAD_REQUEST, body).into_response()
}

async fn worktree_plugin_ensure(s: &crate::AppState, pid: &str, stored: &[Value]) -> Option<WorktreePluginContext> {
    let roots = worktree_plugin_roots(stored);
    let config_root = worktree_plugin_config_root(&roots)?;
    let boot = worktree_boot_meta(s, pid, &roots, &config_root);
    match crate::plugin_host::plugin_worktree_boot_async(&config_root, &boot).await {
        Ok(state) => {
            worktree_merge_plugin_rows(pid, &state);
            Some(WorktreePluginContext { config_root, boot, state })
        }
        Err(error) if error == crate::plugin_host::NO_PLUGIN_HOST => None,
        Err(error) => {
            tracing::warn!(target: "plugin_host", project = pid, error = %error, "worktree plugin boot failed");
            None
        }
    }
}

pub(crate) fn worktree_not_found(pid: &str) -> axum::response::Response {
    err_status(
        StatusCode::NOT_FOUND,
        crate::types::err_body(
            "ProjectNotFoundError",
            &format!("Project not found: {pid}"),
            vec![("projectID", json!(pid))],
        ),
    )
}

fn missing_project_id_query() -> axum::response::Response {
    err_status(
        StatusCode::BAD_REQUEST,
        crate::types::err_body(
            "InvalidRequestError",
            "Missing key\n  at [\"projectID\"]",
            vec![("kind", json!("Query"))],
        ),
    )
}

pub(crate) async fn worktree_list(
    State(s): State<crate::AppState>,
    axum::extract::RawQuery(raw): axum::extract::RawQuery,
) -> impl IntoResponse {
    if s.workerd.is_some() {
        return Json(Value::Array(vec![])).into_response();
    }
    let pairs = crate::parse_raw_query(raw.as_deref().unwrap_or(""));
    let Some(pid) = crate::query_one(&pairs, "projectID").filter(|value| !value.is_empty()) else {
        return missing_project_id_query();
    };
    if !worktree_project_known(&s, &pid) {
        return worktree_not_found(&pid);
    }
    let entries = lock_worktree_inventory().get(&pid).cloned().unwrap_or_default();
    Json(Value::Array(entries)).into_response()
}

pub(crate) async fn worktree_create_route(State(s): State<crate::AppState>, body: axum::body::Bytes) -> impl IntoResponse {
    let parsed = body_json(&body);
    let Some(pid) = parsed.get("projectID").and_then(|v| v.as_str()).map(|x| x.to_string()) else {
        return err_status(
            StatusCode::BAD_REQUEST,
            crate::types::err_body("InvalidRequestError", "projectID is required", vec![("field", json!("projectID"))]),
        )
        .into_response();
    };
    if s.workerd.is_some() {
        // Workerd profile degrade (W9): the stub Worktree service
        // fails create with OperationError (wire: WorktreeError
        // 400) before project resolution.
        return err_status(
            StatusCode::BAD_REQUEST,
            worktree_error_body("Worktrees are not available in this runtime"),
        );
    }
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
    if let Some(plugin) = worktree_plugin_ensure(&s, &pid, &stored).await {
        if let Some(strategy_id) = worktree_selected_strategy(&plugin.state) {
            let mut input = json!({
                "directory": target,
                "sourceDirectory": source,
            });
            if let Some(branch) = parsed.get("branch").and_then(|v| v.as_str()).filter(|v| !v.trim().is_empty()) {
                input["branch"] = json!(branch);
            }
            match crate::plugin_host::plugin_worktree_create_async(&plugin.config_root, &plugin.boot, &strategy_id, &input).await {
                Ok(result) if result.get("kind").and_then(|v| v.as_str()) == Some("ok") => {
                    let directory = result
                        .get("directory")
                        .and_then(|v| v.as_str())
                        .filter(|v| !v.is_empty())
                        .unwrap_or(&target)
                        .to_string();
                    worktree_merge_plugin_rows(&pid, &result);
                    {
                        let mut guard = lock_worktree_inventory();
                        worktree_upsert(guard.entry(pid.clone()).or_default(), &directory, Some(&strategy_id));
                    }
                    return Json(json!({"directory": directory})).into_response();
                }
                Ok(result) => return worktree_plugin_error_response(&result),
                Err(error) if error == crate::plugin_host::NO_PLUGIN_HOST => {}
                Err(error) => {
                    return err_status(StatusCode::BAD_REQUEST, worktree_error_body(&error)).into_response();
                }
            }
        }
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

pub(crate) async fn worktree_delete_route(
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
    // Non-git strategy rows: run the plugin strategy registered in the
    // canonical project config through the Rust plugin host. The canonical
    // checkout was already re-registered above (upstream `load(row.worktree)`
    // reloads it before strategy removal, even on a failure).
    if strategy != "git" {
        let plugin = worktree_plugin_ensure(&s, &pid, &stored).await;
        if let Some(plugin) = plugin {
            let input = json!({"directory": dir, "force": force});
            match crate::plugin_host::plugin_worktree_remove_async(&plugin.config_root, &plugin.boot, &strategy, &input).await {
                Ok(result) if result.get("kind").and_then(|v| v.as_str()) == Some("ok") => {
                    drop_row(&pid, &dir);
                    if let Some(main) = &canonical {
                        if std::path::Path::new(main).is_dir() {
                            crate::location_tracker::register(main);
                        }
                    }
                    return StatusCode::NO_CONTENT.into_response();
                }
                Ok(result) => return worktree_plugin_error_response(&result),
                Err(error) if error != crate::plugin_host::NO_PLUGIN_HOST => {
                    return err_status(StatusCode::BAD_REQUEST, worktree_error_body(&error)).into_response();
                }
                Err(_) => {}
            }
        }
        // Fallback when the plugin strategy host is unavailable: dirty-check
        // via git status when the target is a repo, then remove recursively.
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

pub(crate) async fn worktree_refresh(State(s): State<crate::AppState>, body: axum::body::Bytes) -> impl IntoResponse {
    if let Some(resp) = crate::profile_service_unavailable_message(&s, "worktree", "Worktrees are not available in this runtime") {
        return resp;
    }
    let parsed = body_json(&body);
    let Some(pid) = parsed
        .get("projectID")
        .and_then(|v| v.as_str())
        .filter(|v| !v.is_empty())
        .map(|x| x.to_string())
    else {
        return err_status(
            StatusCode::BAD_REQUEST,
            crate::types::err_body(
                "InvalidRequestError",
                "Missing key\n  at [\"projectID\"]",
                vec![("kind", json!("Payload"))],
            ),
        );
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
    // Plugin worktree strategies (r48): bootstrap the canonical config's
    // plugin host, include any rows created during setup (delegate plugins),
    // and discover plugin worktrees from every stored root.
    let all_roots = worktree_plugin_roots(&stored);
    if let Some(plugin) = worktree_plugin_ensure(&s, &pid, &stored).await {
        worktree_merge_rows_into(&mut entries, &plugin.state);
        match crate::plugin_host::plugin_worktree_refresh_async(&plugin.config_root, &plugin.boot, &all_roots).await {
            Ok(result) => worktree_merge_rows_into(&mut entries, &result),
            Err(error) if error == crate::plugin_host::NO_PLUGIN_HOST => {}
            Err(error) => {
                tracing::warn!(target: "plugin_host", project = %pid, error = %error, "worktree plugin refresh failed");
            }
        }
    }
    lock_worktree_inventory().insert(pid, entries);
    StatusCode::NO_CONTENT.into_response()
}

pub(crate) static PROJECTS: Mutex<Vec<Value>> = Mutex::new(Vec::new());

pub(crate) fn lock_projects() -> MutexGuard<'static, Vec<Value>> {
    PROJECTS.lock().unwrap_or_else(|e| e.into_inner())
}

pub(crate) fn seed_projects(s: &crate::AppState, guard: &mut Vec<Value>) {
    let now = crate::types::now_ms();
    let mut directories = vec![s.directory.clone()];
    let global = crate::config::resolved_global_config_dir().display().to_string();
    if global != s.directory {
        directories.push(global);
    }
    for directory in directories {
        let (id, _, canonical) = crate::session::project_identity_for_directory(&directory);
        if id.starts_with("scratch-") {
            continue;
        }
        if let Some(existing) = guard
            .iter_mut()
            .find(|project| project.get("id").and_then(Value::as_str) == Some(id.as_str()))
        {
            if existing.get("canonical").and_then(Value::as_str) != Some(canonical.as_str()) {
                existing["canonical"] = json!(canonical);
            }
            if existing.pointer("/time/active").is_none()
                && let Some(time) = existing.get_mut("time").and_then(Value::as_object_mut)
            {
                time.insert("active".to_string(), json!(now));
            }
            continue;
        }
        guard.push(json!({
            "id": id,
            "canonical": canonical,
            "time": {"created": now, "updated": now, "active": now},
            "sandboxes": []
        }));
    }
}

/// Resolve and persist a directory's project row (upstream `Project.resolve`,
/// called by session create/move). Returns the project id.
pub(crate) fn register_project_directory(server_directory: &str, directory: &str) -> String {
    let _ = server_directory;
    let (id, _, canonical) = crate::session::project_identity_for_directory(directory);
    if id.starts_with("scratch-") {
        return id;
    }
    let now = crate::types::now_ms();
    let mut guard = lock_projects();
    if let Some(existing) = guard
        .iter_mut()
        .find(|project| project.get("id").and_then(Value::as_str) == Some(id.as_str()))
    {
        if let Some(time) = existing.get_mut("time").and_then(Value::as_object_mut) {
            time.insert("updated".to_string(), json!(now));
            time.insert("active".to_string(), json!(now));
        }
        if existing.get("canonical").and_then(Value::as_str) != Some(canonical.as_str()) {
            existing["canonical"] = json!(canonical);
        }
    } else {
        guard.push(json!({
            "id": id,
            "canonical": canonical,
            "time": {"created": now, "updated": now, "active": now},
            "sandboxes": []
        }));
    }
    id
}

pub(crate) fn project_not_found(id: &str) -> axum::response::Response {
    err_status(
        StatusCode::NOT_FOUND,
        crate::types::err_body(
            "ProjectNotFoundError",
            &format!("Project not found: {id}"),
            vec![("projectID", json!(id))],
        ),
    )
}

pub(crate) async fn project_list(State(s): State<crate::AppState>) -> Json<Value> {
    let mut guard = lock_projects();
    seed_projects(&s, &mut guard);
    Json(Value::Array(
        guard
            .iter()
            .filter(|project| {
                !project
                    .get("id")
                    .and_then(Value::as_str)
                    .is_some_and(|id| id.starts_with("scratch-"))
            })
            .cloned()
            .collect(),
    ))
}

pub(crate) async fn project_update(State(s): State<crate::AppState>, Path(id): Path<String>, body: axum::body::Bytes) -> impl IntoResponse {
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
pub(crate) fn find_git_root(dir: &str) -> Option<String> {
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

pub(crate) fn git_toplevel(dir: &str) -> Option<String> {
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

pub(crate) async fn vcs_info(
    State(s): State<crate::AppState>,
    axum::extract::RawQuery(raw): axum::extract::RawQuery,
    headers: HeaderMap,
) -> impl IntoResponse {
    let pairs = crate::parse_raw_query(raw.as_deref().unwrap_or(""));
    let dir = crate::request_dir(&s, &pairs, &headers);
    if let Some(root) = git_toplevel(&dir) {
        let git_branch = |args: &[&str]| -> Option<String> {
            let out = std::process::Command::new("git").args(["-C", &root]).args(args).output().ok()?;
            if !out.status.success() {
                return None;
            }
            let value = String::from_utf8_lossy(&out.stdout).trim().to_string();
            (!value.is_empty() && value != "HEAD").then_some(value)
        };
        let current = git_branch(&["symbolic-ref", "--short", "-q", "HEAD"]).or_else(|| git_branch(&["rev-parse", "--abbrev-ref", "HEAD"]));
        let default = git_branch(&["symbolic-ref", "--short", "-q", "refs/remotes/origin/HEAD"])
            .map(|value| value.strip_prefix("origin/").unwrap_or(&value).to_string());
        let mut branch = serde_json::Map::new();
        if let Some(current) = current {
            branch.insert("current".to_string(), json!(current));
        }
        if let Some(default) = default {
            branch.insert("default".to_string(), json!(default));
        }
        let mut data = serde_json::Map::new();
        data.insert("provider".to_string(), json!("git"));
        data.insert("branch".to_string(), Value::Object(branch));
        return Json(located(&dir, Value::Object(data))).into_response();
    }
    Json(located(&dir, json!({"branch": {}}))).into_response()
}

pub(crate) async fn vcs_init(
    State(s): State<crate::AppState>,
    axum::extract::RawQuery(raw): axum::extract::RawQuery,
    headers: HeaderMap,
) -> impl IntoResponse {
    let pairs = crate::parse_raw_query(raw.as_deref().unwrap_or(""));
    if s.workerd.is_some() {
        // Workerd profile degrade (W9): initialize flips with the
        // unsupported kind (the wire 501 shape the seam path uses).
        let requested = crate::query_one(&pairs, "provider").unwrap_or_else(|| "git".to_string());
        return err_status(
            StatusCode::NOT_IMPLEMENTED,
            crate::types::err_body(
                "VcsInitNotSupportedError",
                "VCS provider does not support initialization",
                vec![("providerID", json!(requested))],
            ),
        )
        .into_response();
    }
    // Injected SdkPlugins provider seam (`vcs.test.ts`): a registered
    // provider without init answers Rust-owned 501; unregistered falls
    // through to native validation below.
    if let Some(over) = crate::routes_misc::take_vcs_override() {
        if over.get("mode").and_then(Value::as_str) == Some("init") {
            let requested = crate::query_one(&pairs, "provider").unwrap_or_else(|| "git".to_string());
            let seam_provider = over.get("providerID").and_then(Value::as_str).unwrap_or("");
            let registered = over.get("registered").and_then(Value::as_bool) == Some(true);
            let has_init = over.get("hasInit").and_then(Value::as_bool) == Some(true);
            if registered && !has_init && seam_provider == requested {
                return err_status(
                    StatusCode::NOT_IMPLEMENTED,
                    crate::types::err_body(
                        "VcsInitNotSupportedError",
                        "VCS provider does not support initialization",
                        vec![("providerID", json!(requested))],
                    ),
                )
                .into_response();
            }
        }
    }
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

#[cfg(test)]
mod new_provider_integration_tests {
    use super::*;

    #[test]
    fn known_integrations_include_vercel_and_refuseless() {
        let (name, methods) = known_integration("vercel").expect("vercel integration");
        assert_eq!(name, "Vercel AI Gateway");
        assert_eq!(
            methods,
            json!([{"type": "key"}, {"type": "env", "names": ["AI_GATEWAY_API_KEY", "VERCEL_OIDC_TOKEN"]}])
        );

        let (name, methods) = known_integration("refuseless").expect("refuseless integration");
        assert_eq!(name, "Refuseless");
        assert_eq!(methods, json!([{"type": "key"}, {"type": "env", "names": ["REFUSELESS_API_KEY"]}]));
    }
}
