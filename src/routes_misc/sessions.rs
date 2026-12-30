use super::*;

// --- session parameter routes (docs/spec/openapi.json, session tag) ---
// Spec-verified shapes: command/background/environment/skill/wait are 204,
// generate/message.get/context-raw/stats/log/instructions carry `data`.

pub(crate) static SESSION_ENV: Mutex<Vec<Value>> = Mutex::new(Vec::new());
pub(crate) static INSTRUCTION_ENTRIES: Mutex<Vec<Value>> = Mutex::new(Vec::new());
pub(crate) static RUNNING_SESSIONS: Mutex<Vec<String>> = Mutex::new(Vec::new());
lock_store!(lock_session_env, SESSION_ENV);
lock_store!(lock_instruction_entries, INSTRUCTION_ENTRIES);

pub(crate) const MAX_INSTRUCTION_ENTRY_BYTES: u64 = 64 * 1024;

pub(crate) fn session_not_found_resp(id: &str) -> axum::response::Response {
    err_status(
        StatusCode::NOT_FOUND,
        crate::types::err_body(
            "SessionNotFoundError",
            &format!("Session not found: {id}"),
            vec![("sessionID", json!(id))],
        ),
    )
}

pub(crate) fn running_mark(id: &str) {
    let mut guard = RUNNING_SESSIONS.lock().unwrap_or_else(|e| e.into_inner());
    if !guard.iter().any(|x| x == id) {
        guard.push(id.to_owned());
    }
}

pub(crate) fn running_clear(id: &str) {
    RUNNING_SESSIONS.lock().unwrap_or_else(|e| e.into_inner()).retain(|x| x != id);
}

pub(crate) fn session_is_running(id: &str) -> bool {
    RUNNING_SESSIONS.lock().unwrap_or_else(|e| e.into_inner()).iter().any(|x| x == id)
}

/// Spawn `run_prompt` like main's `session_prompt`, tracking the session
/// in `RUNNING_SESSIONS` so `experimental.session.wait` can poll it.
pub(crate) fn spawn_session_run(
    engine: std::sync::Arc<crate::session::Engine>,
    jobs: std::sync::Arc<crate::job::JobStore>,
    id: String,
    text: String,
) {
    running_mark(&id);
    tokio::spawn(async move {
        let result = engine.run_prompt_supervised(&id, text, Vec::new(), Vec::new()).await;
        running_clear(&id);
        crate::job::finish_subagent(&engine, &jobs, &engine.bus, &id, result.is_ok());
    });
}

pub(crate) fn value_as_u64(v: &Value) -> u64 {
    v.as_u64()
        .or_else(|| v.as_i64().filter(|n| *n >= 0).map(|n| n as u64))
        .or_else(|| v.as_f64().filter(|n| *n >= 0.0).map(|n| n as u64))
        .unwrap_or(0)
}

pub(crate) fn value_as_f64(v: &Value) -> f64 {
    v.as_f64().unwrap_or(0.0)
}

pub(crate) fn msg_type_of(m: &Value) -> String {
    m.get("type")
        .and_then(Value::as_str)
        .or_else(|| m.get("role").and_then(Value::as_str))
        .unwrap_or("")
        .to_string()
}

pub(crate) fn msg_text_of(m: &Value) -> String {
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
pub(crate) fn tokens_of(v: Option<&Value>) -> [u64; 5] {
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

pub(crate) fn tokens_wire(t: [u64; 5]) -> Value {
    json!({"input": t[0], "output": t[1], "reasoning": t[2], "cache": {"read": t[3], "write": t[4]}})
}

pub(crate) fn strip_command_frontmatter(text: &str) -> String {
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
pub(crate) fn command_template(directory: &str, name: &str) -> Option<String> {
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
    match name {
        "init" => Some(include_str!("../../assets/commands/initialize.txt").to_string()),
        "review" => Some(include_str!("../../assets/commands/review.txt").to_string()),
        "automation" if crate::routes_misc::automations_enabled(directory) => {
            Some(include_str!("../../assets/commands/automation.txt").to_string())
        }
        _ => None,
    }
}

pub(crate) async fn session_command(
    State(s): State<crate::AppState>,
    Path(id): Path<String>,
    body: axum::body::Bytes,
) -> impl IntoResponse {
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
    if name == "goal" {
        return match crate::goal::handle_command(&s, &id, &parsed, &text, delivery) {
            Ok(()) => StatusCode::NO_CONTENT.into_response(),
            Err(message) => err_status(
                StatusCode::INTERNAL_SERVER_ERROR,
                crate::types::err_body("CommandExecutionError", &message, vec![("command", json!(name))]),
            )
            .into_response(),
        };
    }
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
    let substituted = if matches!(name.as_str(), "init" | "review") {
        let project_dir = std::process::Command::new("git")
            .args(["-C", &dir, "rev-parse", "--show-toplevel"])
            .output()
            .ok()
            .filter(|out| out.status.success())
            .map(|out| String::from_utf8_lossy(&out.stdout).trim().to_string())
            .filter(|root| !root.is_empty())
            .unwrap_or_else(|| dir.clone());
        let rendered = template.replace("${path}", &project_dir);
        rendered.replace("$ARGUMENTS", text.trim())
    } else if name == "automation" {
        template.replace("$ARGUMENTS", text.trim())
    } else {
        template.replace("$ARGUMENTS", &text)
    };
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

pub(crate) async fn session_background(State(s): State<crate::AppState>, Path(id): Path<String>) -> impl IntoResponse {
    if !session_exists(&s, &id) {
        return session_not_found_resp(&id).into_response();
    }
    for info in s.jobs.background_session(&id) {
        crate::job::publish_updated(&s.bus, &info);
    }
    StatusCode::NO_CONTENT.into_response()
}

pub(crate) async fn session_environment(
    State(s): State<crate::AppState>,
    Path(id): Path<String>,
    body: axum::body::Bytes,
) -> impl IntoResponse {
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

pub(crate) fn usage_tokens_and_cost(usage: &Value) -> (Value, f64) {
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

pub(crate) fn add_usage_to_session(s: &crate::AppState, id: &str, tokens: &Value, cost: f64) {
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

pub(crate) async fn session_generate(
    State(s): State<crate::AppState>,
    Path(id): Path<String>,
    headers: HeaderMap,
    body: axum::body::Bytes,
) -> impl IntoResponse {
    let parsed = body_json(&body);
    let Some(prompt) = parsed.get("prompt").and_then(Value::as_str) else {
        return err_status(
            StatusCode::BAD_REQUEST,
            crate::types::invalid_request("prompt is required and must be a string"),
        )
        .into_response();
    };
    let files = match parsed.get("files") {
        None | Some(Value::Null) => Vec::new(),
        Some(Value::Array(items)) => items.clone(),
        Some(_) => {
            return err_status(
                StatusCode::BAD_REQUEST,
                crate::types::invalid_request_wire("files must be an array", &[("field", json!("files"))]),
            )
            .into_response();
        }
    };
    let skills = match parsed.get("skills") {
        None | Some(Value::Null) => Vec::new(),
        Some(Value::Array(items)) => items.clone(),
        Some(_) => {
            return err_status(
                StatusCode::BAD_REQUEST,
                crate::types::invalid_request_wire("skills must be an array", &[("field", json!("skills"))]),
            )
            .into_response();
        }
    };
    let trace = crate::providers::traceparent_headers(&headers);
    match crate::session::generate::generate(&s.engine, &id, prompt, &files, &skills, &trace).await {
        Ok(outcome) => Json(json!({
            "data": {
                "text": outcome.text,
                "tokens": outcome.tokens,
                "cost": outcome.cost,
            }
        }))
        .into_response(),
        Err(crate::session::generate::GenerateFailure::NotFound(id)) => session_not_found_resp(&id).into_response(),
        Err(crate::session::generate::GenerateFailure::InvalidRequest { message, field }) => err_status(
            StatusCode::BAD_REQUEST,
            crate::types::invalid_request_wire(&message, &[("field", json!(field))]),
        )
        .into_response(),
        Err(crate::session::generate::GenerateFailure::SkillLoad { skill, message }) => err_status(
            StatusCode::BAD_GATEWAY,
            crate::types::err_body("SkillLoadError", &message, vec![("skill", json!(skill))]),
        )
        .into_response(),
        Err(crate::session::generate::GenerateFailure::ServiceUnavailable(message)) => err_status(
            StatusCode::SERVICE_UNAVAILABLE,
            crate::types::err_body("ServiceUnavailableError", &message, Vec::new()),
        )
        .into_response(),
        Err(crate::session::generate::GenerateFailure::Provider {
            provider_id,
            message,
            reason,
        }) => err_status(
            StatusCode::BAD_GATEWAY,
            crate::types::err_body(
                "ProviderRequestError",
                &message,
                vec![("providerID", json!(provider_id)), ("reason", json!(reason))],
            ),
        )
        .into_response(),
    }
}

pub(crate) async fn session_message_get(
    State(s): State<crate::AppState>,
    headers: HeaderMap,
    Path((id, message_id)): Path<(String, String)>,
) -> impl IntoResponse {
    let Some(info) = session_info(&s, &id) else {
        return session_not_found_resp(&id).into_response();
    };
    let engine = s.engine.clone();
    let lookup_session_id = id.clone();
    let lookup_message_id = message_id.clone();
    let message = match tokio::task::spawn_blocking(move || engine.message_by_id(&lookup_session_id, &lookup_message_id)).await {
        Ok(message) => message,
        Err(error) => {
            tracing::error!(%error, session = %id, message = %message_id, "message lookup blocking task failed");
            return StatusCode::INTERNAL_SERVER_ERROR.into_response();
        }
    };
    match message {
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

pub(crate) async fn session_stats(State(s): State<crate::AppState>, Query(q): Query<HashMap<String, String>>) -> impl IntoResponse {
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
    for info in s.engine.list_including_sides() {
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
    let to = to_q.unwrap_or_else(|| range_to.unwrap_or_else(crate::types::now_ms));
    let from = from_q.unwrap_or_else(|| range_from.unwrap_or(to));
    if from >= to {
        return err_status(
            StatusCode::BAD_REQUEST,
            crate::types::err_body("InvalidRequestError", "Stats range must end after it starts", Vec::new()),
        )
        .into_response();
    }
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

pub(crate) fn agents_md_text(directory: &str) -> String {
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

pub(crate) async fn session_context_raw(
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

pub(crate) fn valid_instruction_key(key: &str) -> bool {
    let mut chars = key.chars();
    match chars.next() {
        Some(c) if c.is_ascii_lowercase() || c.is_ascii_digit() => {}
        _ => return false,
    }
    chars.all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || matches!(c, '.' | '_' | '-'))
}

pub(crate) async fn instruction_entries_list(State(s): State<crate::AppState>, Path(id): Path<String>) -> impl IntoResponse {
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

pub(crate) async fn instruction_entry_put(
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

pub(crate) async fn instruction_entry_delete(
    State(s): State<crate::AppState>,
    Path((id, key)): Path<(String, String)>,
) -> impl IntoResponse {
    if !session_exists(&s, &id) {
        return session_not_found_resp(&id).into_response();
    }
    lock_instruction_entries().retain(|e| {
        !(e.get("sessionID").and_then(Value::as_str) == Some(id.as_str()) && e.get("key").and_then(Value::as_str) == Some(key.as_str()))
    });
    StatusCode::NO_CONTENT.into_response()
}

pub(crate) async fn session_log(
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
    //
    // The flush + SQLite decode + SSE rendering can be large (100k rows), so
    // keep all of it off the Tokio worker. The closure owns the engine Arc
    // and session id; storage remains synchronous behind the Db mutex.
    let engine = s.engine.clone();
    let blocking_id = id.clone();
    let rendered = tokio::task::spawn_blocking(move || {
        use std::io::Write as _;

        let events: Vec<Value> = engine
            .session_log(&blocking_id, 100_000)
            .into_iter()
            .filter(|e| e.get("seq").and_then(Value::as_i64).unwrap_or(0) > after)
            .collect();
        let mut out: Vec<u8> = Vec::new();
        let mut last_seq = after;
        for mut event in events {
            let seq = event.get("seq").and_then(Value::as_i64).unwrap_or(0);
            last_seq = seq;
            let ty = event
                .get("type")
                .and_then(Value::as_str)
                .unwrap_or("message")
                .to_owned();
            let created = event.pointer("/time/created").and_then(Value::as_i64).unwrap_or(0);
            let mut data = event
                .as_object_mut()
                .and_then(|object| object.remove("data"))
                .unwrap_or(Value::Null);
            if let Some(obj) = data.as_object_mut() {
                obj.entry("sessionID".to_string()).or_insert_with(|| json!(blocking_id));
            }
            let wire = crate::types::log_entry_wire(seq, &ty, data, created);
            let _ = write!(out, "id: {seq}\nevent: {ty}\ndata: ");
            let _ = serde_json::to_writer(&mut out, &wire);
            out.extend_from_slice(b"\n\n");
        }
        if let Some(message) = crate::routes_misc::take_session_log_failure(&blocking_id) {
            // Seam-armed mid-stream failure: reserved SSE failure event with
            // the exact Effect Cause-JSON payload shape (captured from the
            // upstream fake-app probe, r53), replacing `log.synced`.
            let message_json = serde_json::to_string(&message).unwrap_or_else(|_| "\"\"".to_string());
            let _ = write!(
                out,
                "event: effect/http-api/stream/failure\ndata: [{{\"_tag\":\"Die\",\"defect\":{{\"name\":\"Error\",\"message\":{message_json}}}}}]\n\n"
            );
        } else {
            let synced = crate::types::log_entry_wire(last_seq, "log.synced", json!({"sessionID": blocking_id}), 0);
            let _ = out.extend_from_slice(b"event: log.synced\ndata: ");
            let _ = serde_json::to_writer(&mut out, &synced);
            out.extend_from_slice(b"\n\n");
        }
        out
    })
    .await;
    let body = match rendered {
        Ok(body) => body,
        Err(error) => {
            tracing::error!(%error, session = %id, "session log blocking task failed");
            return StatusCode::INTERNAL_SERVER_ERROR.into_response();
        }
    };
    bytes_response(
        StatusCode::OK,
        vec![("content-type".to_string(), "text/event-stream".to_string())],
        body,
    )
    .into_response()
}

pub(crate) async fn session_skill_activate(
    State(s): State<crate::AppState>,
    Path(id): Path<String>,
    body: axum::body::Bytes,
) -> impl IntoResponse {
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
    s.engine.hydrate_session_info(&id);
    s.engine.db.insert_message(&id, &msg).ok();
    {
        let mut guard = s.engine.sessions.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(sess) = guard.get_mut(&id)
            && sess.messages_loaded
        {
            sess.messages.push(msg.clone());
        }
    }
    let event_data = json!({"id": skill_id, "name": skill_name, "text": text});
    s.engine.emit_session_event(&id, "session.skill.activated", event_data.clone());
    let resume = parsed.get("resume").and_then(Value::as_bool).unwrap_or(true);
    if resume {
        spawn_session_run(s.engine.clone(), s.jobs.clone(), id, String::new());
    }
    StatusCode::NO_CONTENT.into_response()
}

pub(crate) async fn session_side_create(
    State(s): State<crate::AppState>,
    Path(id): Path<String>,
    body: Option<Json<Value>>,
) -> impl IntoResponse {
    let payload_error = |message: &str| {
        err_status(
            StatusCode::BAD_REQUEST,
            crate::types::err_body("InvalidRequestError", message, vec![("kind", json!("Payload"))]),
        )
    };
    let b = body.map(|j| j.0).unwrap_or(json!({}));
    let Some(object) = b.as_object() else {
        return payload_error("request body must be a JSON object");
    };
    if let Some(unknown) = object.keys().find(|key| key.as_str() != "question") {
        return payload_error(&format!("unknown field: {unknown}"));
    }
    let Some(question) = object.get("question").and_then(Value::as_str) else {
        return payload_error("question is required and must be a string");
    };
    if question.is_empty() {
        return payload_error("question must not be empty");
    }
    match s.engine.create_side(&id, question) {
        Ok(info) => {
            if let Some(thread_id) = info.get("id").and_then(Value::as_str) {
                spawn_session_run(s.engine.clone(), s.jobs.clone(), thread_id.to_string(), question.to_string());
            }
            Json(json!({"data": crate::types::session_info_wire(&info)})).into_response()
        }
        Err(crate::session::SessionError::NotFound(missing)) => session_not_found_resp(&missing),
        Err(crate::session::SessionError::ForkEmpty(session_id)) => err_status(
            StatusCode::BAD_REQUEST,
            crate::types::err_body(
                "InvalidRequestError",
                &format!("Cannot fork empty session: {session_id}"),
                vec![("kind", json!("empty_session"))],
            ),
        ),
        Err(crate::session::SessionError::Storage(message)) => {
            err_status(StatusCode::INTERNAL_SERVER_ERROR, crate::types::db_error_body(&message))
        }
        Err(error) => err_status(StatusCode::BAD_REQUEST, crate::types::invalid_request(&error.to_string())),
    }
}

pub(crate) async fn session_side_list(State(s): State<crate::AppState>, Path(id): Path<String>) -> impl IntoResponse {
    if !session_exists(&s, &id) {
        return session_not_found_resp(&id);
    }
    match s.engine.list_sides(&id) {
        Ok(rows) => {
            let data: Vec<Value> = rows.iter().map(crate::types::session_info_wire).collect();
            Json(json!({"data": data})).into_response()
        }
        Err(crate::session::SessionError::NotFound(missing)) => session_not_found_resp(&missing),
        Err(crate::session::SessionError::Storage(message)) => {
            err_status(StatusCode::INTERNAL_SERVER_ERROR, crate::types::db_error_body(&message))
        }
        Err(error) => err_status(StatusCode::BAD_REQUEST, crate::types::invalid_request(&error.to_string())),
    }
}

pub(crate) async fn session_side_metadata(State(s): State<crate::AppState>, Path(id): Path<String>) -> impl IntoResponse {
    let info = s.engine.get(&id).or_else(|| {
        if s.engine.hydrate_session_info(&id) {
            s.engine.get(&id)
        } else {
            None
        }
    });
    let Some(info) = info else {
        return session_not_found_resp(&id);
    };
    let main_session_id = if info.get("fork").is_some_and(Value::is_object) {
        s.engine.side_parent(&id)
    } else {
        None
    };
    let Some(main_session_id) = main_session_id else {
        return Json(json!({"data": null})).into_response();
    };
    let mut data = serde_json::Map::new();
    data.insert("mainSessionID".to_string(), Value::String(main_session_id));
    if let Some(agent) = info.get("agent").filter(|value| !value.is_null()) {
        data.insert("agent".to_string(), agent.clone());
    }
    if let Some(model) = info.get("model").filter(|value| value.is_object()) {
        let mut picked = serde_json::Map::new();
        for key in ["id", "providerID", "variant"] {
            if let Some(value) = model.get(key).filter(|value| !value.is_null()) {
                picked.insert(key.to_string(), value.clone());
            }
        }
        data.insert("model".to_string(), Value::Object(picked));
    }
    Json(json!({"data": Value::Object(data)})).into_response()
}

pub(crate) async fn session_wait(State(s): State<crate::AppState>, Path(id): Path<String>) -> impl IntoResponse {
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

pub(crate) async fn client_mcp_token(
    State(s): State<crate::AppState>,
    axum::extract::RawQuery(raw): axum::extract::RawQuery,
    headers: HeaderMap,
) -> impl IntoResponse {
    // Mirror persistent_connect_token: custom header (forces CORS preflight)
    // plus same-host/allowed Origin when Origin+Host present; absent Origin
    // (non-browser) passes the origin leg only.
    let header_ok = header_str(&headers, "x-opencode-ticket").as_deref() == Some("1");
    let origin_ok = match (header_str(&headers, "origin"), header_str(&headers, "host")) {
        (Some(origin), Some(host)) => origin.contains(&host) || crate::is_allowed_cors_origin_in(&origin, &s.directory),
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

pub(crate) async fn client_mcp_attach(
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
    // winning over the Basic header) attaches instead. Credential check
    // mirrors `credential_authorized` in main.rs (private there): fixed
    // `opencode` username plus server password or a signed session token.
    let ticket = crate::query_one(&pairs, "ticket").filter(|t| !t.is_empty());
    let attach_ok = match &ticket {
        Some(t) => s.pty_tickets.consume(t, &format!("{bound_name}@{bound_loc}")),
        None => {
            let credential_authorized = |username: &str, presented: &str, expected: &str| {
                !expected.is_empty()
                    && !presented.is_empty()
                    && username == "opencode"
                    && (crate::pairing::tokens_match(presented, expected) || crate::pairing::verify_session(presented, expected))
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
                    // `credentialFromRequest`).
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
        Ok(ws) => {
            // Attach creates/registers the location upstream-side
            // (`LocationServiceMap.has` observable via /api/debug/location).
            crate::location_tracker::register(&bound_loc);
            ws.on_upgrade(move |socket| crate::pty_ws::client_mcp_ws_handler_named(socket, bound_name, bound_loc))
                .into_response()
        }
        Err(e) => e.into_response(),
    }
}

// --- GET /api/session (filtering, ordering, keyset pagination) ---

#[derive(Debug, Clone, Default)]
struct SessionListFilters {
    parent: Option<String>,
    archived: Option<bool>,
    search: Option<String>,
    directory: Option<String>,
    project: Option<String>,
    subpath: Option<String>,
}

#[derive(Debug, Clone)]
struct SessionListCursor {
    direction: String,
    order: String,
    filters: SessionListFilters,
    anchor_created: i64,
    anchor_id: String,
}

fn session_list_filters_from_query(pairs: &[(String, String)]) -> Result<(SessionListFilters, String), axum::response::Response> {
    let invalid = |field: &str, message: String| {
        err_status(
            StatusCode::BAD_REQUEST,
            crate::types::err_body(
                "InvalidRequestError",
                &message,
                vec![("kind", json!("Query")), ("field", json!(field))],
            ),
        )
    };
    let parent = crate::query_one(pairs, "parentID");
    let archived = match crate::query_one(pairs, "archived").as_deref() {
        None => None,
        Some("true") => Some(true),
        Some("false") => Some(false),
        Some(other) => return Err(invalid("archived", format!("invalid archived: {other:?}")).into_response()),
    };
    let order = match crate::query_one(pairs, "order").as_deref() {
        None => "desc".to_string(),
        Some(value @ ("asc" | "desc")) => value.to_string(),
        Some(other) => return Err(invalid("order", format!("invalid order: {other:?}")).into_response()),
    };
    let filters = SessionListFilters {
        parent,
        archived,
        search: crate::query_one(pairs, "search").filter(|value| !value.is_empty()),
        directory: crate::query_one(pairs, "directory").filter(|value| !value.is_empty()),
        project: crate::query_one(pairs, "project").filter(|value| !value.is_empty()),
        subpath: crate::query_one(pairs, "subpath").filter(|value| !value.is_empty()),
    };
    Ok((filters, order))
}

fn session_list_cursor_encode(cursor: &SessionListCursor) -> String {
    let value = json!({
        "v": 1,
        "direction": cursor.direction,
        "order": cursor.order,
        "parent": cursor.filters.parent,
        "archived": cursor.filters.archived,
        "search": cursor.filters.search,
        "directory": cursor.filters.directory,
        "project": cursor.filters.project,
        "subpath": cursor.filters.subpath,
        "created": cursor.anchor_created,
        "id": cursor.anchor_id,
    });
    crate::simd::base64url_encode(value.to_string().as_bytes())
}

fn session_list_cursor_decode(raw: &str) -> Option<SessionListCursor> {
    let bytes = crate::session::base64url_decode(raw)?;
    let value: Value = serde_json::from_slice(&bytes).ok()?;
    let obj = value.as_object()?;
    if obj.keys().any(|key| {
        !matches!(
            key.as_str(),
            "v" | "direction" | "order" | "parent" | "archived" | "search" | "directory" | "project" | "subpath" | "created" | "id"
        )
    }) {
        return None;
    }
    if obj.get("v").and_then(Value::as_u64) != Some(1) {
        return None;
    }
    let direction = obj.get("direction")?.as_str()?;
    if !matches!(direction, "next" | "previous") {
        return None;
    }
    let order = obj.get("order")?.as_str()?;
    if !matches!(order, "asc" | "desc") {
        return None;
    }
    let opt_string = |key: &str| -> Option<Option<String>> {
        match obj.get(key) {
            None | Some(Value::Null) => Some(None),
            Some(Value::String(value)) => Some(Some(value.clone())),
            Some(_) => None,
        }
    };
    let archived = match obj.get("archived") {
        None | Some(Value::Null) => None,
        Some(Value::Bool(value)) => Some(*value),
        Some(_) => return None,
    };
    Some(SessionListCursor {
        direction: direction.to_string(),
        order: order.to_string(),
        filters: SessionListFilters {
            parent: opt_string("parent")?,
            archived,
            search: opt_string("search")?,
            directory: opt_string("directory")?,
            project: opt_string("project")?,
            subpath: opt_string("subpath")?,
        },
        anchor_created: obj.get("created")?.as_i64()?,
        anchor_id: obj.get("id")?.as_str().filter(|id| id.starts_with("ses_"))?.to_string(),
    })
}

fn session_title_like_match(pattern: &str, text: &str) -> bool {
    // "Contains" semantics: wrap the caller pattern with `%` wildcards on
    // both sides (explicit `%`/`_` remain wildcards).
    let pattern: Vec<char> = std::iter::once('%')
        .chain(pattern.to_lowercase().chars())
        .chain(std::iter::once('%'))
        .collect();
    let text: Vec<char> = text.to_lowercase().chars().collect();
    let mut prev = vec![false; text.len() + 1];
    prev[0] = true;
    for &p in &pattern {
        let mut next = vec![false; text.len() + 1];
        if p == '%' {
            let mut seen = false;
            for (i, slot) in next.iter_mut().enumerate() {
                if prev[i] {
                    seen = true;
                }
                *slot = seen;
            }
        } else {
            for i in 1..=text.len() {
                if prev[i - 1] && (p == '_' || p == text[i - 1]) {
                    next[i] = true;
                }
            }
        }
        prev = next;
    }
    prev[text.len()]
}

fn session_matches_list_filters(session: &Value, filters: &SessionListFilters) -> bool {
    let parent = session.get("parentID").and_then(Value::as_str).filter(|value| !value.is_empty());
    match filters.parent.as_deref() {
        None => {}
        Some("null") if parent.is_some() => return false,
        Some("null") => {}
        Some(parent_id) if parent != Some(parent_id) => return false,
        Some(_) => {}
    }
    let is_archived = session.pointer("/time/archived").is_some_and(|value| !value.is_null());
    if let Some(archived) = filters.archived
        && archived != is_archived
    {
        return false;
    }
    if let Some(search) = &filters.search {
        let title = session.get("title").and_then(Value::as_str).unwrap_or("");
        if !session_title_like_match(search, title) {
            return false;
        }
    }
    if let Some(wanted) = &filters.directory
        && super::session_directory(session).as_deref() != Some(wanted.as_str())
    {
        return false;
    }
    if let Some(project) = &filters.project
        && session.get("projectID").and_then(Value::as_str) != Some(project.as_str())
    {
        return false;
    }
    if let Some(subpath) = &filters.subpath
        && session.get("subpath").and_then(Value::as_str) != Some(subpath.as_str())
    {
        return false;
    }
    true
}

fn session_order_parts(session: &Value) -> (i64, &str) {
    // Upstream `SessionStore.list` orders and anchors by time.updated.
    (
        session
            .pointer("/time/updated")
            .or_else(|| session.pointer("/time/created"))
            .and_then(Value::as_i64)
            .unwrap_or(0),
        session.get("id").and_then(Value::as_str).unwrap_or(""),
    )
}

/// `GET /api/session`: filter by parent/archive/search/location, order by
/// creation time (asc/desc), and paginate with opaque cursors carrying the
/// page's filters and order.
pub(crate) fn session_list_response(s: &crate::AppState, raw: Option<&str>) -> axum::response::Response {
    let pairs = crate::parse_raw_query(raw.unwrap_or(""));
    let limit = match crate::query_one(&pairs, "limit") {
        None => 50usize,
        Some(raw_limit) => match raw_limit.parse::<usize>() {
            Ok(value) if (1..=1000).contains(&value) => value,
            _ => {
                return err_status(
                    StatusCode::BAD_REQUEST,
                    crate::types::err_body(
                        "InvalidRequestError",
                        &format!("invalid limit: {raw_limit:?}"),
                        vec![("kind", json!("Query")), ("field", json!("limit"))],
                    ),
                )
                .into_response();
            }
        },
    };
    let raw_cursor = pairs.iter().find(|(key, _)| key == "cursor").map(|(_, value)| value.clone());
    let (cursor, filters, order) = if let Some(raw_cursor) = raw_cursor {
        if pairs.iter().any(|(key, _)| key == "order") {
            return err_status(
                StatusCode::BAD_REQUEST,
                crate::types::err_body("InvalidCursorError", "Cursor cannot be combined with order", Vec::new()),
            )
            .into_response();
        }
        match session_list_cursor_decode(&raw_cursor) {
            Some(cursor) => (Some(cursor.clone()), cursor.filters, cursor.order),
            None => {
                return err_status(
                    StatusCode::BAD_REQUEST,
                    crate::types::err_body("InvalidCursorError", "Invalid cursor", Vec::new()),
                )
                .into_response();
            }
        }
    } else {
        match session_list_filters_from_query(&pairs) {
            Ok((filters, order)) => (None, filters, order),
            Err(response) => return response,
        }
    };
    let parent_filter = match filters.parent.as_deref() {
        None => crate::session::ParentFilter::Any,
        Some("null") => crate::session::ParentFilter::Root,
        Some(id) => crate::session::ParentFilter::ChildrenOf(id),
    };
    let mut sessions: Vec<Value> = s
        .engine
        .list_filtered(parent_filter, filters.archived)
        .into_iter()
        .filter(|session| session_matches_list_filters(session, &filters))
        .collect();
    sessions.sort_by(|a, b| {
        let cmp = session_order_parts(a).cmp(&session_order_parts(b));
        if order == "asc" { cmp } else { cmp.reverse() }
    });
    let compare_anchor =
        |session: &Value, anchor: (i64, &str)| -> std::cmp::Ordering { session_order_parts(session).cmp(&(anchor.0, anchor.1)) };
    let after_anchor = |session: &Value, anchor: (i64, &str)| -> bool {
        let ordering = compare_anchor(session, anchor);
        if order == "asc" {
            ordering == std::cmp::Ordering::Greater
        } else {
            ordering == std::cmp::Ordering::Less
        }
    };
    let before_anchor = |session: &Value, anchor: (i64, &str)| -> bool {
        let ordering = compare_anchor(session, anchor);
        if order == "asc" {
            ordering == std::cmp::Ordering::Less
        } else {
            ordering == std::cmp::Ordering::Greater
        }
    };
    let mut before_count = 0usize;
    let mut page: Vec<Value>;
    let mut has_next;
    match &cursor {
        None => {
            let end = limit.min(sessions.len());
            page = sessions[..end].to_vec();
            has_next = sessions.len() > end;
        }
        Some(cursor) => {
            let anchor = (cursor.anchor_created, cursor.anchor_id.as_str());
            if cursor.direction == "next" {
                let start = sessions.partition_point(|session| !after_anchor(session, anchor));
                let end = (start + limit).min(sessions.len());
                before_count = start;
                has_next = end < sessions.len();
                page = sessions[start..end].to_vec();
            } else {
                let cut = sessions.partition_point(|session| before_anchor(session, anchor));
                let start = cut.saturating_sub(limit);
                before_count = start;
                has_next = cut < sessions.len();
                page = sessions[start..cut].to_vec();
            }
        }
    }
    let _ = before_count;
    let previous = page.first().map(|first| {
        let (created, id) = session_order_parts(first);
        session_list_cursor_encode(&SessionListCursor {
            direction: "previous".to_string(),
            order: order.clone(),
            filters: filters.clone(),
            anchor_created: created,
            anchor_id: id.to_string(),
        })
    });
    let next = page.last().map(|last| {
        let (created, id) = session_order_parts(last);
        session_list_cursor_encode(&SessionListCursor {
            direction: "next".to_string(),
            order: order.clone(),
            filters: filters.clone(),
            anchor_created: created,
            anchor_id: id.to_string(),
        })
    });
    let data: Vec<Value> = page.iter().map(crate::types::session_info_wire).collect();
    Json(json!({"data": data, "cursor": {"previous": previous, "next": next}})).into_response()
}

#[cfg(test)]
mod session_list_tests {
    use super::*;

    #[test]
    fn search_matches_substring_with_like_wildcards() {
        assert!(session_title_like_match("refund", "Customer REFUND request"));
        assert!(session_title_like_match("cust%request", "Customer refund request"));
        assert!(session_title_like_match("r_fund", "refund"));
        assert!(!session_title_like_match("refund", "unrelated title"));
    }

    #[test]
    fn cursor_round_trips_filters_order_and_anchor() {
        let cursor = SessionListCursor {
            direction: "next".to_string(),
            order: "asc".to_string(),
            filters: SessionListFilters {
                parent: Some("ses_parent".to_string()),
                archived: Some(false),
                search: Some("%needle%".to_string()),
                directory: Some("/work".to_string()),
                project: Some("proj".to_string()),
                subpath: Some("sub".to_string()),
            },
            anchor_created: 1234,
            anchor_id: "ses_anchor".to_string(),
        };
        let encoded = session_list_cursor_encode(&cursor);
        let decoded = session_list_cursor_decode(&encoded).expect("cursor decodes");
        assert_eq!(decoded.direction, "next");
        assert_eq!(decoded.order, "asc");
        assert_eq!(decoded.anchor_created, 1234);
        assert_eq!(decoded.anchor_id, "ses_anchor");
        assert_eq!(decoded.filters.parent.as_deref(), Some("ses_parent"));
        assert_eq!(decoded.filters.archived, Some(false));
        assert_eq!(decoded.filters.search.as_deref(), Some("%needle%"));
        assert_eq!(decoded.filters.directory.as_deref(), Some("/work"));
        assert_eq!(decoded.filters.project.as_deref(), Some("proj"));
        assert_eq!(decoded.filters.subpath.as_deref(), Some("sub"));
        assert!(session_list_cursor_decode("not-a-cursor").is_none());
    }
}
