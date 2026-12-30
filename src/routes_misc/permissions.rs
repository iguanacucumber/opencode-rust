use super::*;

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
pub(crate) static PERMISSION_WAITERS: std::sync::LazyLock<
    Mutex<HashMap<(String, String), Arc<tokio::sync::watch::Sender<Option<PermissionReply>>>>>,
> = std::sync::LazyLock::new(|| Mutex::new(HashMap::new()));

pub(crate) fn lock_permission_waiters()
-> MutexGuard<'static, HashMap<(String, String), Arc<tokio::sync::watch::Sender<Option<PermissionReply>>>>> {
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

pub(crate) fn wake_permission_waiter(session_id: &str, request_id: &str, reply: PermissionReply) {
    let sender = lock_permission_waiters().remove(&(session_id.to_string(), request_id.to_string()));
    if let Some(sender) = sender {
        let _ = sender.send(Some(reply));
    }
}

/// Location reload: cancel every pending permission belonging to a session in
/// one of the reloading locations. Waiters receive a `cancelled` reply so the
/// step can record `tool.interrupted` and continue with the reload notice.
pub(crate) fn cancel_pending_permissions_for_sessions(session_ids: &std::collections::HashSet<String>) -> Vec<(String, String)> {
    let mut cancelled = Vec::new();
    {
        let mut guard = lock_permission_requests();
        let mut index = 0;
        while index < guard.len() {
            let session_id = guard[index].get("sessionID").and_then(Value::as_str).unwrap_or("").to_string();
            if session_ids.contains(&session_id) {
                let entry = guard.remove(index);
                let request_id = entry.get("id").and_then(Value::as_str).unwrap_or("").to_string();
                if !request_id.is_empty() {
                    cancelled.push((session_id, request_id));
                }
            } else {
                index += 1;
            }
        }
    }
    let mut waiters = lock_permission_waiters();
    let keys: Vec<(String, String)> = waiters
        .keys()
        .filter(|(session_id, _)| session_ids.contains(session_id))
        .cloned()
        .collect();
    for key in keys {
        if let Some(sender) = waiters.remove(&key) {
            let _ = sender.send(Some(PermissionReply {
                decision: "cancelled".to_string(),
                message: None,
            }));
        }
    }
    cancelled
}

/// Saved "Allow always" approvals for `project_id` as permission-policy
/// rules (upstream `Permission.evaluateInput` `savedPolicy`: project-scoped
/// rows replayed as `allow` rules through `Policy.fallback`).
pub(crate) fn saved_permission_rules(project_id: &str) -> Vec<crate::permission_policy::Rule> {
    let guard = lock_saved_permissions();
    guard
        .iter()
        .filter(|entry| entry.get("projectID").and_then(Value::as_str).unwrap_or("global") == project_id)
        .filter_map(|entry| {
            let action = entry.get("action").and_then(Value::as_str)?;
            let resource = entry.get("resource").and_then(Value::as_str)?;
            Some(crate::permission_policy::Rule::new(action, resource, "allow"))
        })
        .collect()
}

pub(crate) fn payload_error(message: &str) -> (StatusCode, Json<Value>) {
    (
        StatusCode::BAD_REQUEST,
        Json(crate::types::err_body(
            "InvalidRequestError",
            message,
            vec![("kind", json!("Payload"))],
        )),
    )
}

pub(crate) fn permission_not_found(request_id: &str) -> (StatusCode, Json<Value>) {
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

pub(crate) fn string_array(value: Option<&Value>) -> Option<Vec<String>> {
    let arr = value?.as_array()?;
    arr.iter().map(|v| v.as_str().map(str::to_owned)).collect()
}

pub(crate) fn permission_wire(entry: &Value) -> Value {
    let mut c = entry.clone();
    if let Some(o) = c.as_object_mut() {
        o.remove("__instance");
    }
    c
}

pub(crate) async fn permission_request_list(State(s): State<crate::AppState>) -> Json<Value> {
    let data: Vec<Value> = lock_permission_requests().iter().map(permission_wire).collect();
    Json(located(&s.directory, json!(data)))
}

pub(crate) async fn permission_create(Path(session_id): Path<String>, body: axum::body::Bytes) -> impl IntoResponse {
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

pub(crate) async fn permission_list_for_session(
    State(s): State<crate::AppState>,
    Path(session_id): Path<String>,
    axum::extract::RawQuery(raw): axum::extract::RawQuery,
    headers: HeaderMap,
) -> impl IntoResponse {
    let _ = (raw, headers);
    // Session routing ignores the caller's request Location. Pending
    // permissions live in process memory, so a Session whose Location is not
    // live (for example a deleted worktree) has none; listing must not boot
    // or 404 that Location (upstream session-permission-list.test.ts).
    let Some(info) = crate::routes_misc::session_lookup(&s.engine, &session_id) else {
        return (
            StatusCode::NOT_FOUND,
            Json(crate::types::not_found("SessionNotFoundError", "sessionID", &session_id)),
        )
            .into_response();
    };
    let session_dir = info
        .pointer("/location/directory")
        .and_then(Value::as_str)
        .or_else(|| info.get("directory").and_then(Value::as_str));
    if let Some(dir) = session_dir {
        if !std::path::Path::new(dir).is_dir() {
            return Json(json!({"data": []})).into_response();
        }
    }
    let guard = lock_permission_requests();
    let data: Vec<Value> = guard
        .iter()
        .filter(|e| {
            e.get("sessionID").and_then(|v| v.as_str()) == Some(session_id.as_str()) && crate::routes_misc::instance_matches(e, &session_id)
        })
        .map(permission_wire)
        .collect();
    Json(json!({"data": data})).into_response()
}

pub(crate) async fn permission_get(Path((session_id, request_id)): Path<(String, String)>) -> impl IntoResponse {
    let guard = lock_permission_requests();
    let found = guard
        .iter()
        .find(|e| {
            e.get("id").and_then(|v| v.as_str()) == Some(request_id.as_str())
                && e.get("sessionID").and_then(Value::as_str) == Some(session_id.as_str())
                && crate::routes_misc::instance_matches(e, &session_id)
        })
        .cloned();
    match found {
        Some(entry) => Json(json!({"data": permission_wire(&entry)})).into_response(),
        None => permission_not_found(&request_id).into_response(),
    }
}

pub(crate) async fn permission_reply(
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
                && e.get("sessionID").and_then(Value::as_str) == Some(session_id.as_str())
                && crate::routes_misc::instance_matches(e, &session_id)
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
            let session_info = crate::routes_misc::session_lookup(&s.engine, &session_id);
            let project_id = session_info
                .as_ref()
                .and_then(|info| info.get("projectID").and_then(Value::as_str))
                .unwrap_or("global")
                .to_string();
            let now = crate::types::now_ms();
            let mut saved = lock_saved_permissions();
            for resource in save {
                let exists = saved.iter().any(|e| {
                    e.get("projectID").and_then(Value::as_str).unwrap_or("global") == project_id
                        && e.get("action").and_then(|v| v.as_str()) == Some(action.as_str())
                        && e.get("resource").and_then(|v| v.as_str()) == Some(resource.as_str())
                });
                if !exists {
                    saved.push(json!({
                        "id": crate::types::gen_id("psv"),
                        "projectID": project_id,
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

pub(crate) async fn saved_permissions(Query(q): Query<HashMap<String, String>>) -> Json<Value> {
    let project = q.get("projectID");
    let data: Vec<Value> = lock_saved_permissions()
        .iter()
        .filter(|e| project.is_none_or(|p| e.get("projectID").and_then(|v| v.as_str()) == Some(p.as_str())))
        .cloned()
        .collect();
    Json(json!({"data": data}))
}

pub(crate) async fn saved_permission_patch(Path(id): Path<String>, body: axum::body::Bytes) -> impl IntoResponse {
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
    let current_project = guard[index]
        .get("projectID")
        .and_then(Value::as_str)
        .unwrap_or("global")
        .to_string();
    let conflict = guard.iter().any(|e| {
        e.get("id").and_then(|v| v.as_str()) != Some(id.as_str())
            && e.get("projectID").and_then(Value::as_str).unwrap_or("global") == current_project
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

pub(crate) async fn saved_permission_delete(Path(id): Path<String>) -> StatusCode {
    lock_saved_permissions().retain(|e| e.get("id").and_then(|v| v.as_str()) != Some(id.as_str()));
    StatusCode::NO_CONTENT
}
