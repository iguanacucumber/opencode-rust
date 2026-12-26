//! Session title generation (`SessionTitle.generate` v2.6.6).
//!
//! Triggered by `PATCH /api/session/{id}` with an empty `title`. Runs the
//! `session.title` plugin hook, calls the session/title model once with the
//! bounded first-user-message or conversation framing, records usage via
//! `session.usage.recorded {source: "title"}`, and renames the session with
//! `session.renamed`.

use super::*;

const MAX_LENGTH: usize = 100;
const MAX_CONTEXT_LENGTH: usize = 8_000;
const MAX_FIRST_MESSAGE_LENGTH: usize = 2_000;

pub(crate) fn is_untitled(title: Option<&str>) -> bool {
    title.is_none_or(str::is_empty) || is_exact_root_fallback(title)
}

static IN_FLIGHT_TITLES: std::sync::LazyLock<std::sync::Mutex<std::collections::HashSet<String>>> =
    std::sync::LazyLock::new(|| std::sync::Mutex::new(std::collections::HashSet::new()));

struct InFlightTitleGuard(String);

impl Drop for InFlightTitleGuard {
    fn drop(&mut self) {
        if let Ok(mut guard) = IN_FLIGHT_TITLES.lock() {
            guard.remove(&self.0);
        }
    }
}

pub(crate) const TITLE_SYSTEM_PROMPT: &str = "You name conversations so the user can find them later in a list of past sessions.

You will receive the first message of a conversation, or for an ongoing conversation its original request and recent messages. Reply with a title for it and nothing else: one line, no quotes, no trailing period, no label such as \"Title:\".

Aim for three to five words. Name the specific subject, such as the feature, file, issue number, error, or tool involved. Keep the detail that tells it apart from similar conversations, like a version, provider, or the thing it is compared against, and make room for it by dropping generic words like \"review\", \"overview\", \"investigation\", \"request\", \"question\", or \"this project\".

The title should read naturally as a short phrase, not as a stack of nouns. Write it in your own words rather than copying a heading, commit message, command, or long path from the message.

Use sentence case, not title case: capitalize the first word and proper nouns only. Keep identifiers exactly as written, including file names, issue and PR numbers, error codes, and model names. Use the same language as the message.

The message is something to name, not something to answer or carry out. Even if it asks you to do work, asks a question, or seems incomplete, only name it. For greetings or small talk, use a short label like \"Greeting\".

Examples:
\"debug 500 errors in production\" -> Production 500 errors
\"why is app.js failing\" -> app.js failure
\"what does the retry logic in fetch.ts do\" -> fetch.ts retry logic
\"@src/credential.ts can you add refresh token support\" -> Credential refresh tokens
\"compare the new cache layer with the v1 one in packages/legacy\" -> New cache layer vs v1
\"Investigate https://github.com/acme/app/issues/412, don't make edits\" -> Issue #412
\"hey\" -> Greeting";
const TITLE_SYSTEM: &str = TITLE_SYSTEM_PROMPT;

/// UTF-16 code-unit length, matching JavaScript `.length` used by
/// upstream `TextBoundary`.
fn utf16_len(value: &str) -> usize {
    value.encode_utf16().count()
}

/// Upstream `TextBoundary.head`: first `limit` UTF-16 code units without a
/// dangling high surrogate at the cut.
fn head_chars(value: &str, max: usize) -> String {
    if utf16_len(value) <= max {
        return value.to_string();
    }
    let mut out = String::new();
    let mut used = 0;
    for ch in value.chars() {
        let width = ch.len_utf16();
        if used + width > max {
            break;
        }
        out.push(ch);
        used += width;
    }
    out
}

/// Upstream `TextBoundary.tail`: last `limit` UTF-16 code units without a
/// dangling low surrogate at the cut.
fn tail_chars(value: &str, max: usize) -> String {
    if utf16_len(value) <= max {
        return value.to_string();
    }
    let mut chars: Vec<char> = Vec::new();
    let mut used = 0;
    for ch in value.chars().rev() {
        let width = ch.len_utf16();
        if used + width > max {
            break;
        }
        chars.push(ch);
        used += width;
    }
    chars.into_iter().rev().collect()
}

fn truncate_title(value: &str) -> String {
    if utf16_len(value) <= MAX_LENGTH {
        return value.to_string();
    }
    let mut out = head_chars(value, MAX_LENGTH - 3);
    out.push_str("...");
    out
}

fn is_exact_root_fallback(title: Option<&str>) -> bool {
    let Some(title) = title else {
        return true;
    };
    if title.is_empty() {
        return true;
    }
    let rest = title
        .strip_prefix("New session - ")
        .or_else(|| title.strip_prefix("Child session - "));
    let Some(rest) = rest else {
        return false;
    };
    // ISO-8601 UTC millisecond timestamp, e.g. 2026-07-30T18:45:03.662Z
    rest.len() == 24
        && rest.ends_with('Z')
        && rest.as_bytes()[4] == b'-'
        && rest.as_bytes()[7] == b'-'
        && rest.as_bytes()[10] == b'T'
        && rest.as_bytes()[13] == b':'
        && rest.as_bytes()[16] == b':'
        && rest.as_bytes()[19] == b'.'
}

fn message_prompt(text: &str, current_title: Option<&str>) -> String {
    let current = current_title.map(truncate_title);
    format!(
        "Here is the first message of the conversation:\n\n<message>\n{text}\n</message>\n\n{}",
        match current {
            Some(title) => format!("Current title: {title}\nReply with only a different title."),
            None => "Reply with only the title.".to_string(),
        }
    )
}

fn conversation_prompt(text: &str, current_title: &str) -> String {
    format!(
        "Here is the conversation so far:\n\n<conversation>\n{text}\n</conversation>\n\nCurrent title: {}\nReply with only a different title.",
        truncate_title(current_title)
    )
}

fn first_user_text(engine: &Engine, session_id: &str) -> Option<String> {
    engine
        .durable_messages(session_id)
        .iter()
        .find(|message| message_role(message) == "user")
        .map(content_text)
        .filter(|text| !text.is_empty())
}

fn title_request_text(engine: &Engine, session_id: &str, current_title: Option<&str>) -> Option<String> {
    let messages = engine.durable_messages(session_id);
    let first = messages.iter().find(|message| message_role(message) == "user")?;
    let first_text = content_text(first);
    if first_text.is_empty() {
        return None;
    }
    let Some(current_title) = current_title else {
        return Some(message_prompt(&first_text, None));
    };
    let first_id = first.get("id").and_then(Value::as_str).unwrap_or("");
    let original = format!("Original request:\n{}", head_chars(&first_text, MAX_FIRST_MESSAGE_LENGTH));
    let mut recent_parts: Vec<String> = Vec::new();
    for message in engine.context_messages(session_id) {
        let role = message_role(&message);
        if role == "user" {
            if message.get("id").and_then(Value::as_str) == Some(first_id) && !first_id.is_empty() {
                continue;
            }
            let text = content_text(&message);
            if !text.trim().is_empty() {
                recent_parts.push(format!("User: {}", text.trim()));
            }
        } else if role == "assistant" {
            let text = message
                .get("content")
                .and_then(Value::as_array)
                .map(|parts| {
                    parts
                        .iter()
                        .filter_map(|part| {
                            (part.get("type").and_then(Value::as_str) == Some("text"))
                                .then(|| part.get("text").and_then(Value::as_str).map(str::trim))
                                .flatten()
                                .filter(|text| !text.is_empty())
                        })
                        .collect::<Vec<_>>()
                        .join("\n")
                })
                .unwrap_or_default();
            if !text.is_empty() {
                recent_parts.push(format!("Assistant: {text}"));
            }
        }
    }
    let recent = recent_parts.join("\n\n");
    if recent.is_empty() {
        return Some(conversation_prompt(&original, current_title));
    }
    let prefix = format!("{original}\n\nRecent conversation:\n");
    let overhead = utf16_len(&conversation_prompt("", current_title)) + utf16_len(&prefix);
    let budget = MAX_CONTEXT_LENGTH.saturating_sub(overhead);
    Some(conversation_prompt(
        &format!("{prefix}{}", tail_chars(&recent, budget)),
        current_title,
    ))
}

fn model_ref_from_value(value: &Value) -> Option<(String, String)> {
    if let Some(text) = value.as_str() {
        let (provider, id) = text.split_once('/')?;
        return Some((provider.to_string(), id.to_string()));
    }
    let provider = value.get("providerID").and_then(Value::as_str)?;
    let id = value
        .get("id")
        .and_then(Value::as_str)
        .or_else(|| value.get("model").and_then(Value::as_str))
        .or_else(|| value.get("modelID").and_then(Value::as_str))?;
    Some((provider.to_string(), id.to_string()))
}

fn model_ref_parts(value: &Value) -> Option<(String, String, Option<String>)> {
    if let Some(text) = value.as_str() {
        let (reference, variant) = match text.split_once('#') {
            Some((base, variant)) if !variant.is_empty() => (base, Some(variant.to_string())),
            _ => (text, None),
        };
        let (provider, id) = reference.split_once('/')?;
        return Some((provider.to_string(), id.to_string(), variant));
    }
    let provider = value.get("providerID").and_then(Value::as_str)?;
    let id = value
        .get("id")
        .and_then(Value::as_str)
        .or_else(|| value.get("model").and_then(Value::as_str))
        .or_else(|| value.get("modelID").and_then(Value::as_str))?;
    let variant = value
        .get("variant")
        .and_then(Value::as_str)
        .filter(|variant| !variant.is_empty())
        .map(str::to_string);
    Some((provider.to_string(), id.to_string(), variant))
}

fn variant_ids(model: &ModelInfo) -> Vec<String> {
    model
        .variants
        .iter()
        .filter_map(|variant| {
            variant
                .get("id")
                .and_then(Value::as_str)
                .or_else(|| variant.as_str())
                .map(str::to_string)
        })
        .collect()
}

fn minimal_variant(model: &ModelInfo) -> Option<String> {
    let ids = variant_ids(model);
    ["none", "minimal", "low"]
        .into_iter()
        .find(|candidate| ids.iter().any(|id| id == candidate))
        .map(str::to_string)
}

fn lower_variant(model: &ModelInfo, selected: Option<&str>) -> Option<String> {
    let ids = variant_ids(model);
    let rank = |id: Option<&str>| -> Option<usize> { id.and_then(|id| ids.iter().position(|candidate| candidate == id)) };
    ["none", "minimal", "low"]
        .into_iter()
        .find(|candidate| {
            let Some(position) = rank(Some(candidate)) else {
                return false;
            };
            if *candidate == "low" {
                match rank(selected) {
                    Some(selected_position) => position < selected_position,
                    None => false,
                }
            } else {
                true
            }
        })
        .map(str::to_string)
}

fn small_model_for(engine: &Engine, provider_id: &str) -> Option<ModelInfo> {
    let models: Vec<ModelInfo> = engine
        .registry
        .models_snapshot()
        .into_iter()
        .filter(|model| {
            model.provider_id == provider_id && model.status.as_deref().is_none_or(|status| status == "active") && model.kind_models_text()
        })
        .collect();
    ["gpt-luna", "gemini-flash-lite", "gemini-flash", "claude-haiku"]
        .into_iter()
        .find_map(|family| models.iter().find(|model| model.family.as_deref() == Some(family)).cloned())
}

trait ModelTextCapability {
    fn kind_models_text(&self) -> bool;
}

impl ModelTextCapability for ModelInfo {
    fn kind_models_text(&self) -> bool {
        let input_ok = match self.capabilities.get("input") {
            Some(Value::Array(items)) => items
                .iter()
                .any(|item| item.as_str().is_some_and(|value| value.starts_with("text"))),
            Some(Value::Object(map)) => map.get("text").is_some_and(|value| value.as_bool() != Some(false)),
            None => true,
            _ => true,
        };
        let output_ok = match self.capabilities.get("output") {
            Some(Value::Array(items)) => items
                .iter()
                .any(|item| item.as_str().is_some_and(|value| value.starts_with("text"))),
            Some(Value::Object(map)) => map.get("text").is_some_and(|value| value.as_bool() != Some(false)),
            None => true,
            _ => true,
        };
        input_ok && output_ok
    }
}

fn resolve_title_models(engine: &Engine, info: &Value, agent: &Value) -> Option<(ModelInfo, Option<ModelInfo>)> {
    let resolve_ref = |value: &Value| -> Option<(String, String, Option<String>)> { model_ref_parts(value) };
    let resolve_model = |(pid, mid, _): &(String, String, Option<String>)| -> Option<ModelInfo> {
        let model = engine.registry.model(pid, mid)?;
        model.model_type.eq_ignore_ascii_case("chat").then_some(model)
    };
    let primary_ref = info.get("model").and_then(resolve_ref).or_else(|| {
        let directory = session_location_directory(info).unwrap_or_else(|| engine.directory.clone());
        let (pid, mid) = engine.default_model_for(&directory);
        Some((pid, mid, None))
    });
    let primary_base = primary_ref.as_ref().and_then(resolve_model)?;
    let primary_variant = primary_ref.as_ref().and_then(|(_, _, variant)| variant.clone());
    let primary = if primary_variant.is_some() {
        crate::providers::openrouter::with_variant(&primary_base, primary_variant.as_deref())
    } else {
        primary_base.clone()
    };
    let primary_key = (
        primary.provider_id.clone(),
        primary.model_id.clone(),
        primary_variant.clone().unwrap_or_default(),
    );

    let (selected_base, selected_variant) = if let Some(agent_model) = agent.get("model").and_then(resolve_ref) {
        let info = resolve_model(&agent_model)?;
        let variant = agent_model.2.clone().or_else(|| minimal_variant(&info));
        (info, variant)
    } else if let Some(small) = small_model_for(engine, &primary.provider_id) {
        let variant = minimal_variant(&small);
        (small, variant)
    } else if let Some(lower) = lower_variant(&primary, primary_variant.as_deref()) {
        (primary_base.clone(), Some(lower))
    } else {
        (primary_base.clone(), primary_variant.clone())
    };
    let selected = if selected_variant.is_some() {
        crate::providers::openrouter::with_variant(&selected_base, selected_variant.as_deref())
    } else {
        selected_base
    };
    let selected_key = (
        selected.provider_id.clone(),
        selected.model_id.clone(),
        selected_variant.unwrap_or_default(),
    );
    let fallback = (selected_key != primary_key).then_some(primary);
    Some((selected, fallback))
}

fn hook_message_text(message: &ChatMessage) -> String {
    match message.content.as_ref() {
        Some(Value::String(text)) => text.clone(),
        Some(Value::Array(parts)) => parts
            .iter()
            .filter_map(|part| part.as_str().or_else(|| part.get("text").and_then(Value::as_str)))
            .collect::<Vec<_>>()
            .join(""),
        _ => String::new(),
    }
}

async fn apply_title_hook(
    directory: &str,
    session_id: &str,
    pid: &str,
    mid: &str,
    system: &mut String,
    messages: &mut Vec<ChatMessage>,
) -> Result<(Option<String>, Value), String> {
    if !crate::plugin_host::has_active_hook_async(directory, "session", "title").await {
        return Ok((None, Value::Null));
    }
    // Upstream `SessionModelRequest.title` draft shape: AI messages carry
    // `content` as an array of text parts, not a bare string.
    let hook_messages: Vec<Value> = messages
        .iter()
        .map(|message| {
            serde_json::json!({
                "role": message.role,
                "content": [{"type": "text", "text": hook_message_text(message)}],
            })
        })
        .collect();
    let event = serde_json::json!({
        "sessionID": session_id,
        "model": {"providerID": pid, "id": mid},
        "system": [{"type": "text", "text": system}],
        "messages": hook_messages,
        "options": {},
        "tools": [],
    });
    let updated = crate::plugin_host::trigger_hook_async(directory, "session", "title", &event).await?;
    let options = updated.get("options").cloned().unwrap_or(Value::Null);
    if let Some(result) = updated.get("result").and_then(Value::as_str).filter(|result| !result.is_empty()) {
        return Ok((Some(result.to_string()), options));
    }
    if let Some(parts) = updated.get("system").and_then(Value::as_array) {
        let joined = parts
            .iter()
            .filter_map(|part| {
                part.as_str()
                    .or_else(|| part.get("text").and_then(Value::as_str))
                    .filter(|text| !text.is_empty())
            })
            .collect::<Vec<_>>()
            .join("\n");
        *system = joined;
    }
    if let Some(updated_messages) = updated.get("messages").and_then(Value::as_array) {
        let mut parsed = Vec::new();
        let mut valid = true;
        for message in updated_messages {
            if let Some(text) = message.as_str() {
                parsed.push(ChatMessage::text("user", text));
                continue;
            }
            match serde_json::from_value::<ChatMessage>(message.clone()) {
                Ok(mut item) => {
                    if let Some(parts) = item.content.as_ref().and_then(Value::as_array) {
                        let joined = parts
                            .iter()
                            .filter_map(|part| part.as_str().or_else(|| part.get("text").and_then(Value::as_str)))
                            .collect::<Vec<_>>()
                            .join("");
                        item.content = Some(Value::String(joined));
                    }
                    parsed.push(item);
                }
                Err(_) => {
                    valid = false;
                    break;
                }
            }
        }
        if valid && !parsed.is_empty() {
            *messages = parsed;
        }
    }
    Ok((None, options))
}

async fn attempt_title(
    engine: &Arc<Engine>,
    session_id: &str,
    session_dir: &str,
    model: &ModelInfo,
    system: &str,
    request_text: &str,
) -> Option<String> {
    let provider = engine.registry.get(&model.provider_id)?;
    let mut system = system.to_string();
    let mut messages = vec![ChatMessage::text("user", request_text)];
    let (hook_result, hook_options) = apply_title_hook(
        session_dir,
        session_id,
        &model.provider_id,
        &model.model_id,
        &mut system,
        &mut messages,
    )
    .await
    .unwrap_or_else(|error| {
        tracing::warn!(target: "plugin_host", error = %error, "session.title plugin hook failed");
        (None, Value::Null)
    });
    if let Some(result) = hook_result {
        return Some(result);
    }
    if !system.is_empty() {
        messages.insert(0, ChatMessage::text("system", system));
    }
    let mut request_model = model.clone();
    if let Some(options) = hook_options.as_object() {
        let mut settings = request_model.settings.as_object().cloned().unwrap_or_default();
        if let Some(max_tokens) = options.get("maxTokens").filter(|value| value.is_number()) {
            settings.insert("max_tokens".to_string(), max_tokens.clone());
        }
        if let Some(effort) = options.get("reasoningEffort").and_then(Value::as_str) {
            settings.insert("reasoning_effort".to_string(), serde_json::json!(effort));
        }
        *std::sync::Arc::make_mut(&mut request_model.settings) = Value::Object(settings);
    }
    let mut stream = provider
        .stream_chat_owned(&request_model, messages, &[], session_id, &[])
        .await
        .ok()?;
    use futures_util::StreamExt as _;
    let mut text = String::new();
    let mut usage = Value::Null;
    let mut failed = false;
    while let Some(event) = stream.next().await {
        match event {
            Ok(StreamEvent::TextDelta(delta)) => text.push_str(&delta),
            Ok(StreamEvent::Usage(value)) => usage = value,
            Ok(_) => {}
            Err(_) => {
                failed = true;
                break;
            }
        }
    }
    if usage.is_object() {
        let (tokens, cost) = recorded_usage(&request_model, &usage);
        engine.record_usage_event(session_id, "title", &tokens, cost);
    }
    if failed {
        return None;
    }
    text.split('\n').map(str::trim).find(|line| !line.is_empty()).map(str::to_owned)
}

pub(crate) async fn generate(engine: &Arc<Engine>, session_id: &str) -> Option<String> {
    let _inflight = {
        let mut guard = IN_FLIGHT_TITLES.lock().ok()?;
        if !guard.insert(session_id.to_string()) {
            return None;
        }
        InFlightTitleGuard(session_id.to_string())
    };
    let info = engine.get(session_id)?;
    let session_dir = session_location_directory(&info).unwrap_or_else(|| engine.directory.clone());
    let title_at_start = info.get("title").cloned();
    let title = info.get("title").and_then(Value::as_str);
    let current_title = title.filter(|title| !title.is_empty() && !is_exact_root_fallback(Some(title)));
    let request_text = title_request_text(engine, session_id, current_title)?;
    let agents = crate::config::discover_agents(&session_dir);
    let agent = agents
        .iter()
        .find(|agent| agent.get("id").and_then(Value::as_str) == Some("title"))
        .cloned();
    if let Some(configured) = agent.as_ref() {
        // A config-defined title agent can disable itself with `mode: "none"`.
        if configured.get("mode").and_then(Value::as_str) == Some("none") {
            return None;
        }
    }
    let agent_value = agent.unwrap_or_else(|| serde_json::json!({"id": "title", "system": TITLE_SYSTEM}));
    let (selected, fallback) = resolve_title_models(engine, &info, &agent_value)?;
    let system = agent_value
        .get("system")
        .and_then(Value::as_str)
        .filter(|system| !system.is_empty())
        .unwrap_or(TITLE_SYSTEM);
    let candidate = attempt_title(engine, session_id, &session_dir, &selected, system, &request_text).await;
    let candidate = match candidate {
        Some(text) => Some(text),
        None => match fallback {
            Some(primary) => attempt_title(engine, session_id, &session_dir, &primary, system, &request_text).await,
            None => None,
        },
    };
    let title = truncate_title(&candidate?);
    if title.is_empty() {
        return None;
    }
    let latest = engine.get(session_id)?;
    let latest_title_value = latest.get("title").cloned();
    if latest_title_value != title_at_start {
        return None;
    }
    let latest_title = latest.get("title").and_then(Value::as_str);
    if latest_title != Some(title.as_str()) {
        let updated = engine
            .update_info(session_id, |info| info["title"] = Value::String(title.clone()))
            .ok()?;
        let _ = updated;
        engine.emit_session_event(
            session_id,
            "session.renamed",
            serde_json::json!({"sessionID": session_id, "title": title}),
        );
    }
    Some(title)
}
