use super::*;

// --- experimental config PATCH (JSONC-preserving, docs/r3-config-notes) ---
// Port of upstream core/config.ts applyPatch/applyAgentModelPatch/editConfigJson
// (jsonc-parser `modify` semantics): comments and unrelated text survive.

pub(crate) fn skip_ws_comments(b: &[u8], mut i: usize) -> usize {
    loop {
        while i < b.len() && matches!(b[i], b' ' | b'\t' | b'\n' | b'\r') {
            i += 1;
        }
        if i + 1 < b.len() && b[i] == b'/' && b[i + 1] == b'/' {
            while i < b.len() && b[i] != b'\n' {
                i += 1;
            }
            continue;
        }
        if i + 1 < b.len() && b[i] == b'/' && b[i + 1] == b'*' {
            i += 2;
            while i + 1 < b.len() && !(b[i] == b'*' && b[i + 1] == b'/') {
                i += 1;
            }
            i = (i + 2).min(b.len());
            continue;
        }
        return i;
    }
}

pub(crate) fn parse_jsonc_string(b: &[u8], start: usize) -> Option<(String, usize)> {
    if b.get(start) != Some(&b'"') {
        return None;
    }
    let mut out: Vec<u8> = Vec::new();
    let mut i = start + 1;
    while i < b.len() {
        match b[i] {
            b'"' => return String::from_utf8(out).ok().map(|s| (s, i + 1)),
            b'\\' => {
                i += 1;
                let c = *b.get(i)?;
                let decoded: Option<char> = match c {
                    b'"' => Some('"'),
                    b'\\' => Some('\\'),
                    b'/' => Some('/'),
                    b'b' => Some('\u{8}'),
                    b'f' => Some('\u{c}'),
                    b'n' => Some('\n'),
                    b'r' => Some('\r'),
                    b't' => Some('\t'),
                    b'u' => {
                        let hex = std::str::from_utf8(b.get(i + 1..i + 5)?).ok()?;
                        let mut cp = u32::from_str_radix(hex, 16).ok()?;
                        i += 4;
                        if (0xD800..0xDC00).contains(&cp) {
                            // possible surrogate pair
                            if b.get(i + 1) == Some(&b'\\') && b.get(i + 2) == Some(&b'u') {
                                if let Some(hex2) = b.get(i + 3..i + 7).and_then(|s| std::str::from_utf8(s).ok()) {
                                    if let Ok(lo) = u32::from_str_radix(hex2, 16) {
                                        if (0xDC00..0xE000).contains(&lo) {
                                            cp = 0x10000 + ((cp - 0xD800) << 10) + (lo - 0xDC00);
                                            i += 6;
                                        }
                                    }
                                }
                            }
                        }
                        char::from_u32(cp)
                    }
                    _ => None,
                };
                let ch = decoded?;
                let mut buf = [0u8; 4];
                out.extend_from_slice(ch.encode_utf8(&mut buf).as_bytes());
                i += 1;
            }
            other => {
                out.push(other);
                i += 1;
            }
        }
    }
    None
}

pub(crate) fn jsonc_value_span(b: &[u8], i: usize) -> Option<(usize, usize)> {
    let start = skip_ws_comments(b, i);
    match *b.get(start)? {
        b'"' => {
            let (_, end) = parse_jsonc_string(b, start)?;
            Some((start, end))
        }
        b'{' => {
            let mut pos = skip_ws_comments(b, start + 1);
            if b.get(pos) == Some(&b'}') {
                return Some((start, pos + 1));
            }
            loop {
                pos = skip_ws_comments(b, pos);
                let (_, kend) = parse_jsonc_string(b, pos)?;
                pos = skip_ws_comments(b, kend);
                if b.get(pos) != Some(&b':') {
                    return None;
                }
                let (_, vend) = jsonc_value_span(b, pos + 1)?;
                pos = skip_ws_comments(b, vend);
                match b.get(pos) {
                    Some(b',') => pos += 1,
                    Some(b'}') => return Some((start, pos + 1)),
                    _ => return None,
                }
            }
        }
        b'[' => {
            let mut pos = skip_ws_comments(b, start + 1);
            if b.get(pos) == Some(&b']') {
                return Some((start, pos + 1));
            }
            loop {
                let (_, vend) = jsonc_value_span(b, pos)?;
                pos = skip_ws_comments(b, vend);
                match b.get(pos) {
                    Some(b',') => pos += 1,
                    Some(b']') => return Some((start, pos + 1)),
                    _ => return None,
                }
            }
        }
        _ => {
            let mut pos = start;
            while pos < b.len() && !matches!(b[pos], b',' | b'}' | b']' | b' ' | b'\t' | b'\n' | b'\r') {
                pos += 1;
            }
            if pos == start {
                return None;
            }
            Some((start, pos))
        }
    }
}

#[derive(Clone)]
pub(crate) struct JsoncMember {
    key: String,
    key_start: usize,
    value_start: usize,
    value_end: usize,
}

pub(crate) fn jsonc_object_members(b: &[u8], obj_start: usize) -> Option<Vec<JsoncMember>> {
    if b.get(obj_start) != Some(&b'{') {
        return None;
    }
    let mut members = Vec::new();
    let mut pos = skip_ws_comments(b, obj_start + 1);
    if b.get(pos) == Some(&b'}') {
        return Some(members);
    }
    loop {
        pos = skip_ws_comments(b, pos);
        if b.get(pos) == Some(&b'}') {
            return Some(members);
        }
        let (key, kend) = parse_jsonc_string(b, pos)?;
        let key_start = pos;
        pos = skip_ws_comments(b, kend);
        if b.get(pos) != Some(&b':') {
            return None;
        }
        let (vstart, vend) = jsonc_value_span(b, pos + 1)?;
        members.push(JsoncMember {
            key,
            key_start,
            value_start: vstart,
            value_end: vend,
        });
        pos = skip_ws_comments(b, vend);
        match b.get(pos) {
            Some(b',') => pos += 1,
            Some(b'}') => return Some(members),
            _ => return None,
        }
    }
}

pub(crate) fn jsonc_find_member(text: &str, path: &[&str]) -> Option<JsoncMember> {
    let b = text.as_bytes();
    let mut pos = skip_ws_comments(b, 0);
    for (idx, segment) in path.iter().enumerate() {
        let members = jsonc_object_members(b, pos)?;
        let member = members.into_iter().find(|m| m.key == *segment)?;
        if idx + 1 == path.len() {
            return Some(member);
        }
        pos = member.value_start;
    }
    None
}

pub(crate) fn jsonc_object_at(text: &str, path: &[&str]) -> Option<(usize, usize)> {
    let b = text.as_bytes();
    let span = if path.is_empty() {
        jsonc_value_span(b, 0)?
    } else {
        let member = jsonc_find_member(text, path)?;
        (member.value_start, member.value_end)
    };
    if b.get(span.0) == Some(&b'{') { Some(span) } else { None }
}

pub(crate) fn jsonc_member_indent(text: &str, members: &[JsoncMember]) -> String {
    let Some(first) = members.first() else {
        return "  ".to_string();
    };
    let line_start = text[..first.key_start].rfind('\n').map(|i| i + 1).unwrap_or(0);
    let indent = &text[line_start..first.key_start];
    if indent.chars().all(|c| c == ' ' || c == '\t') && !indent.is_empty() {
        indent.to_string()
    } else {
        "  ".to_string()
    }
}

pub(crate) fn jsonc_insert_member(text: &str, parent_path: &[&str], key: &str, value_json: &str) -> String {
    let Some((ostart, oend)) = jsonc_object_at(text, parent_path) else {
        return text.to_string();
    };
    let b = text.as_bytes();
    let members = jsonc_object_members(b, ostart).unwrap_or_default();
    let key_json = serde_json::to_string(key).unwrap_or_else(|_| "\"\"".to_string());
    let close = oend - 1; // index of '}'
    let insertion = if members.is_empty() {
        format!("{key_json}: {value_json}")
    } else {
        // trailing comma already present?
        let mut p = close;
        while p > ostart + 1 && matches!(b[p - 1], b' ' | b'\t' | b'\n' | b'\r') {
            p -= 1;
        }
        let indent = jsonc_member_indent(text, &members);
        if p > ostart + 1 && b[p - 1] == b',' {
            format!("\n{indent}{key_json}: {value_json}")
        } else {
            format!(",\n{indent}{key_json}: {value_json}")
        }
    };
    let mut out = String::with_capacity(text.len() + insertion.len());
    out.push_str(&text[..close]);
    out.push_str(&insertion);
    out.push_str(&text[close..]);
    out
}

pub(crate) fn jsonc_set_value(text: &str, path: &[&str], value_json: &str) -> String {
    if path.is_empty() {
        return text.to_string();
    }
    if let Some(member) = jsonc_find_member(text, path) {
        let mut out = String::with_capacity(text.len());
        out.push_str(&text[..member.value_start]);
        out.push_str(value_json);
        out.push_str(&text[member.value_end..]);
        return out;
    }
    // Create missing parent objects one level at a time.
    let mut current = text.to_string();
    for i in 1..path.len() {
        let prefix = &path[..i];
        if jsonc_find_member(&current, prefix).is_none() {
            current = jsonc_insert_member(&current, &prefix[..i - 1], prefix[i - 1], "{}");
        }
    }
    jsonc_insert_member(&current, &path[..path.len() - 1], path[path.len() - 1], value_json)
}

pub(crate) fn jsonc_remove_value(text: &str, path: &[&str]) -> String {
    let Some(member) = jsonc_find_member(text, path) else {
        return text.to_string();
    };
    let b = text.as_bytes();
    let after = skip_ws_comments(b, member.value_end);
    let remove = if b.get(after) == Some(&b',') {
        (member.key_start, after + 1)
    } else {
        // look backwards for a separating comma
        let mut p = member.key_start;
        while p > 0 && matches!(b[p - 1], b' ' | b'\t' | b'\n' | b'\r') {
            p -= 1;
        }
        if p > 0 && b[p - 1] == b',' {
            (p - 1, member.value_end)
        } else {
            (member.key_start, member.value_end)
        }
    };
    let mut out = String::with_capacity(text.len());
    out.push_str(&text[..remove.0]);
    out.push_str(&text[remove.1..]);
    out
}

pub(crate) fn jsonc_edit(text: &str, path: &[&str], value: Option<Value>) -> String {
    match value {
        None => jsonc_remove_value(text, path),
        Some(v) => {
            let rendered = serde_json::to_string(&v).unwrap_or_else(|_| "null".to_string());
            jsonc_set_value(text, path, &rendered)
        }
    }
}

pub(crate) fn jsonc_prune_empty(text: &str, path: &[&str]) -> String {
    let mut current = text.to_string();
    let mut depth = path.len();
    while depth > 0 {
        let prefix = &path[..depth];
        let Some((ostart, _)) = jsonc_object_at(&current, prefix) else {
            break;
        };
        let empty = jsonc_object_members(current.as_bytes(), ostart).is_some_and(|m| m.is_empty());
        if !empty {
            break;
        }
        current = jsonc_remove_value(&current, prefix);
        depth -= 1;
    }
    current
}

pub(crate) fn parse_jsonc_value(text: &str) -> Value {
    serde_json::from_str::<Value>(&crate::config::strip_jsonc(text)).unwrap_or_else(|_| json!({}))
}

pub(crate) fn own_record<'a>(parent: &'a Value, key: &str) -> Option<&'a Value> {
    parent.get(key).filter(|v| v.is_object())
}

pub(crate) fn split_model_variant(model: &str) -> (String, Option<String>) {
    match model.find('#') {
        Some(i) => {
            let variant = &model[i + 1..];
            (
                model[..i].to_string(),
                if variant.is_empty() { None } else { Some(variant.to_string()) },
            )
        }
        None => (model.to_string(), None),
    }
}

pub(crate) fn apply_agent_model_patch(text: &str, id: &str, model: Option<&str>) -> String {
    let parsed = parse_jsonc_value(text);
    let Some(root) = parsed.as_object() else {
        return match model {
            Some(m) => jsonc_edit(text, &["agents", id, "model"], Some(json!(m))),
            None => text.to_string(),
        };
    };
    let _ = root;
    let native = own_record(&parsed, "agents").and_then(|agents| own_record(agents, id));
    let legacy_roots: Vec<&str> = ["mode", "agent"]
        .into_iter()
        .filter(|root| own_record(&parsed, root).is_some_and(|r| own_record(r, id).is_some()))
        .collect();
    if native.is_none() && !legacy_roots.is_empty() {
        if let Some(m) = model {
            let target = legacy_roots[0];
            let (base, variant) = split_model_variant(m);
            let with_model = jsonc_edit(text, &[target, id, "model"], Some(json!(base)));
            if let Some(v) = variant {
                return jsonc_edit(&with_model, &[target, id, "variant"], Some(json!(v)));
            }
            let entry = own_record(&parsed, target).and_then(|r| own_record(r, id));
            return if entry.is_some_and(|e| e.get("variant").is_some()) {
                jsonc_edit(&with_model, &[target, id, "variant"], None)
            } else {
                with_model
            };
        }
        let mut cleared = text.to_string();
        for root_name in &legacy_roots {
            let entry = own_record(&parsed, root_name).and_then(|r| own_record(r, id));
            if entry.is_some_and(|e| e.get("model").is_some()) {
                cleared = jsonc_edit(&cleared, &[root_name, id, "model"], None);
            }
            if entry.is_some_and(|e| e.get("variant").is_some()) {
                cleared = jsonc_edit(&cleared, &[root_name, id, "variant"], None);
            }
            cleared = jsonc_prune_empty(&cleared, &[root_name, id]);
        }
        if id == "title" && parsed.get("small_model").is_some_and(|v| v.is_string()) {
            return jsonc_edit(&cleared, &["agents", "title"], Some(json!({})));
        }
        return cleared;
    }
    if let Some(m) = model {
        return jsonc_edit(text, &["agents", id, "model"], Some(json!(m)));
    }
    let without_model = if native.is_some_and(|a| a.get("model").is_some()) {
        jsonc_edit(text, &["agents", id, "model"], None)
    } else {
        text.to_string()
    };
    let has_legacy_model = (id == "title" && parsed.get("small_model").is_some_and(|v| v.is_string()))
        || legacy_roots.iter().any(|root| {
            own_record(&parsed, root)
                .and_then(|r| own_record(r, id))
                .is_some_and(|e| e.get("model").is_some())
        });
    if has_legacy_model {
        return if native.is_some() {
            without_model
        } else {
            jsonc_edit(&without_model, &["agents", id], Some(json!({})))
        };
    }
    if native.is_some() {
        jsonc_prune_empty(&without_model, &["agents", id])
    } else {
        without_model
    }
}

pub(crate) fn apply_config_patch(text: &str, patch: &Value) -> Result<String, String> {
    let mut current = text.to_string();
    if let Some(shell) = patch.get("shell") {
        let value = match shell {
            Value::Null => None,
            Value::String(s) => Some(json!(s)),
            _ => return Err("shell must be a string or null".to_string()),
        };
        current = jsonc_edit(&current, &["shell"], value);
    }
    if let Some(agents) = patch.get("agents") {
        let Some(agents_obj) = agents.as_object() else {
            return Err("agents must be an object".to_string());
        };
        for (id, agent) in agents_obj {
            let Some(agent_obj) = agent.as_object() else {
                return Err(format!("agents.{id} must be an object"));
            };
            match agent_obj.get("model") {
                None => {}
                Some(Value::Null) => {
                    current = apply_agent_model_patch(&current, id, None);
                }
                Some(Value::String(m)) => {
                    current = apply_agent_model_patch(&current, id, Some(m));
                }
                Some(_) => return Err(format!("agents.{id}.model must be a string or null")),
            }
        }
    }
    if let Some(experimental) = patch.get("experimental") {
        let Some(exp_obj) = experimental.as_object() else {
            return Err("experimental must be an object".to_string());
        };
        for key in ["mcp_apps", "env_secrets"] {
            if let Some(v) = exp_obj.get(key) {
                let value = match v {
                    Value::Null => None,
                    Value::Bool(b) => Some(json!(b)),
                    _ => return Err(format!("experimental.{key} must be a boolean or null")),
                };
                current = jsonc_edit(&current, &["experimental", key], value);
            }
        }
    }
    Ok(current)
}

pub(crate) fn config_file_in_dir(directory: &std::path::Path) -> std::path::PathBuf {
    // Upstream update(): last existing of [opencode.json, opencode.jsonc], else jsonc.
    let json = directory.join("opencode.json");
    let jsonc = directory.join("opencode.jsonc");
    if jsonc.exists() {
        jsonc
    } else if json.exists() {
        json
    } else {
        jsonc
    }
}

pub(crate) fn pick_global_config_file() -> std::path::PathBuf {
    // Env override > shim temp-global > real global config, resolved (and
    // shim-cached) in config.rs; the file in that dir follows the same
    // jsonc-then-json preference as `global_config_path`.
    config_file_in_dir(&crate::config::resolved_global_config_dir())
}

pub(crate) async fn config_patch(body: axum::body::Bytes) -> impl IntoResponse {
    let parsed: Value = match serde_json::from_slice(&body) {
        Ok(v @ Value::Object(_)) => v,
        _ if body.is_empty() => json!({}),
        _ => {
            return err_status(
                StatusCode::BAD_REQUEST,
                crate::types::invalid_request("request body must be a JSON object"),
            )
            .into_response();
        }
    };
    let filepath = pick_global_config_file();
    let text = std::fs::read_to_string(&filepath).unwrap_or_else(|_| "{}\n".to_string());
    let updated = match apply_config_patch(&text, &parsed) {
        Ok(u) => u,
        Err(message) => {
            return err_status(StatusCode::BAD_REQUEST, crate::types::invalid_request(&message)).into_response();
        }
    };
    // env_secrets gate overlay: PATCH false/null must re-lock the endpoints
    // (the previous `!is_null` mapping turned an explicit false into enabled).
    if let Some(enabled) = parsed.pointer("/experimental/env_secrets") {
        let value = enabled.as_bool().unwrap_or(false);
        *ENV_SECRETS_ENABLED.lock().unwrap_or_else(|e| e.into_inner()) = Some(value);
    }
    if let Some(parent) = filepath.parent() {
        if std::fs::create_dir_all(parent).is_err() {
            let message = format!("Failed to write config: {}", filepath.display());
            return err_status(
                StatusCode::INTERNAL_SERVER_ERROR,
                crate::types::err_body("UnknownError", &message, vec![("ref", json!(crate::types::error_ref()))]),
            )
            .into_response();
        }
    }
    let final_text = if updated.ends_with('\n') { updated } else { format!("{updated}\n") };
    if let Err(e) = std::fs::write(&filepath, final_text) {
        let message = format!("Failed to write config: {e}");
        return err_status(
            StatusCode::INTERNAL_SERVER_ERROR,
            crate::types::err_body("UnknownError", &message, vec![("ref", json!(crate::types::error_ref()))]),
        )
        .into_response();
    }
    StatusCode::NO_CONTENT.into_response()
}

pub(crate) fn env_secrets_enabled(directory: &str) -> bool {
    // Explicit key in the served directory's config chain (written directly
    // to <directory>/opencode.json{,c} or an ancestor) wins.
    if let Some(v) = dir_config_raw(directory)
        .pointer("/experimental/env_secrets")
        .and_then(|v| v.as_bool())
    {
        return v;
    }
    // PATCH /api/experimental/config overlay for this process.
    if let Some(v) = *ENV_SECRETS_ENABLED.lock().unwrap_or_else(|e| e.into_inner()) {
        return v;
    }
    if let Ok(flags) = std::env::var("OPENCODE_FLAGS") {
        if flags.split(|c: char| c == ',' || c.is_whitespace()).any(|t| t == "env_secrets") {
            return true;
        }
    }
    // Global config file (pick_global_config_file also resolves the shim's
    // per-test global dir, where config_patch persisted the PATCHed value).
    let path = pick_global_config_file();
    if let Ok(text) = std::fs::read_to_string(&path) {
        let parsed = parse_jsonc_value(&text);
        if let Some(v) = parsed.pointer("/experimental/env_secrets").and_then(|v| v.as_bool()) {
            return v;
        }
    }
    false
}
