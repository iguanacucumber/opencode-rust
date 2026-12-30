use super::*;

// --- session forms (docs/r3-form-notes.md) ---
// Session-scoped routes return plain {"data":...} (no location wrapper);
// the global GET /api/form keeps the located envelope.

pub(crate) fn form_not_found(id: &str) -> axum::response::Response {
    err_status(
        StatusCode::NOT_FOUND,
        crate::types::err_body("FormNotFoundError", &format!("Form not found: {id}"), vec![("id", json!(id))]),
    )
}

pub(crate) fn form_settled(id: &str) -> axum::response::Response {
    err_status(
        StatusCode::CONFLICT,
        crate::types::err_body(
            "FormAlreadySettledError",
            &format!("Form already settled: {id}"),
            vec![("id", json!(id))],
        ),
    )
}

pub(crate) fn form_invalid_answer(id: &str, message: &str) -> axum::response::Response {
    err_status(
        StatusCode::BAD_REQUEST,
        crate::types::err_body("FormInvalidAnswerError", message, vec![("id", json!(id))]),
    )
}

pub(crate) fn form_session_missing(s: &crate::AppState, session_id: &str) -> Option<axum::response::Response> {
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

pub(crate) fn form_info(e: &Value) -> Value {
    let mut c = e.clone();
    if let Some(o) = c.as_object_mut() {
        o.remove("state");
        o.remove("__instance");
    }
    c
}

/// Publish the ephemeral `form.*` bus events (upstream `Form.Event`
/// ephemeral events; `data` exact per schema, no sessionID key injected).
pub(crate) fn emit_form_created(bus: &crate::events::EventBus, form: &Value) {
    bus.publish(bus.envelope("form.created", None, json!({"form": form})));
}

pub(crate) fn emit_form_replied(bus: &crate::events::EventBus, id: &str, session_id: &str, answer: &Value) {
    bus.publish(bus.envelope("form.replied", None, json!({"id": id, "sessionID": session_id, "answer": answer})));
}

pub(crate) fn emit_form_cancelled(bus: &crate::events::EventBus, id: &str, session_id: &str) {
    bus.publish(bus.envelope("form.cancelled", None, json!({"id": id, "sessionID": session_id})));
}

/// Create a pending form entry from internal callers (the `question` tool):
/// generates a `frm_...` id, validates fields, inserts into the shared
/// store, and returns `Form.Info` (without state). Caller publishes
/// `form.created` via [`emit_form_created`].
pub(crate) fn create_form_entry(session_id: &str, title: &str, metadata: Option<Value>, fields: Value) -> Result<Value, String> {
    if let Some(msg) = form_validate_fields(&fields) {
        return Err(msg);
    }
    let id = crate::types::gen_id("frm");
    let mut entry = json!({
        "id": id,
        "sessionID": session_id,
        "title": title,
        "fields": fields,
        "state": {"status": "pending"},
    });
    if let Some(md) = metadata {
        if let Some(o) = entry.as_object_mut() {
            o.insert("metadata".into(), md);
        }
    }
    let out = form_info(&entry);
    lock_forms().push(entry);
    Ok(out)
}

/// Read a form entry's current state (`pending`/`answered`/`cancelled`)
/// scoped to `session_id`; `None` when the form no longer exists.
pub(crate) fn form_state(session_id: &str, form_id: &str) -> Option<Value> {
    lock_forms()
        .iter()
        .find(|e| {
            e.get("id").and_then(|v| v.as_str()) == Some(form_id)
                && e.get("sessionID").and_then(|v| v.as_str()) == Some(session_id)
                && instance_matches(e, session_id)
        })
        .and_then(|e| e.get("state").cloned())
}

/// Form ids closed by a location reload. Upstream keeps a per-location
/// `closed` flag instead of putting the shutdown message in the form state;
/// tracking the ids here preserves the wire state `{status:"cancelled"}` while
/// letting the question tool distinguish shutdown from a user cancellation.
static LOCATION_CLOSED_FORMS: Mutex<Vec<String>> = Mutex::new(Vec::new());

/// Whether `form_id` was cancelled by a location reload (consumes the marker).
pub(crate) fn take_form_location_closed(form_id: &str) -> bool {
    let mut guard = LOCATION_CLOSED_FORMS.lock().unwrap_or_else(|e| e.into_inner());
    if let Some(index) = guard.iter().position(|id| id == form_id) {
        guard.remove(index);
        return true;
    }
    false
}

/// Cancel pending forms belonging to sessions in reloading locations.
/// Returns `(formID, sessionID)` for each settled form so the caller can
/// publish `form.cancelled`.
pub(crate) fn cancel_pending_forms_for_sessions(session_ids: &std::collections::HashSet<String>) -> Vec<(String, String)> {
    let mut guard = lock_forms();
    let mut cancelled = Vec::new();
    for entry in guard.iter_mut() {
        let session_id = entry.get("sessionID").and_then(Value::as_str).unwrap_or("").to_string();
        if !session_ids.contains(&session_id) || !form_is_pending(entry) {
            continue;
        }
        let form_id = entry.get("id").and_then(Value::as_str).unwrap_or("").to_string();
        if let Some(object) = entry.as_object_mut() {
            object.insert("state".to_string(), json!({"status": "cancelled"}));
        }
        if !form_id.is_empty() {
            LOCATION_CLOSED_FORMS
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .push(form_id.clone());
            cancelled.push((form_id, session_id));
        }
    }
    cancelled
}

/// Cancel a pending form from internal callers (prompt interruption).
/// Returns true when a pending entry was settled.
pub(crate) fn cancel_form_entry(session_id: &str, form_id: &str, message: Option<&str>) -> bool {
    let mut guard = lock_forms();
    let Some(entry) = guard.iter_mut().find(|e| {
        e.get("id").and_then(|v| v.as_str()) == Some(form_id)
            && e.get("sessionID").and_then(|v| v.as_str()) == Some(session_id)
            && instance_matches(e, session_id)
    }) else {
        return false;
    };
    if !form_is_pending(entry) {
        return false;
    }
    let mut st = json!({"status": "cancelled"});
    if let Some(m) = message {
        if let Some(o) = st.as_object_mut() {
            o.insert("message".into(), json!(m));
        }
    }
    if let Some(o) = entry.as_object_mut() {
        o.insert("state".into(), st);
    }
    true
}

/// Per-instance partitioning (r49 seam): entries created inside an
/// instance carry `__instance` (creator session); absent = owned by their
/// sessionID (native HTTP creates).
pub(crate) fn instance_matches(entry: &Value, sid: &str) -> bool {
    entry
        .get("__instance")
        .and_then(Value::as_str)
        .is_none_or(|instance| instance == sid)
}

pub(crate) fn form_is_pending(e: &Value) -> bool {
    e.pointer("/state/status").and_then(|v| v.as_str()) == Some("pending")
}

pub(crate) fn find_owned_form(session_id: &str, form_id: &str) -> Option<Value> {
    lock_forms()
        .iter()
        .find(|e| {
            e.get("id").and_then(|v| v.as_str()) == Some(form_id)
                && e.get("sessionID").and_then(|v| v.as_str()) == Some(session_id)
                && instance_matches(e, session_id)
        })
        .cloned()
}

pub(crate) fn form_validate_fields(fields: &Value) -> Option<String> {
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

pub(crate) fn form_when_active(f: &Value, answer: &Value) -> bool {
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

pub(crate) fn form_validate_answer(fields: &[Value], answer: &Value) -> Option<String> {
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

pub(crate) async fn list_forms(State(s): State<crate::AppState>) -> Json<Value> {
    let data: Vec<Value> = lock_forms().iter().filter(|e| form_is_pending(e)).map(form_info).collect();
    Json(located(&s.directory, json!(data)))
}

pub(crate) async fn session_forms(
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
        .filter(|e| form_is_pending(e) && e.get("sessionID").and_then(|v| v.as_str()) == Some(sid.as_str()) && instance_matches(e, &sid))
        .map(form_info)
        .collect();
    Json(json!({"data": data})).into_response()
}

pub(crate) async fn create_form(State(s): State<crate::AppState>, Path(sid): Path<String>, body: axum::body::Bytes) -> impl IntoResponse {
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
    if let Some(instance_id) = parsed.get("instanceID").and_then(Value::as_str).filter(|v| !v.is_empty()) {
        entry
            .as_object_mut()
            .expect("form entry object")
            .insert("__instance".into(), json!(instance_id));
    }
    let out = form_info(&entry);
    guard.push(entry);
    drop(guard);
    emit_form_created(&s.engine.bus, &out);
    Json(json!({"data": out})).into_response()
}

pub(crate) async fn form_get(State(s): State<crate::AppState>, Path((sid, fid)): Path<(String, String)>) -> impl IntoResponse {
    if let Some(resp) = form_session_missing(&s, &sid) {
        return resp.into_response();
    }
    match find_owned_form(&sid, &fid) {
        Some(entry) => Json(json!({"data": entry})).into_response(),
        None => form_not_found(&fid).into_response(),
    }
}

pub(crate) async fn form_reply(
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
        e.get("id").and_then(|v| v.as_str()) == Some(fid.as_str())
            && e.get("sessionID").and_then(|v| v.as_str()) == Some(sid.as_str())
            && instance_matches(e, &sid)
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
        o.insert("state".into(), json!({"status": "answered", "answer": answer.clone()}));
    }
    drop(guard);
    emit_form_replied(&s.engine.bus, &fid, &sid, &answer);
    StatusCode::NO_CONTENT.into_response()
}

pub(crate) async fn form_cancel(
    State(s): State<crate::AppState>,
    Path((sid, fid)): Path<(String, String)>,
    Query(q): Query<HashMap<String, String>>,
) -> impl IntoResponse {
    if let Some(resp) = form_session_missing(&s, &sid) {
        return resp.into_response();
    }
    let mut guard = lock_forms();
    let Some(entry) = guard.iter_mut().find(|e| {
        e.get("id").and_then(|v| v.as_str()) == Some(fid.as_str())
            && e.get("sessionID").and_then(|v| v.as_str()) == Some(sid.as_str())
            && instance_matches(e, &sid)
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
    drop(guard);
    emit_form_cancelled(&s.engine.bus, &fid, &sid);
    StatusCode::NO_CONTENT.into_response()
}

// --- experimental leftovers (docs/route-coverage.md, cheap shapes only) ---
// Artifacts persist per directory under `.opencode/artifacts/<id>/`
// (`meta.json` + `files/...` snapshot); the `local` provider is the only
// registered provider (no JS plugin runtime). Push keeps a small in-memory
// store so register/get/patch/session shapes stay coherent. Machines are
// implemented below as the local subset of docs/r6-machine-notes.md §4.
// Space sync/write needs real sync semantics: still stubbed.

pub(crate) fn bad_request(message: &str) -> axum::response::Response {
    err_status(StatusCode::BAD_REQUEST, crate::types::invalid_request(message))
}

pub(crate) fn artifact_not_found(id: &str) -> axum::response::Response {
    err_status(
        StatusCode::NOT_FOUND,
        crate::types::err_body(
            "ArtifactNotFoundError",
            &format!("Artifact not found: {id}"),
            vec![("artifactID", json!(id))],
        ),
    )
}

pub(crate) fn artifacts_gate_dir(dir: &str) -> Option<axum::response::Response> {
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

pub(crate) fn artifact_session_not_found(sid: &str) -> axum::response::Response {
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
pub(crate) fn artifact_invalid(reason: &str, field: Option<&str>) -> axum::response::Response {
    let mut extra = vec![("kind", json!("artifact_invalid"))];
    if let Some(f) = field {
        extra.push(("field", json!(f)));
    }
    err_status(
        StatusCode::BAD_REQUEST,
        crate::types::err_body("InvalidRequestError", reason, extra),
    )
}

pub(crate) fn artifact_provider_not_found(provider: &str) -> axum::response::Response {
    err_status(
        StatusCode::NOT_FOUND,
        crate::types::err_body(
            "ProviderNotFoundError",
            &format!("Artifact provider not found: {provider}"),
            vec![("providerID", json!(provider))],
        ),
    )
}
