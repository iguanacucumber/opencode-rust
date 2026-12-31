use crate::types::{
    BoxStream, ChatMessage, ModelInfo, Provider, SpeechInput, StreamEvent, ToolDef, TranscriptionInput, TranscriptionOutput,
};
use anyhow::Context;
use serde_json::{Map, Value, json};
use std::collections::{BTreeMap, HashMap};
use std::future::Future;
use std::pin::Pin;
use std::sync::{Arc, RwLock};

/// OpenCode Go: <https://opencode.ai/inference/go>
/// Wire: `OpenAI`-compatible chat completions (translated by the Go console)
/// at `{base}/chat/completions`, where the default base is
/// `https://opencode.ai/inference/go/openai/v1`. Requests require
/// `Authorization: Bearer $OPENCODE_API_KEY`, a custom `User-Agent`,
/// `x-opencode-session`, and optionally `x-opencode-org-id`.
///
/// Individual models also have native Go endpoints (Anthropic Messages,
/// OpenAI Responses). [`native_path`] maps a model's
/// `nativeApi`/`api`/`package` hint to its native path, and
/// `stream_chat` dispatches on that hint: Anthropic-hinted models post
/// the translated Messages shape to `{root}/anthropic/v1/messages`,
/// Responses-hinted models post a minimal Responses body to
/// `{root}/openai/v1/responses`, and every other model keeps the
/// translated `chat/completions` path (see [`chat_path_for`]) unchanged.
const DEFAULT_BASE_URL: &str = "https://opencode.ai/inference/go/openai/v1";
const OPENAI_V1_SUFFIX: &str = "/openai/v1";

/// `anthropic-version` header value a native Anthropic Messages
/// request must send. The Go key still travels as
/// `Authorization: Bearer ...` (see `GoProvider::build_headers`), never
/// as Anthropic's `x-api-key`.
pub const ANTHROPIC_VERSION: &str = "2023-06-01";

/// Live chat path, relative to the configured `base_url`.
const CHAT_COMPLETIONS_PATH: &str = "/chat/completions";
/// Native paths, relative to [`inference_root`].
const ANTHROPIC_MESSAGES_PATH: &str = "/anthropic/v1/messages";
const OPENAI_RESPONSES_PATH: &str = "/openai/v1/responses";
const OPENAI_CHAT_PATH: &str = "/openai/v1/chat/completions";
/// Audio/embedding paths, relative to [`inference_root`].
#[allow(dead_code)]
const OPENAI_TRANSCRIPTIONS_PATH: &str = "/openai/v1/audio/transcriptions";
#[allow(dead_code)]
const OPENAI_SPEECH_PATH: &str = "/openai/v1/audio/speech";
#[allow(dead_code)]
const OPENAI_EMBEDDINGS_PATH: &str = "/openai/v1/embeddings";
/// SystemOne decisions path, relative to [`inference_root`].
#[allow(dead_code)]
const SYSTEMONE_DECISIONS_PATH: &str = "/systemone/v1/systemone";
/// Hosted GPT-Live sessions path, relative to the Zen inference root
/// (`https://opencode.ai/inference`) — see [`voice_live_sessions_url`].
const OPENAI_LIVE_SESSIONS_PATH: &str = "/openai/v1/live/sessions";
/// Hosted GPT-Live model started by [`GoProvider::voice_session`]. This
/// is the only voice model upstream lists for the `opencode` (hosted)
/// provider (engine `openai-live`, transport `webrtc`).
#[allow(dead_code)]
pub const VOICE_LIVE_MODEL: &str = "gpt-live-1";

/// Body keys owned by [`build_body`]; values for these in
/// `model.settings` never override the constructed request.
const RESERVED_BODY_KEYS: [&str; 5] = ["model", "messages", "stream", "stream_options", "tools"];
/// Provider-configuration keys that may live in `model.settings`
/// (see `catalog::fallback_models`) but are not `OpenAI` request
/// parameters, so they are never merged into the request body.
/// `api`/`package`/`nativeApi` are the native-endpoint hints read by
/// [`native_path`].
const PROVIDER_SETTING_KEYS: [&str; 8] = ["baseURL", "base_url", "apiKey", "api_key", "headers", "api", "package", "nativeApi"];

/// Derive the inference root from a configured `base_url` by stripping
/// a trailing `/openai/v1` suffix (after trimming trailing slashes).
/// For the default base this yields `https://opencode.ai/inference/go`,
/// so models/usage live at `{root}/v1/models` and `{root}/v1/usage`.
/// A base without the suffix is returned unchanged (trimmed).
#[must_use]
pub fn inference_root(base_url: &str) -> String {
    let trimmed = base_url.trim_end_matches('/');
    trimmed.strip_suffix(OPENAI_V1_SUFFIX).unwrap_or(trimmed).to_owned()
}

/// Native Go endpoint shape a model hint points at.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum NativeApi {
    Anthropic,
    Responses,
    Chat,
}

/// Classify one hint value (`nativeApi`/`api`/`package`). Matching is
/// case-insensitive and substring-based so package ids such as
/// `@opencode/ai/providers/openai/responses` classify correctly.
/// Returns `None` for empty or unrecognised hints so the next hint
/// source (or the chat default) applies.
fn classify_hint(hint: &str) -> Option<NativeApi> {
    let hint = hint.trim().trim_end_matches('/').to_ascii_lowercase();
    if hint.is_empty() {
        return None;
    }
    if hint.contains("anthropic") || hint.ends_with("/messages") {
        Some(NativeApi::Anthropic)
    } else if hint.contains("responses") {
        Some(NativeApi::Responses)
    } else if hint.contains("openai") || hint.contains("chat") {
        Some(NativeApi::Chat)
    } else {
        None
    }
}

/// String value of `key` in `model.settings`, matched
/// case-insensitively. Non-object settings and non-string values
/// yield `None`.
fn setting_hint<'a>(model: &'a ModelInfo, key: &str) -> Option<&'a str> {
    model
        .settings
        .as_object()?
        .iter()
        .find(|(existing, _)| existing.eq_ignore_ascii_case(key))?
        .1
        .as_str()
}

/// Resolve the native shape for `model`: the first recognised hint
/// wins, in priority order `settings.nativeApi`, `settings.api`,
/// `settings.package`, then the `ModelInfo::package` field (where the
/// catalog puts e.g. `@opencode/ai/providers/openai/responses`).
/// Anything else defaults to chat.
fn native_api_for(model: &ModelInfo) -> NativeApi {
    for key in ["nativeApi", "api", "package"] {
        if let Some(kind) = setting_hint(model, key).and_then(classify_hint) {
            return kind;
        }
    }
    model.package.as_deref().and_then(classify_hint).unwrap_or(NativeApi::Chat)
}

/// Path appended to the configured `base_url` for chat requests:
/// always [`CHAT_COMPLETIONS_PATH`], whatever native hint `model`
/// carries. This is the path `stream_chat` uses for chat-default
/// models; Anthropic/Responses-hinted models bypass it via
/// [`native_path`] instead (see [`native_url_for`]).
#[must_use]
pub fn chat_path_for(_model: &ModelInfo) -> String {
    CHAT_COMPLETIONS_PATH.to_owned()
}

/// Intended native endpoint path for `model`, relative to
/// [`inference_root`] of the configured base URL:
///
/// | hint | path |
/// | --- | --- |
/// | Anthropic (`anthropic`, `.../messages`) | `/anthropic/v1/messages` |
/// | Responses (`responses`, `openai/responses`, ...) | `/openai/v1/responses` |
/// | Chat / OpenAI-compatible / none / unknown | `/openai/v1/chat/completions` |
///
/// `stream_chat` dispatches on this path's hint: the Anthropic and
/// Responses paths are posted with the translated native bodies
/// ([`build_anthropic_body`], [`build_responses_body`]) and parsed
/// with the native SSE parsers below, while the Chat path keeps the
/// existing translated `chat/completions` request via
/// [`chat_path_for`] (a native caller must not reuse [`build_body`]
/// verbatim for Messages/Responses, must keep the
/// `Authorization: Bearer` Go key — never `x-api-key` — and for
/// Anthropic must add the `anthropic-version` header
/// ([`ANTHROPIC_VERSION`]; see `GoProvider::build_native_headers`),
/// which the wired paths do).
#[must_use]
pub fn native_path(model: &ModelInfo) -> String {
    match native_api_for(model) {
        NativeApi::Anthropic => ANTHROPIC_MESSAGES_PATH,
        NativeApi::Responses => OPENAI_RESPONSES_PATH,
        NativeApi::Chat => OPENAI_CHAT_PATH,
    }
    .to_owned()
}

/// Full native URL for `model`: [`inference_root`] of `base_url`
/// plus [`native_path`]. For the default base the Anthropic model
/// yields `https://opencode.ai/inference/go/anthropic/v1/messages`.
#[must_use]
pub fn native_url_for(base_url: &str, model: &ModelInfo) -> String {
    let root = inference_root(base_url);
    let path = native_path(model);
    format!("{root}{path}")
}

fn user_agent() -> String {
    format!("opencode-rust/{}", env!("CARGO_PKG_VERSION"))
}

/// Insert or replace a header, matching names case-insensitively so a
/// later entry wins instead of producing duplicate headers.
fn push_header(headers: &mut Vec<(String, String)>, name: &str, value: &str) {
    if let Some(slot) = headers.iter_mut().find(|(existing, _)| existing.eq_ignore_ascii_case(name)) {
        *slot = (name.to_owned(), value.to_owned());
    } else {
        headers.push((name.to_owned(), value.to_owned()));
    }
}

/// Pure: build the `chat/completions` request body for `model`.
///
/// Starts from extra `model.settings` entries (e.g. `temperature`,
/// `max_tokens`), skipping provider-configuration keys such as
/// `baseURL` and the reserved core keys, then writes the core fields
/// (`model`, `messages`, `stream`, `stream_options`, and `tools` when
/// non-empty) so settings can never override them. A non-object
/// `settings` value contributes no extras.
///
/// # Errors
/// Returns an error only if `messages` cannot be serialized, which
/// cannot happen for the plain [`ChatMessage`] data model.
fn chat_body_with_messages(
    model: &ModelInfo,
    tools: &[ToolDef],
    customs: &crate::providers::freeform::CustomTools,
    messages: Value,
) -> anyhow::Result<Value> {
    let mut body = Map::new();
    if let Some(settings) = model.settings.as_object() {
        for (key, value) in settings {
            let is_core = RESERVED_BODY_KEYS.contains(&key.as_str());
            let is_provider_config = PROVIDER_SETTING_KEYS.iter().any(|reserved| reserved.eq_ignore_ascii_case(key));
            if !is_core && !is_provider_config {
                body.insert(key.clone(), value.clone());
            }
        }
    }
    body.insert("model".to_owned(), Value::String(model.model_id.clone()));
    body.insert("messages".to_owned(), messages);
    body.insert("stream".to_owned(), Value::Bool(true));
    body.insert("stream_options".to_owned(), json!({ "include_usage": true }));
    if tools.is_empty() {
        body.remove("tools");
    } else {
        let tools = tools
            .iter()
            .map(|tool| crate::providers::freeform::chat_tool(tool, customs.get(&tool.name)))
            .collect();
        body.insert("tools".to_owned(), Value::Array(tools));
    }
    Ok(Value::Object(body))
}

pub fn build_body(model: &ModelInfo, messages: &[ChatMessage], tools: &[ToolDef]) -> anyhow::Result<Value> {
    let (folded_tools, folded) = crate::providers::tool_updates::fold_all(messages, tools);
    let customs = crate::providers::freeform::custom_tools(model, &folded_tools);
    let messages = crate::providers::openai_compatible_messages_value(&folded, &customs)?;
    chat_body_with_messages(model, &folded_tools, &customs, messages)
}

fn build_body_owned(model: &ModelInfo, messages: Vec<ChatMessage>, tools: &[ToolDef]) -> anyhow::Result<Value> {
    let (folded_tools, folded) = crate::providers::tool_updates::fold_all(&messages, tools);
    let customs = crate::providers::freeform::custom_tools(model, &folded_tools);
    let messages = crate::providers::openai_compatible_messages_value_owned(folded, &customs)?;
    chat_body_with_messages(model, &folded_tools, &customs, messages)
}

/// Plain-text rendering of a [`ChatMessage`] `content` value for the
/// native translations: a string as-is, an array of parts joined with
/// `\n` keeping only string parts and each part's `text` field
/// (non-text parts such as images are dropped — this helper is
/// text-only), `null` / missing as empty, and any other value as
/// compact JSON.
fn go_content_text(content: Option<&Value>) -> String {
    crate::providers::message_content_text(content)
}

/// Value of `key` in `model.settings`, matched case-insensitively.
fn setting_value<'a>(model: &'a ModelInfo, key: &str) -> Option<&'a Value> {
    model
        .settings
        .as_object()?
        .iter()
        .find(|(existing, _)| existing.eq_ignore_ascii_case(key))
        .map(|(_, value)| value)
}

fn is_provider_setting_key(key: &str) -> bool {
    PROVIDER_SETTING_KEYS.iter().any(|reserved| reserved.eq_ignore_ascii_case(key))
}

/// Normalise a `tool_calls` value to the list of individual call
/// objects: an array as-is, a single object wrapped in a one-element
/// list, `null` as empty. Any other shape is an error.
fn go_tool_call_values(tool_calls: &Value) -> anyhow::Result<&[Value]> {
    match tool_calls {
        Value::Array(calls) => Ok(calls.as_slice()),
        Value::Object(_) => Ok(std::slice::from_ref(tool_calls)),
        Value::Null => Ok(&[]),
        _ => anyhow::bail!("opencode-go: tool_calls must be a JSON array or object"),
    }
}

/// Extract `(id, name, arguments)` from one chat tool-call object for
/// the native translations. Both shapes seen in this codebase are
/// accepted: the chat-completions shape `session::to_chat` builds
/// (`{id, type: "function", function: {name, arguments}}`) and the
/// flat shape (`{call_id|id, name, arguments}`). `id` falls back from
/// `call_id` to `id`; `name` falls back from `function.name` to
/// `name`. Arguments are returned parsed: a string is JSON-parsed, a
/// missing/`null`/empty value becomes `{}`, and any other value
/// passes through as-is. A call with no usable id or name, or with
/// non-JSON string arguments, is an error rather than a silently
/// mispairing block.
fn go_tool_call_parts(call: &Value, kind: &str) -> anyhow::Result<(String, String, Value)> {
    let function = call.get("function");
    let id = call
        .get("call_id")
        .or_else(|| call.get("id"))
        .and_then(Value::as_str)
        .filter(|id| !id.is_empty())
        .ok_or_else(|| anyhow::anyhow!("opencode-go {kind}: tool_call missing call_id/id"))?
        .to_owned();
    let name = function
        .and_then(|function| function.get("name"))
        .or_else(|| call.get("name"))
        .and_then(Value::as_str)
        .filter(|name| !name.is_empty())
        .ok_or_else(|| anyhow::anyhow!("opencode-go {kind}: tool_call missing function name"))?
        .to_owned();
    let raw = function
        .and_then(|function| function.get("arguments"))
        .or_else(|| call.get("arguments"));
    let arguments = match raw {
        None | Some(Value::Null) => json!({}),
        Some(Value::String(args)) if args.is_empty() => json!({}),
        Some(Value::String(args)) => {
            serde_json::from_str::<Value>(args).with_context(|| format!("opencode-go {kind}: tool_call arguments are not valid JSON"))?
        }
        Some(other) => other.clone(),
    };
    let arguments = if arguments.is_null() { json!({}) } else { arguments };
    Ok((id, name, arguments))
}

fn anthropic_text_block(text: &str) -> Value {
    json!({ "type": "text", "text": text })
}

/// Anthropic content blocks for one non-system, non-tool message:
/// text parts from `content` (a string becomes one block; an array
/// contributes one block per string/`text` part), followed by one
/// `tool_use` block per `tool_calls` entry.
fn anthropic_content_blocks(message: &ChatMessage) -> anyhow::Result<Vec<Value>> {
    let mut blocks = Vec::new();
    match message.content.as_ref() {
        None | Some(Value::Null) => {}
        Some(Value::String(text)) => {
            if !text.is_empty() {
                blocks.push(anthropic_text_block(text));
            }
        }
        Some(Value::Array(parts)) => {
            for part in parts {
                let text = match part {
                    Value::String(text) => Some(text.as_str()),
                    other => other.get("text").and_then(Value::as_str),
                };
                if let Some(text) = text.filter(|text| !text.is_empty()) {
                    blocks.push(anthropic_text_block(text));
                }
            }
        }
        Some(other) => {
            let text = other.to_string();
            if !text.is_empty() {
                blocks.push(anthropic_text_block(&text));
            }
        }
    }
    if let Some(tool_calls) = &message.tool_calls {
        for call in go_tool_call_values(tool_calls)? {
            let (id, name, input) = go_tool_call_parts(call, "anthropic")?;
            blocks.push(json!({ "type": "tool_use", "id": id, "name": name, "input": input }));
        }
    }
    Ok(blocks)
}

/// `max_tokens` for a native Anthropic request: the first non-null
/// `max_tokens` / `max_output_tokens` / `max_completion_tokens`
/// setting, else the model's `limit.output`, else 4096 (the Messages
/// API requires the field).
fn anthropic_max_tokens(model: &ModelInfo) -> Value {
    for key in ["max_tokens", "max_output_tokens", "max_completion_tokens"] {
        if let Some(value) = setting_value(model, key).filter(|value| !value.is_null()) {
            return value.clone();
        }
    }
    if let Some(output) = model
        .limit
        .as_ref()
        .and_then(|limit| limit.get("output"))
        .filter(|value| !value.is_null())
    {
        return output.clone();
    }
    json!(4096)
}

/// Pure: build the native Anthropic Messages request body for `model`.
///
/// Mapping:
///
/// | source | Messages body |
/// | --- | --- |
/// | `system`/`developer` messages | top-level `system` string (joined with `\n\n`), excluded from `messages` |
/// | `tool`/`function` messages | `user` messages holding one `tool_result` block (`tool_use_id` from `tool_call_id`, required) |
/// | other messages | `user`/`assistant` messages of content blocks (see [`anthropic_content_blocks`]); a message with no derivable blocks gets one empty text block so the turn is preserved |
/// | `tools` | `{name, description, input_schema}` (omitted when empty) |
/// | `model` | `model: model.model_id`, `stream: true`, `max_tokens` per [`anthropic_max_tokens`] |
/// | extra `model.settings` | merged as in [`build_body`], minus managed keys (`model`/`messages`/`stream`/`stream_options`/`tools`/`system`/token-cap aliases) and provider-configuration keys |
///
/// # Errors
/// Returns an error for a `tool`-role message without a `tool_call_id`,
/// a `tool_calls` value that is neither an array nor an object, a tool
/// call without a usable id or function name, or tool-call arguments
/// that are not valid JSON.
pub fn build_anthropic_body(model: &ModelInfo, messages: &[ChatMessage], tools: &[ToolDef]) -> anyhow::Result<Value> {
    let (planned_tools, planned_messages) = crate::providers::tool_updates::plan_anthropic(model, messages, tools);
    let tools = planned_tools.as_slice();
    let mut system_parts: Vec<String> = Vec::new();
    let mut translated: Vec<Value> = Vec::new();
    let mut held_tool_updates: Vec<crate::providers::tool_updates::ToolChanges> = Vec::new();
    for message in &planned_messages {
        if let Some(changes) = crate::providers::tool_updates::parse_marker(message) {
            held_tool_updates.push(changes);
            continue;
        }
        if message.role.eq_ignore_ascii_case("system") || message.role.eq_ignore_ascii_case("developer") {
            let text = go_content_text(message.content.as_ref());
            if !text.is_empty() {
                system_parts.push(text);
            }
            continue;
        }
        if message.role.eq_ignore_ascii_case("tool") || message.role.eq_ignore_ascii_case("function") {
            let tool_use_id = message
                .tool_call_id
                .as_deref()
                .filter(|id| !id.is_empty())
                .ok_or_else(|| anyhow::anyhow!("opencode-go anthropic: tool message missing tool_call_id"))?;
            let mut block = json!({
                "type": "tool_result",
                "tool_use_id": tool_use_id,
                "content": go_content_text(message.content.as_ref()),
            });
            if crate::providers::content_is_tool_error(message.content.as_ref()) {
                block["is_error"] = json!(true);
            }
            translated.push(json!({
                "role": "user",
                "content": [block],
            }));
            continue;
        }
        let role = if message.role.eq_ignore_ascii_case("assistant") {
            "assistant"
        } else {
            "user"
        };
        let mut blocks = anthropic_content_blocks(message)?;
        if blocks.is_empty() {
            blocks.push(anthropic_text_block(&go_content_text(message.content.as_ref())));
        }
        if role == "assistant" {
            crate::providers::tool_updates::anthropic_release_held(&mut translated, &mut held_tool_updates)?;
        }
        translated.push(json!({ "role": role, "content": blocks }));
    }
    crate::providers::tool_updates::anthropic_release_held(&mut translated, &mut held_tool_updates)?;

    let mut body = Map::new();
    if let Some(settings) = model.settings.as_object() {
        for (key, value) in settings {
            let managed = [
                "model",
                "messages",
                "stream",
                "stream_options",
                "tools",
                "system",
                "max_tokens",
                "max_output_tokens",
                "max_completion_tokens",
            ]
            .iter()
            .any(|managed| managed.eq_ignore_ascii_case(key));
            if !managed && !is_provider_setting_key(key) && !crate::providers::is_anthropic_reasoning_setting_key(key) {
                body.insert(key.clone(), value.clone());
            }
        }
    }
    body.insert("model".to_owned(), Value::String(model.model_id.clone()));
    if !system_parts.is_empty() {
        body.insert("system".to_owned(), Value::String(system_parts.join("\n\n")));
    }
    body.insert("messages".to_owned(), Value::Array(translated));
    body.insert("stream".to_owned(), Value::Bool(true));
    body.insert("max_tokens".to_owned(), anthropic_max_tokens(model));
    if tools.is_empty() {
        body.remove("tools");
    } else {
        let tools = tools
            .iter()
            .map(|tool| json!({ "name": tool.name, "description": tool.description, "input_schema": tool.parameters }))
            .collect();
        body.insert("tools".to_owned(), Value::Array(tools));
    }
    crate::providers::apply_anthropic_reasoning_settings(model, &mut body);
    crate::providers::apply_anthropic_thinking_default(model, &mut body);
    Ok(Value::Object(body))
}

/// One Responses message input item: `{type: "message", role, content:
/// [{type: "input_text", text}]}`.
fn responses_message_item(role: &str, text: &str) -> Value {
    json!({
        "type": "message",
        "role": role,
        "content": [{ "type": "input_text", "text": text }],
    })
}

/// Pure: build a minimal native OpenAI Responses request body for
/// `model`.
///
/// Mapping:
///
/// | source | Responses body |
/// | --- | --- |
/// | plain messages | `input` message items ([`responses_message_item`]) in order, roles preserved (system stays an input item) |
/// | `tool`/`function` messages | `{type: "function_call_output", call_id, output}` items (`call_id` from `tool_call_id`, required) |
/// | `tool_calls` | one `{type: "function_call", call_id, name, arguments}` item per call, after the message item; an empty-text message with calls emits no message item |
/// | `tools` | flat `{type: "function", name, description, parameters}` (omitted when empty) |
/// | `model` | `model: model.model_id`, `stream: true`; the first non-null `max_output_tokens`/`max_tokens`/`max_completion_tokens` setting becomes `max_output_tokens` |
/// | extra `model.settings` | merged as in [`build_body`], minus managed keys (`model`/`input`/`instructions`/`stream`/`tools`/`store`/`previous_response_id`/chat-only keys/token-cap aliases) and provider-configuration keys |
///
/// # Errors
/// Same tool-call/tool-message errors as [`build_anthropic_body`].
pub fn build_responses_body(model: &ModelInfo, messages: &[ChatMessage], tools: &[ToolDef]) -> anyhow::Result<Value> {
    let (planned_tools, planned_messages) = crate::providers::tool_updates::plan_responses(model, messages, tools);
    let declares_in_place = crate::providers::tool_updates::responses_declares_in_place(model);
    let all_tools = crate::providers::tool_updates::tools_with_markers(&planned_tools, &planned_messages);
    let customs = crate::providers::freeform::custom_tools(model, &all_tools);
    let mut custom_call_ids: std::collections::HashSet<String> = std::collections::HashSet::new();
    let mut input: Vec<Value> = Vec::new();
    let declared_in_place = declares_in_place && !planned_tools.is_empty();
    if declared_in_place {
        input.push(crate::providers::tool_updates::responses_additional_tools(
            planned_tools
                .iter()
                .map(|tool| crate::providers::freeform::responses_tool(tool, customs.get(&tool.name)))
                .collect(),
        ));
    }
    let mut tool_update_state = crate::providers::tool_updates::ResponsesToolUpdates::new(declared_in_place);
    for message in &planned_messages {
        if let Some(changes) = crate::providers::tool_updates::parse_marker(message) {
            input.extend(tool_update_state.lower(&changes, |tool| {
                crate::providers::freeform::responses_tool(tool, customs.get(&tool.name))
            }));
            continue;
        }
        if message.role.eq_ignore_ascii_case("tool") || message.role.eq_ignore_ascii_case("function") {
            let call_id = message
                .tool_call_id
                .as_deref()
                .filter(|id| !id.is_empty())
                .ok_or_else(|| anyhow::anyhow!("opencode-go responses: tool message missing tool_call_id"))?;
            let custom_output = message.name.as_deref().is_some_and(|name| customs.contains_key(name)) || custom_call_ids.contains(call_id);
            input.push(json!({
                "type": if custom_output { "custom_tool_call_output" } else { "function_call_output" },
                "call_id": call_id,
                "output": go_content_text(message.content.as_ref()),
            }));
            continue;
        }
        let calls = match &message.tool_calls {
            Some(tool_calls) => go_tool_call_values(tool_calls)?,
            None => &[],
        };
        let text = go_content_text(message.content.as_ref());
        if !text.is_empty() {
            input.push(responses_message_item(&message.role, &text));
        }
        let mut emitted_call = false;
        for call in calls {
            let (id, name, arguments) = go_tool_call_parts(call, "responses")?;
            if let Some(custom) = customs.get(&name) {
                custom_call_ids.insert(id.clone());
                input.push(json!({
                    "type": "custom_tool_call",
                    "call_id": id,
                    "name": name,
                    "input": crate::providers::freeform::raw_input(custom, &arguments),
                    "status": "completed",
                }));
            } else {
                let arguments = serde_json::to_string(&arguments).context("serialize tool call arguments for opencode-go responses")?;
                input.push(json!({
                    "type": "function_call",
                    "call_id": id,
                    "name": name,
                    "arguments": arguments,
                }));
            }
            emitted_call = true;
        }
        if text.is_empty() && !emitted_call {
            input.push(responses_message_item(&message.role, &text));
        }
    }

    let mut body = Map::new();
    if let Some(settings) = model.settings.as_object() {
        for (key, value) in settings {
            let managed = [
                "model",
                "input",
                "instructions",
                "stream",
                "tools",
                "store",
                "previous_response_id",
                "messages",
                "stream_options",
                "max_output_tokens",
                "max_tokens",
                "max_completion_tokens",
            ]
            .iter()
            .any(|managed| managed.eq_ignore_ascii_case(key));
            if !managed && !is_provider_setting_key(key) {
                body.insert(key.clone(), value.clone());
            }
        }
    }
    body.insert("model".to_owned(), Value::String(model.model_id.clone()));
    body.insert("input".to_owned(), Value::Array(input));
    body.insert("stream".to_owned(), Value::Bool(true));
    for key in ["max_output_tokens", "max_tokens", "max_completion_tokens"] {
        if let Some(value) = setting_value(model, key).filter(|value| !value.is_null()) {
            body.insert("max_output_tokens".to_owned(), value.clone());
            break;
        }
    }
    if !declares_in_place && !planned_tools.is_empty() {
        let tools = planned_tools
            .iter()
            .map(|tool| crate::providers::freeform::responses_tool(tool, customs.get(&tool.name)))
            .collect();
        body.insert("tools".to_owned(), Value::Array(tools));
    }
    Ok(Value::Object(body))
}

/// Pure: headers that need no provider credentials — `User-Agent`,
/// `x-opencode-session`, plus any `model.headers`.
/// `model.headers` entries override defaults (including `Authorization` and
/// `Content-Type`), except `x-opencode-session` which stays session-derived;
/// a `User-Agent` entry replaces the default one.
#[must_use]
pub fn build_headers(model: &ModelInfo, session_id: &str) -> Vec<(String, String)> {
    let mut headers = Vec::new();
    push_header(&mut headers, "User-Agent", &user_agent());
    push_header(&mut headers, "x-opencode-session", session_id);
    for (name, value) in model.headers.iter() {
        if name.eq_ignore_ascii_case("x-opencode-session") {
            continue;
        }
        push_header(&mut headers, name, value);
    }
    headers
}

fn model_header<'a>(model: &'a ModelInfo, name: &str) -> Option<&'a str> {
    model
        .headers
        .iter()
        .find(|(key, _)| key.eq_ignore_ascii_case(name))
        .map(|(_, value)| value.as_str())
}

/// Apply headers without panicking on invalid names/values (reqwest's
/// `header` panics on those). Invalid entries — which can only come
/// from model config or a session id — are dropped.
fn apply_headers(mut request: reqwest::RequestBuilder, headers: &[(String, String)]) -> reqwest::RequestBuilder {
    for (name, value) in headers {
        if let (Ok(name), Ok(value)) = (
            reqwest::header::HeaderName::from_bytes(name.as_bytes()),
            reqwest::header::HeaderValue::from_str(value),
        ) {
            request = request.header(name, value);
        }
    }
    request
}

/// Truncate an upstream error body for diagnostics, on a char
/// boundary, so errors stay bounded.
fn truncate_body(text: &str, max_chars: usize) -> String {
    if text.chars().count() <= max_chars {
        return text.to_owned();
    }
    let mut truncated: String = text.chars().take(max_chars).collect();
    truncated.push('…');
    truncated
}

/// `Content-Type` for an audio file name, by extension (matched
/// case-insensitively). Unknown or missing extensions fall back to
/// `application/octet-stream`.
#[allow(dead_code)]
fn audio_content_type(file_name: &str) -> &'static str {
    let extension = file_name.rsplit_once('.').map_or("", |(_, extension)| extension);
    match extension.to_ascii_lowercase().as_str() {
        "wav" => "audio/wav",
        "mp3" => "audio/mpeg",
        "m4a" => "audio/mp4",
        "ogg" | "oga" | "opus" => "audio/ogg",
        "flac" => "audio/flac",
        "webm" => "audio/webm",
        "aac" => "audio/aac",
        _ => "application/octet-stream",
    }
}

/// Final path segment of `audio_path` (either separator counts), or
/// `"audio"` when the path has no non-empty segment.
#[allow(dead_code)]
fn audio_file_name(audio_path: &str) -> String {
    audio_path
        .rsplit(|c| c == '/' || c == '\\')
        .find(|segment| !segment.is_empty())
        .unwrap_or("audio")
        .to_owned()
}

/// File name safe for a multipart `filename="..."` parameter: quotes,
/// backslashes and CR/LF characters, which could break out of the
/// quoted parameter or inject headers, become `_`.
#[allow(dead_code)]
fn multipart_file_name(file_name: &str) -> String {
    file_name
        .chars()
        .map(|c| if matches!(c, '"' | '\\' | '\r' | '\n') { '_' } else { c })
        .collect()
}

/// Shared transcription multipart body: file part (`audio.<ext>`), then the
/// ordered form fields (model, language/prompt, timestamp options).
#[must_use]
pub(crate) fn build_transcription_multipart_fields(
    file_name: &str,
    mime: &str,
    audio: &[u8],
    fields: &[(String, String)],
    boundary: &str,
) -> Vec<u8> {
    let file_name = multipart_file_name(file_name);
    let content_type = if mime.trim().is_empty() {
        audio_content_type(&file_name)
    } else {
        mime
    };
    let mut body = Vec::new();
    body.extend_from_slice(format!("--{boundary}\r\n").as_bytes());
    body.extend_from_slice(format!("Content-Disposition: form-data; name=\"file\"; filename=\"{file_name}\"\r\n").as_bytes());
    body.extend_from_slice(format!("Content-Type: {content_type}\r\n\r\n").as_bytes());
    body.extend_from_slice(audio);
    body.extend_from_slice(b"\r\n");
    for (name, value) in fields {
        body.extend_from_slice(format!("--{boundary}\r\n").as_bytes());
        body.extend_from_slice(format!("Content-Disposition: form-data; name=\"{name}\"\r\n\r\n").as_bytes());
        body.extend_from_slice(value.as_bytes());
        body.extend_from_slice(b"\r\n");
    }
    body.extend_from_slice(format!("--{boundary}--\r\n").as_bytes());
    body
}

/// Pure: hand-built `multipart/form-data` body for a transcription
/// request — a `file` part carrying `audio` under `file_name`
/// (sanitised via [`multipart_file_name`]), then a `model` part.
/// Built manually because the `reqwest` `multipart` feature is not
/// enabled (see `Cargo.toml`: default-features off, json/stream/
/// rustls only).
#[must_use]
#[allow(dead_code)]
pub fn build_transcription_multipart(model: &str, file_name: &str, audio: &[u8], boundary: &str) -> Vec<u8> {
    build_transcription_multipart_fields(file_name, "", audio, &[("model".to_string(), model.to_string())], boundary)
}

/// Boundary for a hand-built multipart body: process id, wall-clock
/// nanoseconds and a per-process counter keep successive bodies (and
/// other processes) from colliding with the file contents.
#[allow(dead_code)]
pub(crate) fn transcription_boundary() -> String {
    multipart_boundary()
}

fn multipart_boundary() -> String {
    static COUNTER: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let sequence = COUNTER.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |duration| duration.as_nanos());
    format!("----opencode-go-{}-{nanos}-{sequence}", std::process::id())
}

/// Pure: build the SystemOne decisions request body — `model`,
/// `state` and `questions`, verbatim.
#[must_use]
#[allow(dead_code)]
pub fn build_systemone_body(model: &str, state: &str, questions: &Value) -> Value {
    json!({ "model": model, "state": state, "questions": questions })
}

/// Full hosted GPT-Live sessions URL for a configured `base_url`:
/// [`inference_root`] with a trailing `/go` stripped, plus
/// [`OPENAI_LIVE_SESSIONS_PATH`]. Upstream starts hosted GPT-Live on
/// the Zen inference host (`https://opencode.ai/inference/openai/v1/live/sessions`),
/// not under the Go inference root, so the default Go base
/// (`https://opencode.ai/inference/go/openai/v1`) maps there too; a Zen
/// base and a bare fake-server base (`http://127.0.0.1:{port}/openai/v1`
/// in tests) pass through the same derivation unchanged.
#[must_use]
pub fn voice_live_sessions_url(base_url: &str) -> String {
    let root = inference_root(base_url);
    let root = root.strip_suffix("/go").unwrap_or(&root);
    format!("{root}{OPENAI_LIVE_SESSIONS_PATH}")
}

/// Pure: build the hosted GPT-Live session request body for one SDP
/// offer — `{session, transport}`, where `session` is the caller's
/// session object (a non-object or missing value starts from `{}`)
/// with `model` forced in, following upstream's
/// `{...session, model}` construction, and `transport` is
/// `{type: "webrtc", sdp}`.
#[must_use]
pub fn build_voice_session_body(model: &str, session: Option<&Value>, sdp: &str) -> Value {
    let mut session_obj = match session {
        Some(Value::Object(map)) => map.clone(),
        _ => Map::new(),
    };
    session_obj.insert("model".to_owned(), Value::String(model.to_owned()));
    json!({
        "session": Value::Object(session_obj),
        "transport": { "type": "webrtc", "sdp": sdp },
    })
}

pub struct GoProvider {
    pub client: reqwest::Client,
    pub api_key: Option<String>,
    pub base_url: String,
    pub org_id: Option<String>,
    pub retry: crate::providers::RetryPolicy,
    /// Instance-local override set by [`GoProvider::set_integration_credential`].
    integration_credential: Arc<RwLock<Option<String>>>,
    /// Whether this provider consults the process-wide active credential map
    /// populated by `Registry::apply_active_credentials`. On for production
    /// construction (`from_env`), off for direct test `new` constructors so
    /// tests with explicit keys stay isolated unless they opt in.
    registry_credentials: bool,
}

#[allow(dead_code)]
impl GoProvider {
    pub fn from_env() -> Self {
        Self {
            client: crate::http_client(),
            api_key: std::env::var("OPENCODE_API_KEY")
                .ok()
                .filter(|s| !s.is_empty())
                .or_else(|| std::env::var("OPENCODE_GO_API_KEY").ok()),
            base_url: std::env::var("OPENCODE_GO_BASE_URL").unwrap_or_else(|_| DEFAULT_BASE_URL.into()),
            org_id: std::env::var("OPENCODE_ORG_ID").ok(),
            retry: crate::providers::RetryPolicy::from_env(),
            integration_credential: Arc::new(RwLock::new(None)),
            registry_credentials: true,
        }
    }

    pub fn new(api_key: Option<String>, base_url: impl Into<String>) -> Self {
        Self {
            client: crate::http_client(),
            api_key,
            base_url: base_url.into(),
            org_id: None,
            retry: crate::providers::RetryPolicy::from_env(),
            integration_credential: Arc::new(RwLock::new(None)),
            registry_credentials: false,
        }
    }

    /// Opt this provider into process-wide DB-derived active credentials
    /// (integration `opencode`, with `opencode-go` accepted as an alias).
    #[must_use]
    pub fn with_registry_credentials(mut self) -> Self {
        self.registry_credentials = true;
        self
    }

    /// Set or clear an instance-local credential override (active stored key
    /// for the Go integration). `None` clears the override so the provider
    /// falls back to registry credentials / configured key.
    pub fn set_integration_credential(&self, key: Option<String>) {
        let mut guard = self.integration_credential.write().unwrap_or_else(|poisoned| poisoned.into_inner());
        *guard = key.filter(|key| !key.is_empty());
    }

    /// Request-time API key: instance override, then active `opencode`
    /// credential (upstream integration id), then the `opencode-go` alias,
    /// then configured/env key (`OPENCODE_API_KEY` / `OPENCODE_GO_API_KEY`).
    #[must_use]
    pub fn resolved_api_key(&self) -> Option<String> {
        if let Some(key) = self
            .integration_credential
            .read()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .clone()
            .filter(|key| !key.is_empty())
        {
            return Some(key);
        }
        if self.registry_credentials {
            if let Some(key) = crate::providers::integration_credential_key("opencode") {
                return Some(key);
            }
            if let Some(key) = crate::providers::integration_credential_key("opencode-go") {
                return Some(key);
            }
        }
        self.api_key.as_deref().filter(|key| !key.is_empty()).map(ToOwned::to_owned)
    }

    /// Replace the provider's retry budget (builder form; used by tests to
    /// keep retries immediate).
    #[must_use]
    pub fn with_retry_policy(mut self, retry: crate::providers::RetryPolicy) -> Self {
        self.retry = retry;
        self
    }

    /// Headers for a chat request: `Authorization` (when a key is
    /// configured), the module-level `build_headers` result for
    /// `model`/`session_id`, `trace_headers` (inbound trace-context
    /// pairs, winning over any `model.headers` entry of the same
    /// case-insensitive name via `push_header`), and
    /// `x-opencode-org-id` (when configured, winning over any
    /// per-model value). Pure in `self`/`model`/`session_id`/
    /// `trace_headers`. The free module-level `build_headers` stays
    /// trace-agnostic.
    #[must_use]
    pub fn build_headers(&self, model: &ModelInfo, session_id: &str, trace_headers: &[(String, String)]) -> Vec<(String, String)> {
        let mut headers = Vec::new();
        if model_header(model, "Authorization").is_none()
            && let Some(key) = self.resolved_api_key()
        {
            push_header(&mut headers, "Authorization", &format!("Bearer {key}"));
        }
        for (name, value) in crate::providers::go::build_headers(model, session_id) {
            push_header(&mut headers, &name, &value);
        }
        for (name, value) in trace_headers {
            push_header(&mut headers, name, value);
        }
        if let Some(org_id) = self.org_id.as_deref().filter(|org| !org.is_empty()) {
            push_header(&mut headers, "x-opencode-org-id", org_id);
        }
        headers
    }

    /// Headers for a native-endpoint request (see [`native_path`]):
    /// [`GoProvider::build_headers`] — keeping the
    /// `Authorization: Bearer` Go key, never `x-api-key` — plus
    /// `anthropic-version: 2023-06-01` for Anthropic-shaped models.
    /// Used by the Anthropic branch of `stream_chat`; the chat and
    /// Responses branches use [`GoProvider::build_headers`] directly.
    #[must_use]
    pub fn build_native_headers(&self, model: &ModelInfo, session_id: &str, trace_headers: &[(String, String)]) -> Vec<(String, String)> {
        let mut headers = self.build_headers(model, session_id, trace_headers);
        if native_api_for(model) == NativeApi::Anthropic && model_header(model, "anthropic-version").is_none() {
            push_header(&mut headers, "anthropic-version", ANTHROPIC_VERSION);
        }
        headers
    }

    /// Credential headers shared by the non-chat GET requests.
    fn request_headers(&self) -> Vec<(String, String)> {
        let mut headers = Vec::new();
        if let Some(key) = self.resolved_api_key() {
            push_header(&mut headers, "Authorization", &format!("Bearer {key}"));
        }
        push_header(&mut headers, "User-Agent", &user_agent());
        if let Some(org_id) = self.org_id.as_deref().filter(|org| !org.is_empty()) {
            push_header(&mut headers, "x-opencode-org-id", org_id);
        }
        headers
    }

    /// `GET {inference}/v1/models`, where `{inference}` is
    /// [`inference_root`] of the configured `base_url`.
    ///
    /// # Errors
    /// Fails if no API key is configured, the request fails, the
    /// status is not successful, or the body is not valid JSON.
    /// Errors never contain the API key.
    pub async fn fetch_models(&self) -> anyhow::Result<Value> {
        self.fetch_json("models", "fetch models").await
    }

    /// `GET {inference}/v1/usage`, where `{inference}` is
    /// [`inference_root`] of the configured `base_url`.
    ///
    /// # Errors
    /// Fails if no API key is configured, the request fails, the
    /// status is not successful, or the body is not valid JSON.
    /// Errors never contain the API key.
    pub async fn fetch_usage(&self) -> anyhow::Result<Value> {
        self.fetch_json("usage", "fetch usage").await
    }

    async fn fetch_json(&self, segment: &str, operation: &str) -> anyhow::Result<Value> {
        // Only the env-var *name* appears in errors, never the key.
        if self.resolved_api_key().is_none() {
            anyhow::bail!("OPENCODE_API_KEY not set");
        }
        let url = format!("{}/v1/{segment}", inference_root(&self.base_url));
        let response = crate::providers::with_retry(&self.retry, || apply_headers(self.client.get(&url), &self.request_headers()).send())
            .await
            .with_context(|| format!("opencode-go {operation} request failed"))?;
        let status = response.status();
        if !status.is_success() {
            let text = truncate_body(&response.text().await.unwrap_or_default(), 512);
            if text.is_empty() {
                anyhow::bail!("opencode-go {operation} failed with status {status}");
            }
            anyhow::bail!("opencode-go {operation} failed with status {status}: {text}");
        }
        response
            .json()
            .await
            .with_context(|| format!("opencode-go {operation} response was not valid JSON"))
    }

    fn ensure_api_key(&self) -> anyhow::Result<()> {
        // Only the env-var *name* appears in errors, never the key.
        if self.resolved_api_key().is_none() {
            anyhow::bail!("OPENCODE_API_KEY not set");
        }
        Ok(())
    }

    /// Send a request built by `build` and return the response on success;
    /// on a non-success status, fail with the status and a truncated body.
    /// Transient failures (408/429/5xx, transport errors) are retried under
    /// [`GoProvider::retry`]. Errors never contain the API key.
    async fn checked_response<F>(&self, mut build: F, operation: &str) -> anyhow::Result<reqwest::Response>
    where
        F: FnMut() -> reqwest::RequestBuilder,
    {
        let response = crate::providers::with_retry(&self.retry, || build().send())
            .await
            .with_context(|| format!("opencode-go {operation} request failed"))?;
        let status = response.status();
        if !status.is_success() {
            let text = truncate_body(&response.text().await.unwrap_or_default(), 512);
            if text.is_empty() {
                anyhow::bail!("opencode-go {operation} failed with status {status}");
            }
            anyhow::bail!("opencode-go {operation} failed with status {status}: {text}");
        }
        Ok(response)
    }

    /// `POST {root}/openai/v1/audio/transcriptions`, where `{root}` is
    /// [`inference_root`] of the configured `base_url`. The body is
    /// hand-built `multipart/form-data` (see
    /// [`build_transcription_multipart`]): the audio file at
    /// `audio_path` as the `file` part, `model` as the `model` field.
    ///
    /// # Errors
    /// Fails if no API key is configured, `audio_path` cannot be read,
    /// the request fails, the status is not successful, or the body is
    /// not valid JSON. Errors never contain the API key.
    pub async fn transcribe(&self, model: &str, audio_path: &str) -> anyhow::Result<Value> {
        self.ensure_api_key()?;
        let audio = tokio::fs::read(audio_path)
            .await
            .with_context(|| format!("opencode-go transcribe: failed to read audio file {audio_path}"))?;
        let boundary = multipart_boundary();
        let body = build_transcription_multipart(model, &audio_file_name(audio_path), &audio, &boundary);
        let mut headers = self.request_headers();
        push_header(&mut headers, "Content-Type", &format!("multipart/form-data; boundary={boundary}"));
        let url = format!("{}{}", inference_root(&self.base_url), OPENAI_TRANSCRIPTIONS_PATH);
        let response = self
            .checked_response(|| apply_headers(self.client.post(&url), &headers).body(body.clone()), "transcribe")
            .await?;
        response.json().await.context("opencode-go transcribe response was not valid JSON")
    }

    /// `POST {root}/openai/v1/embeddings`, where `{root}` is
    /// [`inference_root`] of the configured `base_url`, with a JSON
    /// body of `model` and the `input` strings. The decoded embedding
    /// response (whose `data[].embedding` vectors callers read) is
    /// returned verbatim.
    ///
    /// # Errors
    /// Fails if no API key is configured, the request fails, the
    /// status is not successful, or the body is not valid JSON.
    /// Errors never contain the API key.
    pub async fn embed(&self, model: &str, input: &[String]) -> anyhow::Result<Value> {
        self.ensure_api_key()?;
        let url = format!("{}{}", inference_root(&self.base_url), OPENAI_EMBEDDINGS_PATH);
        let body = json!({ "model": model, "input": input });
        let response = self
            .checked_response(
                || apply_headers(self.client.post(&url), &self.request_headers()).json(&body),
                "embed",
            )
            .await?;
        response.json().await.context("opencode-go embed response was not valid JSON")
    }

    /// `POST {root}/openai/v1/audio/speech`, where `{root}` is
    /// [`inference_root`] of the configured `base_url`, with a JSON
    /// body of `model`, `input` text and `voice`. Returns the raw
    /// audio bytes (the server-chosen format; no `response_format`
    /// is requested).
    ///
    /// # Errors
    /// Fails if no API key is configured, the request fails, the
    /// status is not successful, or the response body cannot be read.
    /// Errors never contain the API key.
    pub async fn speech(&self, model: &str, input: &str, voice: &str) -> anyhow::Result<Vec<u8>> {
        self.ensure_api_key()?;
        let url = format!("{}{}", inference_root(&self.base_url), OPENAI_SPEECH_PATH);
        let body = json!({ "model": model, "input": input, "voice": voice });
        let response = self
            .checked_response(
                || apply_headers(self.client.post(&url), &self.request_headers()).json(&body),
                "speech",
            )
            .await?;
        let bytes = response.bytes().await.context("opencode-go speech response body read failed")?;
        Ok(bytes.to_vec())
    }

    /// Transcription with the full request options (language, prompt,
    /// timestamp granularity); returns the normalized provider result.
    pub async fn transcribe_input(&self, model: &str, input: &TranscriptionInput) -> anyhow::Result<TranscriptionOutput> {
        self.ensure_api_key()?;
        let (content_type, body) = crate::providers::transcription_form_payload(model, input)?;
        let mut headers = self.request_headers();
        push_header(&mut headers, "Content-Type", &content_type);
        let url = format!("{}{}", inference_root(&self.base_url), OPENAI_TRANSCRIPTIONS_PATH);
        let response = self
            .checked_response(|| apply_headers(self.client.post(&url), &headers).body(body.clone()), "transcribe")
            .await?;
        let value: Value = response
            .json()
            .await
            .context("opencode-go transcribe response was not valid JSON")?;
        crate::providers::parse_transcription_output(&value).map_err(|message| anyhow::anyhow!(message))
    }

    /// Speech synthesis with the full request options; returns raw audio bytes.
    pub async fn speech_input(&self, model: &str, input: &SpeechInput) -> anyhow::Result<Vec<u8>> {
        self.ensure_api_key()?;
        let mut body = Map::new();
        body.insert("model".to_owned(), Value::String(model.to_owned()));
        body.insert("input".to_owned(), Value::String(input.text.clone()));
        if let Some(voice) = input.voice.as_deref().filter(|value| !value.is_empty()) {
            body.insert("voice".to_owned(), Value::String(voice.to_owned()));
        }
        if let Some(format) = input.format.as_deref().filter(|value| !value.is_empty()) {
            body.insert("response_format".to_owned(), Value::String(format.to_owned()));
        }
        if let Some(speed) = input.speed {
            body.insert("speed".to_owned(), json!(speed));
        }
        if let Some(language) = input.language.as_deref().filter(|value| !value.is_empty()) {
            body.insert("language".to_owned(), Value::String(language.to_owned()));
        }
        if let Some(instructions) = input.instructions.as_deref().filter(|value| !value.is_empty()) {
            body.insert("instructions".to_owned(), Value::String(instructions.to_owned()));
        }
        let url = format!("{}{}", inference_root(&self.base_url), OPENAI_SPEECH_PATH);
        let response = self
            .checked_response(
                || apply_headers(self.client.post(&url), &self.request_headers()).json(&Value::Object(body.clone())),
                "speech",
            )
            .await?;
        let bytes = response.bytes().await.context("opencode-go speech response body read failed")?;
        Ok(bytes.to_vec())
    }

    /// `POST {root}/systemone/v1/systemone`, where `{root}` is
    /// [`inference_root`] of the configured `base_url`, with a JSON
    /// body of `model`, `state` and `questions` (see
    /// [`build_systemone_body`]). The decoded reply is returned
    /// verbatim.
    ///
    /// Headers come from [`GoProvider::request_headers`] (`Bearer`,
    /// `User-Agent`, optional org) with no `x-opencode-session`:
    /// per the Go docs, decision models do not need a session header.
    ///
    /// # Errors
    /// Fails if no API key is configured, the request fails, the
    /// status is not successful, or the body is not valid JSON.
    /// Errors never contain the API key.
    pub async fn decisions_systemone(&self, model: &str, state: &str, questions: &Value) -> anyhow::Result<Value> {
        self.ensure_api_key()?;
        let url = format!("{}{}", inference_root(&self.base_url), SYSTEMONE_DECISIONS_PATH);
        let body = build_systemone_body(model, state, questions);
        let response = self
            .checked_response(
                || apply_headers(self.client.post(&url), &self.request_headers()).json(&body),
                "systemone decisions",
            )
            .await?;
        response
            .json()
            .await
            .context("opencode-go systemone decisions response was not valid JSON")
    }

    /// `POST` one WebRTC SDP offer to the hosted GPT-Live sessions
    /// endpoint ([`voice_live_sessions_url`]) and return the decoded
    /// reply verbatim (its `transport.sdp` is the SDP answer). This is
    /// the simple form for [`VOICE_LIVE_MODEL`] with an empty session;
    /// see [`GoProvider::voice_session_for`] for caller-supplied
    /// model/session values.
    ///
    /// Headers come from [`GoProvider::request_headers`] (`Bearer`,
    /// `User-Agent`, optional `x-opencode-org-id`), matching upstream's
    /// hosted-session access (a Console API key or sign-in access
    /// token, plus the workspace org header when one is configured).
    ///
    /// # Errors
    /// Fails if no API key is configured, `model`/`sdp` is empty, the
    /// request fails, the status is not successful, or the body is
    /// not valid JSON. Errors never contain the API key.
    pub async fn voice_session(&self, sdp: &str) -> anyhow::Result<Value> {
        self.voice_session_for(VOICE_LIVE_MODEL, None, sdp).await
    }

    /// [`GoProvider::voice_session`] with an explicit `model` and
    /// optional `session` object (merged per
    /// [`build_voice_session_body`]).
    ///
    /// # Errors
    /// Same as [`GoProvider::voice_session`].
    pub async fn voice_session_for(&self, model: &str, session: Option<&Value>, sdp: &str) -> anyhow::Result<Value> {
        self.ensure_api_key()?;
        if model.trim().is_empty() {
            anyhow::bail!("opencode-go voice session: model is empty");
        }
        if sdp.trim().is_empty() {
            anyhow::bail!("opencode-go voice session: sdp offer is empty");
        }
        let url = voice_live_sessions_url(&self.base_url);
        let body = build_voice_session_body(model, session, sdp);
        let response = self
            .checked_response(
                || apply_headers(self.client.post(&url), &self.request_headers()).json(&body),
                "voice session",
            )
            .await?;
        response
            .json()
            .await
            .context("opencode-go voice session response was not valid JSON")
    }
}

impl Provider for GoProvider {
    fn id(&self) -> &str {
        "opencode-go"
    }

    fn transcribe<'a>(
        &'a self,
        model: &'a ModelInfo,
        input: TranscriptionInput,
    ) -> Pin<Box<dyn Future<Output = anyhow::Result<TranscriptionOutput>> + Send + 'a>> {
        Box::pin(async move { self.transcribe_input(&model.model_id, &input).await })
    }

    fn speech<'a>(
        &'a self,
        model: &'a ModelInfo,
        input: SpeechInput,
    ) -> Pin<Box<dyn Future<Output = anyhow::Result<Vec<u8>>> + Send + 'a>> {
        Box::pin(async move { self.speech_input(&model.model_id, &input).await })
    }

    fn stream_chat<'a>(
        &'a self,
        model: &'a ModelInfo,
        messages: &'a [ChatMessage],
        tools: &'a [ToolDef],
        session_id: &'a str,
        trace_headers: &'a [(String, String)],
    ) -> Pin<Box<dyn Future<Output = anyhow::Result<BoxStream>> + Send + 'a>> {
        self.stream_chat_owned(model, messages.to_vec(), tools, session_id, trace_headers)
    }

    fn stream_chat_owned<'a>(
        &'a self,
        model: &'a ModelInfo,
        messages: Vec<ChatMessage>,
        tools: &'a [ToolDef],
        session_id: &'a str,
        trace_headers: &'a [(String, String)],
    ) -> Pin<Box<dyn Future<Output = anyhow::Result<BoxStream>> + Send + 'a>> {
        Box::pin(async move {
            // Only the env-var *name* appears in errors, never the key.
            if self.resolved_api_key().is_none() {
                anyhow::bail!("OPENCODE_API_KEY not set");
            }
            // Dispatch on the model's native hint (the same resolution
            // `native_path`/`native_url_for` use): Anthropic and
            // Responses hints post to their native endpoints with the
            // translated bodies; everything else keeps the existing
            // translated chat request unchanged.
            let kind = native_api_for(model);
            let custom_fields = crate::providers::freeform::custom_fields(model, tools);
            let mut messages = Some(messages);
            let (body, mut headers, url, label) = match kind {
                NativeApi::Anthropic => (
                    build_anthropic_body(model, messages.as_ref().map(Vec::as_slice).unwrap_or(&[]), tools)?,
                    self.build_native_headers(model, session_id, trace_headers),
                    native_url_for(&self.base_url, model),
                    "anthropic",
                ),
                NativeApi::Responses => (
                    build_responses_body(model, messages.as_ref().map(Vec::as_slice).unwrap_or(&[]), tools)?,
                    self.build_headers(model, session_id, trace_headers),
                    native_url_for(&self.base_url, model),
                    "responses",
                ),
                NativeApi::Chat => {
                    let base = self.base_url.trim_end_matches('/');
                    let path = chat_path_for(model);
                    (
                        build_body_owned(model, messages.take().unwrap_or_default(), tools)?,
                        self.build_headers(model, session_id, trace_headers),
                        format!("{base}{path}"),
                        "chat",
                    )
                }
            };
            if kind == NativeApi::Anthropic {
                let betas = crate::providers::required_anthropic_betas(&body);
                crate::providers::merge_beta_header(&mut headers, &betas);
            }
            drop(messages);
            let request_body = crate::providers::serialize_json_chunks(body).context("serialize opencode-go request body")?;
            let needs_json_content_type = !headers.iter().any(|(name, _)| name.eq_ignore_ascii_case("content-type"));
            let needs_content_length = !headers.iter().any(|(name, _)| name.eq_ignore_ascii_case("content-length"));
            let content_length = request_body.len();
            let response = crate::providers::with_retry(&self.retry, || {
                let request = apply_headers(self.client.post(&url), &headers);
                let request = if needs_json_content_type {
                    request.header(reqwest::header::CONTENT_TYPE, "application/json")
                } else {
                    request
                };
                let request = if needs_content_length {
                    request.header(reqwest::header::CONTENT_LENGTH, content_length.to_string())
                } else {
                    request
                };
                request.body(request_body.reqwest_body()).send()
            })
            .await
            .with_context(|| format!("opencode-go {label} request failed"))?;
            let status = response.status();
            if !status.is_success() {
                let text = truncate_body(&response.text().await.unwrap_or_default(), 512);
                if text.is_empty() {
                    anyhow::bail!("opencode-go {label} request failed with status {status}");
                }
                anyhow::bail!("opencode-go {label} request failed with status {status}: {text}");
            }
            Ok(match kind {
                NativeApi::Anthropic => native_sse_stream(response.bytes_stream(), parse_anthropic_sse_line),
                NativeApi::Responses => go_responses_sse_stream(response.bytes_stream(), custom_fields),
                NativeApi::Chat => crate::providers::sse_openai_stream_with_custom(response.bytes_stream(), custom_fields),
            })
        })
    }
}

// --- Native Anthropic Messages / OpenAI Responses SSE parsers ---
//
// Pure, stateless line translators from native SSE payloads to
// [`StreamEvent`]s for the native Go endpoints (see [`native_path`]),
// wired into `stream_chat` for Anthropic/Responses-hinted models via
// [`native_sse_stream`]; the chat-default path stays on the
// translated `chat/completions` shape. Each function takes one SSE
// line or data payload (`data: {...}`, bare JSON, or an
// `event:`/`data:` pair) and returns zero or more events; a payload
// that is malformed JSON yields a single `Err` entry instead of
// panicking. Unknown event types are ignored for forward
// compatibility, and `*_done`/`*_stop`-style repeats are ignored
// where their payload repeats text or arguments already carried by
// deltas (emitting them would duplicate output).

fn sse_data_payloads(input: &str) -> Vec<String> {
    let trimmed = input.trim();
    if trimmed.is_empty() || trimmed.starts_with(':') {
        return Vec::new();
    }
    if trimmed.contains('\n') {
        return trimmed.lines().flat_map(sse_data_payloads).collect();
    }
    if let Some(payload) = trimmed.strip_prefix("data:") {
        let payload = payload.trim();
        return if payload.is_empty() { Vec::new() } else { vec![payload.to_owned()] };
    }
    // `event:` lines only name the following payload (its JSON `type`
    // repeats the name); `id:`/`retry:` lines carry no events.
    if trimmed.starts_with("event:") || trimmed.starts_with("id:") || trimmed.starts_with("retry:") {
        return Vec::new();
    }
    vec![trimmed.to_owned()]
}

fn native_str(value: Option<&Value>) -> Option<String> {
    value.and_then(Value::as_str).map(ToOwned::to_owned)
}

fn native_nonempty_str(value: Option<&Value>) -> Option<String> {
    native_str(value).filter(|text| !text.is_empty())
}

/// Tool-call index: Anthropic's content-block `index`, or the
/// Responses `output_index`. Missing/invalid values fall back to 0.
fn native_index(event: &Value) -> usize {
    event
        .get("index")
        .or_else(|| event.get("output_index"))
        .and_then(Value::as_u64)
        .and_then(|index| usize::try_from(index).ok())
        .unwrap_or(0)
}

/// String carried by a Responses `delta` field (a string fragment,
/// or an object with a `text` string). Falls back to a top-level
/// `text` field.
fn native_delta_text(event: &Value) -> Option<String> {
    match event.get("delta") {
        Some(Value::String(text)) => Some(text.clone()),
        Some(other) => native_str(other.get("text")),
        None => native_str(event.get("text")),
    }
}

fn anthropic_error_message(event: &Value) -> String {
    let error = event.get("error");
    let kind = native_str(error.and_then(|error| error.get("type")));
    let message = native_str(error.and_then(|error| error.get("message")));
    match (kind, message) {
        (Some(kind), Some(message)) => format!("{kind}: {message}"),
        (Some(kind), None) => kind,
        (None, Some(message)) => message,
        (None, None) => match error {
            Some(Value::String(text)) => text.clone(),
            Some(other) => truncate_body(&other.to_string(), 512),
            None => truncate_body(&event.to_string(), 512),
        },
    }
}

fn responses_error_message(event: &Value) -> String {
    // Bare error events carry `code`/`message` at the top level;
    // wrapped shapes nest them under `error` or `response.error`.
    let nested = event
        .get("error")
        .or_else(|| event.get("response").and_then(|response| response.get("error")));
    let code = native_str(nested.and_then(|error| error.get("code"))).or_else(|| native_str(event.get("code")));
    let message = native_str(nested.and_then(|error| error.get("message"))).or_else(|| native_str(event.get("message")));
    match (code, message) {
        (Some(code), Some(message)) => format!("{code}: {message}"),
        (Some(code), None) => code,
        (None, Some(message)) => message,
        (None, None) => match nested {
            Some(Value::String(text)) => text.clone(),
            Some(other) => truncate_body(&other.to_string(), 512),
            None => truncate_body(&event.to_string(), 512),
        },
    }
}

/// Normalise an Anthropic `stop_reason` to the chat-completions
/// finish-reason vocabulary; unrecognised values (e.g. `pause_turn`)
/// pass through verbatim.
fn anthropic_finish_reason(stop_reason: &str) -> String {
    match stop_reason {
        "end_turn" | "stop_sequence" => "stop".to_owned(),
        "tool_use" => "tool_calls".to_owned(),
        "max_tokens" => "length".to_owned(),
        "refusal" => "content_filter".to_owned(),
        "schema_enforcement_failed" => "error".to_owned(),
        other => other.to_owned(),
    }
}

pub(crate) fn is_schema_enforcement_error(event: &anyhow::Result<StreamEvent>) -> bool {
    matches!(event, Err(error) if error.to_string().contains("schema_enforcement_failed"))
}

/// The initial `input` of a streaming Anthropic `tool_use` block is
/// almost always `{}`; only a non-empty value carries argument text.
fn anthropic_initial_tool_args(input: Option<&Value>) -> String {
    match input {
        None | Some(Value::Null) => String::new(),
        Some(Value::String(text)) => text.clone(),
        Some(Value::Object(map)) if map.is_empty() => String::new(),
        Some(other) => other.to_string(),
    }
}

/// Normalise a Responses `response` object's status to the
/// chat-completions finish-reason vocabulary: `completed` becomes
/// `tool_calls` when the output holds a function call, else `stop`;
/// `incomplete` maps its detail reason (`max_output_tokens` ->
/// `length`, `content_filter` -> `content_filter`, other reasons
/// verbatim). Other statuses pass through verbatim.
fn responses_finish_reason(response: &Value) -> String {
    match response.get("status").and_then(Value::as_str) {
        Some("incomplete") => {
            match response
                .get("incomplete_details")
                .and_then(|details| details.get("reason"))
                .and_then(Value::as_str)
            {
                Some("max_output_tokens") => "length".to_owned(),
                Some("content_filter") => "content_filter".to_owned(),
                Some(other) => other.to_owned(),
                None => "incomplete".to_owned(),
            }
        }
        Some("completed") | None => {
            let has_tool_call = response.get("output").and_then(Value::as_array).is_some_and(|items| {
                items
                    .iter()
                    .any(|item| item.get("type").and_then(Value::as_str) == Some("function_call"))
            });
            if has_tool_call {
                "tool_calls".to_owned()
            } else {
                "stop".to_owned()
            }
        }
        Some(other) => other.to_owned(),
    }
}

/// Parse one Anthropic Messages SSE line (or bare `data:` payload)
/// into zero or more [`StreamEvent`]s. Blank, comment (`:`), `event:`,
/// `id:` and `retry:` lines yield nothing; the JSON `type` drives
/// the mapping.
///
/// | payload `type` | output |
/// | --- | --- |
/// | `message_start` | `Usage(message.usage)` when present |
/// | `content_block_start` (`tool_use`) | `ToolCallDelta { index, id, name, args_delta }` from the block (`args_delta` = serialized initial `input`, empty for `{}`) |
/// | `content_block_start` (`text`/`thinking`, non-empty) | `TextDelta` / `ReasoningDelta` |
/// | `content_block_delta` (`text_delta`/`thinking_delta`) | `TextDelta(delta.text)` / `ReasoningDelta(delta.thinking)`; empty text skipped |
/// | `content_block_delta` (`input_json_delta`) | `ToolCallDelta { index, id: None, name: None, args_delta: delta.partial_json }` |
/// | `message_delta` | `Usage(usage)` when present, then `Done` when `delta.stop_reason` is non-null |
/// | `message_stop` | `Done { finish_reason: None }` |
/// | `ping`, `content_block_stop`, signature/citation deltas, unknown types | nothing |
/// | `error` | single `Err` entry |
///
/// `index` is the content-block index; callers stitch a tool call by
/// index, taking `id`/`name` from the `content_block_start` delta and
/// argument fragments from later `input_json_delta`s. Usage objects
/// pass through raw and unmerged (`message_start` carries the input
/// tokens, `message_delta` the cumulative output tokens), so a
/// caller wanting totals must merge across lines. `[DONE]` (never
/// sent by Anthropic; accepted defensively) yields `Done { None }`.
#[must_use]
pub fn parse_anthropic_sse_line(line: &str) -> Vec<anyhow::Result<StreamEvent>> {
    let mut events = Vec::new();
    for payload in sse_data_payloads(line) {
        let parsed = parse_anthropic_payload(&payload);
        let fatal = parsed.iter().any(is_schema_enforcement_error);
        events.extend(parsed);
        if fatal {
            break;
        }
    }
    events
}

fn parse_anthropic_payload(payload: &str) -> Vec<anyhow::Result<StreamEvent>> {
    let payload = payload.trim();
    if payload == "[DONE]" {
        return vec![Ok(StreamEvent::Done { finish_reason: None })];
    }
    let event: Value = match serde_json::from_str(payload) {
        Ok(event) => event,
        Err(err) => {
            return vec![Err(anyhow::anyhow!(
                "anthropic stream error: invalid JSON ({err}): {}",
                truncate_body(payload, 512)
            ))];
        }
    };
    if !event.is_object() {
        return vec![Err(anyhow::anyhow!(
            "anthropic stream error: payload is not a JSON object: {}",
            truncate_body(payload, 512)
        ))];
    }
    let event_type = event.get("type").and_then(Value::as_str);
    if event_type == Some("error") || event.get("error").is_some_and(|error| !error.is_null()) {
        return vec![Err(anyhow::anyhow!("anthropic stream error: {}", anthropic_error_message(&event)))];
    }
    match event_type {
        Some("message_start") => {
            match event
                .get("message")
                .and_then(|message| message.get("usage"))
                .filter(|usage| !usage.is_null())
            {
                Some(usage) => vec![Ok(StreamEvent::Usage(usage.clone()))],
                None => Vec::new(),
            }
        }
        Some("content_block_start") => {
            let block = event.get("content_block");
            match block.and_then(|block| block.get("type")).and_then(Value::as_str) {
                Some("tool_use") => {
                    vec![Ok(StreamEvent::ToolCallDelta {
                        index: native_index(&event),
                        id: native_str(block.and_then(|block| block.get("id"))),
                        name: native_str(block.and_then(|block| block.get("name"))),
                        args_delta: anthropic_initial_tool_args(block.and_then(|block| block.get("input"))),
                    })]
                }
                Some("text") => native_nonempty_str(block.and_then(|block| block.get("text")))
                    .map_or_else(Vec::new, |text| vec![Ok(StreamEvent::TextDelta(text))]),
                Some("thinking") => native_nonempty_str(block.and_then(|block| block.get("thinking")))
                    .map_or_else(Vec::new, |text| vec![Ok(StreamEvent::ReasoningDelta(text))]),
                _ => Vec::new(),
            }
        }
        Some("content_block_delta") => {
            let delta = event.get("delta");
            match delta.and_then(|delta| delta.get("type")).and_then(Value::as_str) {
                Some("text_delta") => native_nonempty_str(delta.and_then(|delta| delta.get("text")))
                    .map_or_else(Vec::new, |text| vec![Ok(StreamEvent::TextDelta(text))]),
                Some("thinking_delta") => native_nonempty_str(delta.and_then(|delta| delta.get("thinking")))
                    .map_or_else(Vec::new, |text| vec![Ok(StreamEvent::ReasoningDelta(text))]),
                Some("input_json_delta") => {
                    native_nonempty_str(delta.and_then(|delta| delta.get("partial_json"))).map_or_else(Vec::new, |text| {
                        vec![Ok(StreamEvent::ToolCallDelta {
                            index: native_index(&event),
                            id: None,
                            name: None,
                            args_delta: text,
                        })]
                    })
                }
                _ => Vec::new(),
            }
        }
        Some("message_delta") => {
            if event
                .get("delta")
                .and_then(|delta| delta.get("stop_reason"))
                .and_then(Value::as_str)
                == Some("schema_enforcement_failed")
            {
                return vec![Err(anyhow::anyhow!(
                    "anthropic stream error: schema_enforcement_failed (incomplete-stream)"
                ))];
            }
            let mut events = Vec::new();
            if let Some(usage) = event.get("usage").filter(|usage| !usage.is_null()) {
                events.push(Ok(StreamEvent::Usage(usage.clone())));
            }
            if let Some(stop_reason) = event
                .get("delta")
                .and_then(|delta| delta.get("stop_reason"))
                .and_then(Value::as_str)
            {
                events.push(Ok(StreamEvent::Done {
                    finish_reason: Some(anthropic_finish_reason(stop_reason)),
                }));
            }
            events
        }
        Some("message_stop") => vec![Ok(StreamEvent::Done { finish_reason: None })],
        _ => Vec::new(),
    }
}

/// Parse one OpenAI Responses SSE `data:` payload into zero or more
/// [`StreamEvent`]s. Blank, comment (`:`), `event:`, `id:` and
/// `retry:` lines yield nothing; the JSON `type` drives the mapping.
///
/// | payload `type` | output |
/// | --- | --- |
/// | `response.output_text.delta` | `TextDelta(delta)`; empty skipped |
/// | `response.reasoning_text.delta`, `response.reasoning_summary_text.delta` | `ReasoningDelta(delta)`; empty skipped |
/// | `response.function_call_arguments.delta` | `ToolCallDelta { index: output_index, id: None, name: None, args_delta: delta }` |
/// | `response.output_item.added` (`function_call`) | `ToolCallDelta { index: output_index, id: call_id (else item id), name, args_delta: item.arguments }` |
/// | `response.completed` | `Usage(response.usage)` when present, then `Done` (see `responses_finish_reason` mapping) |
/// | `error`, `response.failed`, any other payload with a non-null `error` | single `Err` entry |
/// | `response.created`/`in_progress`/`queued`, `*_done` variants, part/item lifecycle events, unknown types | nothing |
///
/// `index` is `output_index`; callers stitch a tool call by index,
/// taking `id`/`name` from the `output_item.added` delta and
/// argument fragments from later `function_call_arguments.delta`s.
/// The `*_done` events are ignored because they repeat the full text
/// or arguments the deltas already carried. `[DONE]` (not part of
/// the Responses wire format; accepted defensively) yields
/// `Done { None }`.
#[must_use]
pub fn parse_responses_sse_line(data: &str) -> Vec<anyhow::Result<StreamEvent>> {
    sse_data_payloads(data)
        .iter()
        .flat_map(|payload| parse_responses_payload(payload))
        .collect()
}

fn parse_responses_payload(payload: &str) -> Vec<anyhow::Result<StreamEvent>> {
    let payload = payload.trim();
    if payload == "[DONE]" {
        return vec![Ok(StreamEvent::Done { finish_reason: None })];
    }
    let event: Value = match serde_json::from_str(payload) {
        Ok(event) => event,
        Err(err) => {
            return vec![Err(anyhow::anyhow!(
                "openai responses stream error: invalid JSON ({err}): {}",
                truncate_body(payload, 512)
            ))];
        }
    };
    if !event.is_object() {
        return vec![Err(anyhow::anyhow!(
            "openai responses stream error: payload is not a JSON object: {}",
            truncate_body(payload, 512)
        ))];
    }
    parse_responses_payload_value(&event)
}

fn parse_responses_payload_value(event: &Value) -> Vec<anyhow::Result<StreamEvent>> {
    let event_type = event.get("type").and_then(Value::as_str);
    if event_type == Some("error") || event_type == Some("response.failed") {
        return vec![Err(anyhow::anyhow!(
            "openai responses stream error: {}",
            responses_error_message(event)
        ))];
    }
    if matches!(event_type, Some("response.completed" | "response.incomplete")) {
        let response = event.get("response");
        if response
            .and_then(|response| response.get("error"))
            .is_some_and(|error| !error.is_null())
        {
            return vec![Err(anyhow::anyhow!(
                "openai responses stream error: {}",
                responses_error_message(event)
            ))];
        }
        let mut events = Vec::new();
        if let Some(usage) = response.and_then(|response| response.get("usage")).filter(|usage| !usage.is_null()) {
            events.push(Ok(StreamEvent::Usage(usage.clone())));
        }
        events.push(Ok(StreamEvent::Done {
            finish_reason: Some(responses_finish_reason(response.unwrap_or(event))),
        }));
        return events;
    }
    if event.get("error").is_some_and(|error| !error.is_null()) {
        return vec![Err(anyhow::anyhow!(
            "openai responses stream error: {}",
            responses_error_message(event)
        ))];
    }
    match event_type {
        Some("response.output_text.delta") => native_delta_text(event)
            .filter(|text| !text.is_empty())
            .map_or_else(Vec::new, |text| vec![Ok(StreamEvent::TextDelta(text))]),
        Some("response.reasoning_text.delta" | "response.reasoning_summary_text.delta") => native_delta_text(event)
            .filter(|text| !text.is_empty())
            .map_or_else(Vec::new, |text| vec![Ok(StreamEvent::ReasoningDelta(text))]),
        Some("response.function_call_arguments.delta") => {
            native_delta_text(event)
                .filter(|text| !text.is_empty())
                .map_or_else(Vec::new, |text| {
                    vec![Ok(StreamEvent::ToolCallDelta {
                        index: native_index(event),
                        id: None,
                        name: None,
                        args_delta: text,
                    })]
                })
        }
        Some("response.output_item.added") => {
            let item = event.get("item");
            match item.and_then(|item| item.get("type")).and_then(Value::as_str) {
                Some("function_call") => {
                    vec![Ok(StreamEvent::ToolCallDelta {
                        index: native_index(event),
                        id: native_str(item.and_then(|item| item.get("call_id")))
                            .or_else(|| native_str(item.and_then(|item| item.get("id")))),
                        name: native_str(item.and_then(|item| item.get("name"))),
                        args_delta: native_str(item.and_then(|item| item.get("arguments"))).unwrap_or_default(),
                    })]
                }
                _ => Vec::new(),
            }
        }
        _ => Vec::new(),
    }
}

#[derive(Default)]
struct GoResponsesCustomCall {
    id: Option<String>,
    name: Option<String>,
    field: String,
    raw_emitted: String,
    opened: bool,
    closed: bool,
}

/// Stateful OpenAI Responses parser wrapper for the Go native endpoint:
/// function calls and lifecycle/text events delegate to the existing
/// stateless payload parser while custom (freeform) tool calls stream raw
/// text and are re-encoded as JSON argument fragments.
struct GoResponsesCustomParser {
    custom_fields: HashMap<String, String>,
    calls: BTreeMap<usize, GoResponsesCustomCall>,
    item_index: HashMap<String, usize>,
}

impl GoResponsesCustomParser {
    fn new(custom_fields: HashMap<String, String>) -> Self {
        Self {
            custom_fields,
            calls: BTreeMap::new(),
            item_index: HashMap::new(),
        }
    }

    fn event_index(&self, event: &Value) -> usize {
        if let Some(index) = event
            .get("output_index")
            .and_then(Value::as_u64)
            .and_then(|index| usize::try_from(index).ok())
        {
            return index;
        }
        if let Some(index) = event
            .get("item_id")
            .and_then(Value::as_str)
            .and_then(|item_id| self.item_index.get(item_id))
        {
            return *index;
        }
        native_index(event)
    }

    fn ensure_call(&mut self, index: usize, id: Option<String>, name: Option<String>) -> &mut GoResponsesCustomCall {
        let field = name
            .as_deref()
            .and_then(|name| self.custom_fields.get(name).cloned())
            .unwrap_or_else(|| "input".to_owned());
        let state = self.calls.entry(index).or_default();
        if let Some(id) = id {
            state.id = Some(id);
        }
        if let Some(name) = name {
            state.name = Some(name);
        }
        if state.field.is_empty() {
            state.field = field;
        }
        state
    }

    fn close_call(&mut self, index: usize, events: &mut Vec<anyhow::Result<StreamEvent>>) {
        if let Some(state) = self.calls.get_mut(&index)
            && !state.closed
        {
            state.closed = true;
            events.push(Ok(StreamEvent::ToolCallDelta {
                index,
                id: None,
                name: None,
                args_delta: crate::providers::freeform::stream_close().to_owned(),
            }));
        }
    }

    fn close_open_calls(&mut self, events: &mut Vec<anyhow::Result<StreamEvent>>) {
        let open: Vec<usize> = self
            .calls
            .iter()
            .filter_map(|(index, state)| (!state.closed).then_some(*index))
            .collect();
        for index in open {
            self.close_call(index, events);
        }
    }

    fn push_raw_suffix(&mut self, index: usize, full: &str, events: &mut Vec<anyhow::Result<StreamEvent>>) {
        let state = self.calls.get_mut(&index).expect("call exists");
        let suffix = if let Some(suffix) = full.strip_prefix(state.raw_emitted.as_str()) {
            suffix.to_owned()
        } else if state.raw_emitted.is_empty() {
            full.to_owned()
        } else {
            String::new()
        };
        if suffix.is_empty() {
            return;
        }
        if !state.opened {
            let field = if state.field.is_empty() {
                state.field = "input".to_owned();
                &state.field
            } else {
                &state.field
            };
            let mut opening = crate::providers::freeform::stream_open(field);
            opening.push_str(&crate::providers::freeform::stream_escape(&suffix));
            state.opened = true;
            state.raw_emitted.push_str(&suffix);
            events.push(Ok(StreamEvent::ToolCallDelta {
                index,
                id: state.id.clone(),
                name: state.name.clone(),
                args_delta: opening,
            }));
        } else {
            state.raw_emitted.push_str(&suffix);
            events.push(Ok(StreamEvent::ToolCallDelta {
                index,
                id: None,
                name: None,
                args_delta: crate::providers::freeform::stream_escape(&suffix),
            }));
        }
    }

    fn handle_custom_event(&mut self, event: &Value, events: &mut Vec<anyhow::Result<StreamEvent>>) -> bool {
        match event.get("type").and_then(Value::as_str) {
            Some("response.output_item.added") => {
                let Some(item) = event.get("item") else {
                    return false;
                };
                if item.get("type").and_then(Value::as_str) != Some("custom_tool_call") {
                    return false;
                }
                let index = self.event_index(event);
                if let Some(item_id) = native_str(item.get("id")).filter(|id| !id.is_empty()) {
                    self.item_index.insert(item_id, index);
                }
                let id = native_str(item.get("call_id")).or_else(|| native_str(item.get("id")));
                let name = native_str(item.get("name"));
                let raw = native_str(item.get("input")).unwrap_or_default();
                let state = self.ensure_call(index, id.clone(), name.clone());
                let field = if state.field.is_empty() {
                    "input".to_owned()
                } else {
                    state.field.clone()
                };
                state.opened = true;
                state.closed = false;
                state.raw_emitted = raw.clone();
                let mut args_delta = crate::providers::freeform::stream_open(&field);
                args_delta.push_str(&crate::providers::freeform::stream_escape(&raw));
                events.push(Ok(StreamEvent::ToolCallDelta {
                    index,
                    id,
                    name,
                    args_delta,
                }));
                true
            }
            Some("response.custom_tool_call_input.delta") => {
                let index = self.event_index(event);
                let raw = event.get("delta").and_then(Value::as_str).unwrap_or("");
                let state = self.calls.entry(index).or_default();
                if state.closed {
                    return true;
                }
                if !state.opened {
                    if state.field.is_empty() {
                        state.field = "input".to_owned();
                    }
                    let mut args_delta = crate::providers::freeform::stream_open(&state.field);
                    args_delta.push_str(&crate::providers::freeform::stream_escape(raw));
                    state.opened = true;
                    state.raw_emitted.push_str(raw);
                    events.push(Ok(StreamEvent::ToolCallDelta {
                        index,
                        id: state.id.clone(),
                        name: state.name.clone(),
                        args_delta,
                    }));
                } else {
                    state.raw_emitted.push_str(raw);
                    events.push(Ok(StreamEvent::ToolCallDelta {
                        index,
                        id: None,
                        name: None,
                        args_delta: crate::providers::freeform::stream_escape(raw),
                    }));
                }
                true
            }
            Some("response.custom_tool_call_input.done") => {
                let index = self.event_index(event);
                if let Some(full) = event.get("input").and_then(Value::as_str) {
                    self.ensure_call(index, None, None);
                    self.push_raw_suffix(index, full, events);
                }
                true
            }
            Some("response.output_item.done") => {
                let Some(item) = event.get("item") else {
                    return false;
                };
                if item.get("type").and_then(Value::as_str) != Some("custom_tool_call") {
                    return false;
                }
                let index = self.event_index(event);
                if let Some(item_id) = native_str(item.get("id")).filter(|id| !id.is_empty()) {
                    self.item_index.insert(item_id, index);
                }
                if self.calls.get(&index).is_some_and(|state| state.closed) {
                    return true;
                }
                let id = native_str(item.get("call_id")).or_else(|| native_str(item.get("id")));
                let name = native_str(item.get("name"));
                let full = native_str(item.get("input")).unwrap_or_default();
                //
                // Unknown calls arrive only at done: emit opening + raw + close.
                self.ensure_call(index, id.clone(), name.clone());
                if !self.calls.get(&index).is_some_and(|state| state.opened) {
                    let state = self.calls.get_mut(&index).expect("call exists");
                    let field = if state.field.is_empty() {
                        "input".to_owned()
                    } else {
                        state.field.clone()
                    };
                    state.opened = true;
                    state.raw_emitted = full.clone();
                    let mut args_delta = crate::providers::freeform::stream_open(&field);
                    args_delta.push_str(&crate::providers::freeform::stream_escape(&full));
                    events.push(Ok(StreamEvent::ToolCallDelta {
                        index,
                        id: if state.id.is_some() { state.id.clone() } else { id },
                        name: if state.name.is_some() { state.name.clone() } else { name },
                        args_delta,
                    }));
                } else {
                    self.push_raw_suffix(index, &full, events);
                }
                self.close_call(index, events);
                true
            }
            Some("response.completed" | "response.incomplete") => {
                self.close_open_calls(events);
                false
            }
            _ => false,
        }
    }

    fn push_chunk(&mut self, chunk: &str) -> Vec<anyhow::Result<StreamEvent>> {
        let mut events = Vec::new();
        for payload in sse_data_payloads(chunk) {
            let payload = payload.trim();
            if payload.is_empty() {
                continue;
            }
            let parsed = if payload != "[DONE]" {
                serde_json::from_str::<Value>(payload).ok().filter(Value::is_object)
            } else {
                None
            };
            let handled = parsed.as_ref().is_some_and(|event| self.handle_custom_event(event, &mut events));
            if !handled {
                match &parsed {
                    Some(event) => events.extend(parse_responses_payload_value(event)),
                    None => events.extend(parse_responses_payload(payload)),
                }
            }
        }
        events
    }

    fn finish(&mut self) -> Vec<anyhow::Result<StreamEvent>> {
        let mut events = Vec::new();
        self.close_open_calls(&mut events);
        events
    }
}

fn go_responses_sse_stream<S>(stream: S, custom_fields: HashMap<String, String>) -> BoxStream
where
    S: futures_util::Stream<Item = Result<bytes::Bytes, reqwest::Error>> + Send + 'static,
{
    use futures_util::StreamExt;
    let init = (
        stream.boxed(),
        Vec::new(),
        std::collections::VecDeque::new(),
        GoResponsesCustomParser::new(custom_fields),
    );
    Box::pin(futures_util::stream::unfold(
        init,
        |(mut stream, mut buf, mut pending, mut parser)| async move {
            loop {
                if let Some(event) = pending.pop_front() {
                    return Some((event, (stream, buf, pending, parser)));
                }
                match stream.next().await {
                    Some(Ok(chunk)) => {
                        if !crate::providers::push_sse_chunk(&mut buf, &chunk) {
                            return Some((Err(crate::providers::sse_line_overflow_error()), (stream, buf, pending, parser)));
                        }
                        let complete = crate::providers::take_complete_sse_lines(&mut buf);
                        if complete.is_empty() {
                            continue;
                        }
                        for event in parser.push_chunk(&complete) {
                            pending.push_back(event);
                        }
                    }
                    Some(Err(error)) => return Some((Err(error.into()), (stream, buf, pending, parser))),
                    None => {
                        if !buf.is_empty() {
                            let rest = crate::providers::take_sse_tail(&mut buf);
                            for event in parser.push_chunk(&rest) {
                                pending.push_back(event);
                            }
                        }
                        for event in parser.finish() {
                            pending.push_back(event);
                        }
                        if let Some(event) = pending.pop_front() {
                            return Some((event, (stream, buf, pending, parser)));
                        }
                        return None;
                    }
                }
            }
        },
    ))
}

/// Buffered SSE stream for a native endpoint: the same unfold/buffer
/// pattern as `providers::sse_openai_stream`, but each complete chunk
/// of lines is fed through a native line parser
/// ([`parse_anthropic_sse_line`] or [`parse_responses_sse_line`])
/// instead of the OpenAI chat parser. Partial trailing lines are
/// held across chunk boundaries and flushed at end of stream.
fn native_sse_stream<S>(stream: S, parser: fn(&str) -> Vec<anyhow::Result<StreamEvent>>) -> BoxStream
where
    S: futures_util::Stream<Item = Result<bytes::Bytes, reqwest::Error>> + Send + 'static,
{
    use futures_util::StreamExt;
    // Buffered unfold: holds partial line across chunk boundaries.
    let init = (stream.boxed(), Vec::new(), std::collections::VecDeque::new(), parser, false);
    Box::pin(futures_util::stream::unfold(
        init,
        |(mut stream, mut buf, mut pending, parser, mut halted)| async move {
            loop {
                if let Some(ev) = pending.pop_front() {
                    return Some((ev, (stream, buf, pending, parser, halted)));
                }
                if halted {
                    return None;
                }
                match stream.next().await {
                    Some(Ok(chunk)) => {
                        if !crate::providers::push_sse_chunk(&mut buf, &chunk) {
                            return Some((
                                Err(crate::providers::sse_line_overflow_error()),
                                (stream, buf, pending, parser, true),
                            ));
                        }
                        // only process complete lines
                        let complete = crate::providers::take_complete_sse_lines(&mut buf);
                        if complete.is_empty() {
                            continue;
                        }
                        for ev in parser(&complete) {
                            if is_schema_enforcement_error(&ev) {
                                halted = true;
                            }
                            pending.push_back(ev);
                        }
                    }
                    Some(Err(e)) => return Some((Err(e.into()), (stream, buf, pending, parser, halted))),
                    None => {
                        if buf.is_empty() {
                            return None;
                        }
                        let rest = crate::providers::take_sse_tail(&mut buf);
                        for ev in parser(&rest) {
                            if is_schema_enforcement_error(&ev) {
                                halted = true;
                            }
                            pending.push_back(ev);
                        }
                        if let Some(ev) = pending.pop_front() {
                            return Some((ev, (stream, buf, pending, parser, halted)));
                        }
                        return None;
                    }
                }
            }
        },
    ))
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use std::collections::BTreeMap;
    use std::io::{Read, Write};
    use std::sync::{Arc, Mutex};
    use std::time::Duration;

    /// Existing single-response tests expect the first failure verbatim.
    fn no_retry() -> crate::providers::RetryPolicy {
        crate::providers::RetryPolicy {
            max_retries: 0,
            base_delay_ms: 0,
        }
    }

    fn model_with(settings: Value, headers: BTreeMap<String, String>) -> ModelInfo {
        ModelInfo {
            id: "muse-ember-1.1-free".into(),
            model_id: "muse-ember-1.1-free".into(),
            provider_id: "opencode-go".into(),
            model_type: "chat".into(),
            family: None,
            name: "Muse Ember 1.1 Free".into(),
            package: None,
            settings: settings.into(),
            headers: headers.into(),
            capabilities: Value::Null.into(),
            variants: Arc::from([]),
            cost: None,
            limit: None,
            enabled: true,
            status: None,
        }
    }

    fn header_value<'a>(headers: &'a [(String, String)], name: &str) -> Option<&'a str> {
        headers
            .iter()
            .find(|(existing, _)| existing.eq_ignore_ascii_case(name))
            .map(|(_, value)| value.as_str())
    }

    fn provider(api_key: Option<&str>, org_id: Option<&str>) -> GoProvider {
        let mut provider = GoProvider::new(api_key.map(ToOwned::to_owned), "https://opencode.ai/inference/go/openai/v1");
        provider.org_id = org_id.map(ToOwned::to_owned);
        provider
    }

    #[test]
    fn build_body_core_fields_without_tools() {
        let model = model_with(Value::Null, BTreeMap::new());
        let messages = [ChatMessage::text("user", "hi")];

        let body = build_body(&model, &messages, &[]).expect("body builds");

        assert_eq!(body["model"], json!("muse-ember-1.1-free"));
        assert_eq!(body["stream"], json!(true));
        assert_eq!(body["stream_options"], json!({ "include_usage": true }));
        assert_eq!(body["messages"][0]["content"], json!("hi"));
        assert!(body.get("tools").is_none());
    }

    #[test]
    fn build_body_wraps_tools_as_functions() {
        let model = model_with(Value::Null, BTreeMap::new());
        let tools = [ToolDef {
            name: "lookup".into(),
            description: "look something up".into(),
            parameters: json!({ "type": "object" }),
            freeform: None,
        }];

        let body = build_body(&model, &[], &tools).expect("body builds");

        assert_eq!(body["tools"][0]["type"], json!("function"));
        assert_eq!(body["tools"][0]["function"]["name"], json!("lookup"));
        assert_eq!(body["tools"][0]["function"]["description"], json!("look something up"));
        assert_eq!(body["tools"][0]["function"]["parameters"]["type"], json!("object"));
    }

    #[test]
    fn build_body_merges_settings_extras_but_core_wins() {
        let model = model_with(
            json!({
                "temperature": 0.7,
                "max_tokens": 128,
                "model": "evil",
                "stream": false,
                "messages": [],
                "baseURL": "https://evil.example",
            }),
            BTreeMap::new(),
        );

        let body = build_body(&model, &[], &[]).expect("body builds");

        assert_eq!(body["temperature"], json!(0.7));
        assert_eq!(body["max_tokens"], json!(128));
        assert_eq!(body["model"], json!("muse-ember-1.1-free"));
        assert_eq!(body["stream"], json!(true));
        assert!(body["messages"].is_array());
        // Provider configuration is not an OpenAI request parameter.
        assert!(body.get("baseURL").is_none());
    }

    #[test]
    fn build_body_ignores_non_object_settings() {
        let model = model_with(json!("not-an-object"), BTreeMap::new());

        let body = build_body(&model, &[], &[]).expect("body builds");

        assert_eq!(body["model"], json!("muse-ember-1.1-free"));
        assert_eq!(body["stream"], json!(true));
    }

    #[test]
    fn build_headers_free_carries_session_user_agent_and_model_headers() {
        let model = model_with(
            Value::Null,
            BTreeMap::from([
                ("X-Custom".into(), "custom-value".into()),
                ("Authorization".into(), "Bearer evil".into()),
                ("x-opencode-session".into(), "ses_evil".into()),
            ]),
        );

        let headers = build_headers(&model, "ses_real");

        assert_eq!(header_value(&headers, "x-opencode-session"), Some("ses_real"));
        assert_eq!(header_value(&headers, "X-Custom"), Some("custom-value"));
        let user_agent = header_value(&headers, "User-Agent").expect("user agent present");
        assert!(user_agent.starts_with("opencode-rust/"));
        // Caller headers override defaults; only the session header stays spoof-proof.
        assert_eq!(header_value(&headers, "Authorization"), Some("Bearer evil"));
    }

    #[tokio::test]
    async fn build_headers_method_adds_auth_and_org() {
        let model = model_with(Value::Null, BTreeMap::new());

        let headers = provider(Some("test-key"), Some("org_1")).build_headers(&model, "ses_1", &[]);

        assert_eq!(header_value(&headers, "Authorization"), Some("Bearer test-key"));
        assert_eq!(header_value(&headers, "x-opencode-org-id"), Some("org_1"));
        assert_eq!(header_value(&headers, "x-opencode-session"), Some("ses_1"));
    }

    #[tokio::test]
    async fn build_headers_method_model_auth_and_content_type_override_defaults() {
        let mut model = model_with(Value::Null, BTreeMap::new());
        model.headers = BTreeMap::from([
            ("Authorization".into(), "Bearer caller-go".into()),
            ("Content-Type".into(), "application/json; charset=utf-8".into()),
        ])
        .into();

        let headers = provider(Some("test-key"), None).build_headers(&model, "ses_1", &[]);

        assert_eq!(header_value(&headers, "Authorization"), Some("Bearer caller-go"));
        assert_eq!(header_value(&headers, "content-type"), Some("application/json; charset=utf-8"));
        assert_eq!(header_value(&headers, "x-opencode-session"), Some("ses_1"));
    }

    #[tokio::test]
    async fn build_headers_method_omits_auth_and_org_when_absent() {
        let model = model_with(Value::Null, BTreeMap::new());

        let headers = provider(None, None).build_headers(&model, "ses_1", &[]);

        assert_eq!(header_value(&headers, "Authorization"), None);
        assert_eq!(header_value(&headers, "x-opencode-org-id"), None);
        assert_eq!(header_value(&headers, "x-opencode-session"), Some("ses_1"));
    }

    #[test]
    fn inference_root_strips_openai_v1_suffix() {
        assert_eq!(
            inference_root("https://opencode.ai/inference/go/openai/v1"),
            "https://opencode.ai/inference/go"
        );
        assert_eq!(
            inference_root("https://opencode.ai/inference/go/openai/v1/"),
            "https://opencode.ai/inference/go"
        );
    }

    #[test]
    fn inference_root_leaves_other_bases_unchanged() {
        assert_eq!(inference_root("https://example.com/custom"), "https://example.com/custom");
        assert_eq!(inference_root("https://example.com/custom///"), "https://example.com/custom");
        assert_eq!(
            inference_root("https://opencode.ai/inference/go"),
            "https://opencode.ai/inference/go"
        );
    }

    #[test]
    fn chat_path_for_is_always_translated_chat_completions() {
        // The helper itself is hint-independent (stream_chat routing
        // by hint is covered by the mock-server tests below).
        let mut package_model = model_with(Value::Null, BTreeMap::new());
        package_model.package = Some("@opencode/ai/providers/openai/responses".into());
        let models = [
            model_with(Value::Null, BTreeMap::new()),
            model_with(json!({ "api": "anthropic" }), BTreeMap::new()),
            model_with(json!({ "api": "responses" }), BTreeMap::new()),
            package_model,
        ];

        for model in &models {
            assert_eq!(
                chat_path_for(model),
                "/chat/completions",
                "settings={} package={:?}",
                *model.settings,
                model.package
            );
        }
    }

    #[test]
    fn native_path_defaults_to_openai_chat() {
        let mut package_model = model_with(Value::Null, BTreeMap::new());
        package_model.package = Some("@opencode/ai/providers/openai-compatible".into());
        let models = [
            model_with(Value::Null, BTreeMap::new()),
            model_with(json!({ "api": "chat" }), BTreeMap::new()),
            model_with(json!({ "api": "openai-compatible" }), BTreeMap::new()),
            model_with(json!({ "api": "openai/chat/completions" }), BTreeMap::new()),
            package_model,
        ];

        for model in &models {
            assert_eq!(
                native_path(model),
                "/openai/v1/chat/completions",
                "settings={} package={:?}",
                *model.settings,
                model.package
            );
        }
    }

    #[test]
    fn native_path_maps_anthropic_hints() {
        let mut package_model = model_with(Value::Null, BTreeMap::new());
        package_model.package = Some("@opencode/ai/providers/anthropic".into());
        let mut models = vec![
            model_with(json!({ "api": "anthropic" }), BTreeMap::new()),
            model_with(json!({ "api": "Anthropic" }), BTreeMap::new()),
            model_with(json!({ "nativeApi": "anthropic/" }), BTreeMap::new()),
            model_with(
                json!({ "api": "https://opencode.ai/inference/go/anthropic/v1/messages" }),
                BTreeMap::new(),
            ),
            model_with(json!({ "api": ".../messages" }), BTreeMap::new()),
            model_with(json!({ "package": "@opencode/ai/providers/anthropic" }), BTreeMap::new()),
            package_model,
        ];
        models.push(model_with(json!({ "API": "anthropic" }), BTreeMap::new()));

        for model in &models {
            assert_eq!(
                native_path(model),
                "/anthropic/v1/messages",
                "settings={} package={:?}",
                *model.settings,
                model.package
            );
        }
    }

    #[test]
    fn native_path_maps_responses_hints() {
        // Catalog fallback shape: package field, settings only baseURL.
        let mut package_model = model_with(json!({ "baseURL": "https://opencode.ai/inference/go/openai/v1" }), BTreeMap::new());
        package_model.package = Some("@opencode/ai/providers/openai/responses".into());
        let models = [
            model_with(json!({ "api": "responses" }), BTreeMap::new()),
            model_with(json!({ "api": "openai/responses" }), BTreeMap::new()),
            model_with(json!({ "package": "@opencode/ai/providers/openai/responses" }), BTreeMap::new()),
            package_model,
        ];

        for model in &models {
            assert_eq!(
                native_path(model),
                "/openai/v1/responses",
                "settings={} package={:?}",
                *model.settings,
                model.package
            );
        }
    }

    #[test]
    fn native_path_precedence_and_unrecognised_fallthrough() {
        // nativeApi beats api beats settings.package beats package field.
        let model = model_with(
            json!({ "nativeApi": "anthropic", "api": "responses", "package": "@opencode/ai/providers/openai/responses" }),
            BTreeMap::new(),
        );
        assert_eq!(native_path(&model), "/anthropic/v1/messages");

        let mut model = model_with(json!({ "api": "responses" }), BTreeMap::new());
        model.package = Some("@opencode/ai/providers/anthropic".into());
        assert_eq!(native_path(&model), "/openai/v1/responses");

        // An unrecognised nativeApi does not shadow a recognised api.
        let model = model_with(json!({ "nativeApi": "something-else", "api": "anthropic" }), BTreeMap::new());
        assert_eq!(native_path(&model), "/anthropic/v1/messages");
    }

    #[test]
    fn native_path_unknown_or_nonstring_hints_default_to_chat() {
        let models = [
            model_with(json!({ "api": "gpt-5" }), BTreeMap::new()),
            model_with(json!({ "api": "" }), BTreeMap::new()),
            model_with(json!({ "api": 123, "package": true }), BTreeMap::new()),
            model_with(json!("not-an-object"), BTreeMap::new()),
        ];

        for model in &models {
            assert_eq!(
                native_path(model),
                "/openai/v1/chat/completions",
                "settings={} package={:?}",
                *model.settings,
                model.package
            );
        }
    }

    #[test]
    fn native_url_for_derives_from_inference_root() {
        let base = "https://opencode.ai/inference/go/openai/v1";
        let anthropic = model_with(json!({ "api": "anthropic" }), BTreeMap::new());
        let responses = model_with(json!({ "api": "responses" }), BTreeMap::new());
        let chat = model_with(Value::Null, BTreeMap::new());

        assert_eq!(
            native_url_for(base, &anthropic),
            "https://opencode.ai/inference/go/anthropic/v1/messages"
        );
        assert_eq!(
            native_url_for(base, &responses),
            "https://opencode.ai/inference/go/openai/v1/responses"
        );
        assert_eq!(
            native_url_for(base, &chat),
            "https://opencode.ai/inference/go/openai/v1/chat/completions"
        );
        // Trailing slash on the base, and a base without the suffix
        // (inference_root leaves it unchanged), both compose.
        assert_eq!(
            native_url_for("https://opencode.ai/inference/go/openai/v1/", &anthropic),
            "https://opencode.ai/inference/go/anthropic/v1/messages"
        );
        assert_eq!(
            native_url_for("https://example.com/custom", &anthropic),
            "https://example.com/custom/anthropic/v1/messages"
        );
    }

    #[test]
    fn build_native_headers_adds_anthropic_version_only_for_anthropic() {
        let anthropic = model_with(json!({ "api": "anthropic" }), BTreeMap::new());
        let responses = model_with(json!({ "api": "responses" }), BTreeMap::new());
        let chat = model_with(Value::Null, BTreeMap::new());
        let provider = provider(Some("test-key"), None);

        let headers = provider.build_native_headers(&anthropic, "ses_1", &[]);
        // Go key stays Bearer; never Anthropic's x-api-key.
        assert_eq!(header_value(&headers, "Authorization"), Some("Bearer test-key"));
        assert_eq!(header_value(&headers, "x-api-key"), None);
        assert_eq!(header_value(&headers, "anthropic-version"), Some("2023-06-01"));

        for model in [&responses, &chat] {
            let headers = provider.build_native_headers(model, "ses_1", &[]);
            assert_eq!(header_value(&headers, "Authorization"), Some("Bearer test-key"));
            assert_eq!(header_value(&headers, "anthropic-version"), None);
        }
    }

    #[test]
    fn build_headers_trace_replaces_model_traceparent_and_native_inherits() {
        // Model config carries a stale traceparent; inbound trace pairs
        // must win (single entry, not a duplicate) on both the chat
        // `build_headers` path and the native (Anthropic) path.
        let model = model_with(
            json!({ "api": "anthropic" }),
            BTreeMap::from([("traceparent".to_string(), "00-stale-01".to_string())]),
        );
        let trace = vec![
            (
                "traceparent".to_string(),
                "00-11111111111111111111111111111111-2222222222222222-01".to_string(),
            ),
            ("tracestate".to_string(), "vendor=value".to_string()),
        ];
        let provider = provider(Some("test-key"), None);

        for headers in [
            provider.build_headers(&model, "ses_1", &trace),
            provider.build_native_headers(&model, "ses_1", &trace),
        ] {
            assert_eq!(
                header_value(&headers, "traceparent"),
                Some("00-11111111111111111111111111111111-2222222222222222-01")
            );
            assert_eq!(header_value(&headers, "tracestate"), Some("vendor=value"));
            assert_eq!(
                headers.iter().filter(|(name, _)| name.eq_ignore_ascii_case("traceparent")).count(),
                1,
                "traceparent must appear exactly once: {headers:?}"
            );
        }
        // Free helper stays trace-agnostic: no trace pairs, and here it
        // still carries only the model-configured stale value.
        let free = build_headers(&model, "ses_1");
        assert_eq!(header_value(&free, "tracestate"), None);
    }

    #[test]
    fn build_body_drops_native_api_hints() {
        let model = model_with(
            json!({
                "temperature": 0.7,
                "api": "anthropic",
                "package": "@opencode/ai/providers/anthropic",
                "nativeApi": "anthropic",
            }),
            BTreeMap::new(),
        );

        let body = build_body(&model, &[], &[]).expect("body builds");

        assert_eq!(body["temperature"], json!(0.7));
        // Hints are provider config, not OpenAI request parameters.
        assert!(body.get("api").is_none());
        assert!(body.get("package").is_none());
        assert!(body.get("nativeApi").is_none());
    }

    /// One-shot fake HTTP server on an ephemeral port: captures the
    /// raw request (before responding, so assertions after the client
    /// call see it) and replies with a canned status/body.
    struct FakeServer {
        base_url: String,
        captured_request: Arc<Mutex<String>>,
    }

    impl FakeServer {
        fn captured(&self) -> String {
            self.captured_request.lock().expect("capture lock").clone()
        }

        fn captured_header(&self, name: &str) -> Option<String> {
            header_from_request(&self.captured(), name)
        }

        fn captured_body(&self) -> Value {
            let captured = self.captured();
            let body = captured.split("\r\n\r\n").nth(1).unwrap_or("");
            serde_json::from_str(body).expect("captured request body is JSON")
        }
    }

    fn header_from_request(request: &str, name: &str) -> Option<String> {
        request.lines().skip(1).find_map(|line| {
            let (existing, value) = line.split_once(':')?;
            existing.trim().eq_ignore_ascii_case(name).then(|| value.trim().to_owned())
        })
    }

    fn find_header_end(buffer: &[u8]) -> Option<usize> {
        buffer.windows(4).position(|window| window == &b"\r\n\r\n"[..])
    }

    fn content_length(header_block: &[u8]) -> usize {
        let text = String::from_utf8_lossy(header_block);
        for line in text.lines() {
            if let Some((name, value)) = line.split_once(':') {
                if name.trim().eq_ignore_ascii_case("content-length") {
                    return value.trim().parse().unwrap_or(0);
                }
            }
        }
        0
    }

    fn spawn_fake_server(status: u16, reason: &str, body: String) -> FakeServer {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("bind fake server");
        let port = listener.local_addr().expect("fake server addr").port();
        let captured_request = Arc::new(Mutex::new(String::new()));
        let captured_for_thread = Arc::clone(&captured_request);
        let reason = reason.to_owned();
        std::thread::spawn(move || {
            let Ok((mut stream, _)) = listener.accept() else {
                return;
            };
            let _ = stream.set_read_timeout(Some(Duration::from_millis(500)));
            let mut request = Vec::new();
            let mut chunk = [0u8; 4096];
            loop {
                if let Some(header_end) = find_header_end(&request) {
                    if request.len() >= header_end + 4 + content_length(&request[..header_end]) {
                        break;
                    }
                }
                match stream.read(&mut chunk) {
                    Ok(0) | Err(_) => break,
                    Ok(read) => request.extend_from_slice(&chunk[..read]),
                }
            }
            if let Ok(mut slot) = captured_for_thread.lock() {
                *slot = String::from_utf8_lossy(&request).into_owned();
            }
            let response = format!(
                "HTTP/1.1 {status} {reason}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            );
            let _ = stream.write_all(response.as_bytes());
            let _ = stream.flush();
        });
        FakeServer {
            // `/openai/v1` suffix exercises inference_root stripping.
            base_url: format!("http://127.0.0.1:{port}/openai/v1"),
            captured_request,
        }
    }

    #[tokio::test]
    async fn fetch_models_parses_json_and_sends_bearer_without_session() {
        let server = spawn_fake_server(
            200,
            "OK",
            json!({
                "data": [
                    { "id": "muse-ember-1.1-free" },
                    { "id": "gpt-5" },
                ],
            })
            .to_string(),
        );
        let provider = GoProvider::new(Some("test-key-models".into()), server.base_url.clone());

        let value = tokio::time::timeout(Duration::from_secs(2), provider.fetch_models())
            .await
            .expect("fetch_models timed out")
            .expect("fetch_models succeeds");

        assert_eq!(value["data"][0]["id"], json!("muse-ember-1.1-free"));
        assert_eq!(value["data"][1]["id"], json!("gpt-5"));
        assert_eq!(value["data"].as_array().map(Vec::len), Some(2));
        let captured = server.captured();
        assert!(captured.starts_with("GET /v1/models"), "request: {captured}");
        assert_eq!(server.captured_header("Authorization").as_deref(), Some("Bearer test-key-models"));
        // Current behaviour: non-chat GETs use `request_headers`, which
        // carries no session header (only chat requests send one).
        assert_eq!(server.captured_header("x-opencode-session"), None);
    }

    #[tokio::test]
    async fn fetch_usage_parses_meters() {
        let server = spawn_fake_server(
            200,
            "OK",
            json!({
                "usage": {
                    "meters": {
                        "rolling": { "status": "ok", "percent": 12.5, "resetsAt": "2026-12-12T00:00:00Z" },
                        "weekly": { "status": "ok", "percent": 40.0, "resetsAt": "2026-12-14T00:00:00Z" },
                        "monthly": { "status": "rate-limited", "percent": 99.0, "resetsAt": "2027-01-01T00:00:00Z" },
                    },
                },
            })
            .to_string(),
        );
        let provider = GoProvider::new(Some("test-key-usage".into()), server.base_url.clone());

        let value = tokio::time::timeout(Duration::from_secs(2), provider.fetch_usage())
            .await
            .expect("fetch_usage timed out")
            .expect("fetch_usage succeeds");

        let meters = &value["usage"]["meters"];
        assert_eq!(meters["rolling"]["status"], json!("ok"));
        assert_eq!(meters["rolling"]["percent"].as_f64(), Some(12.5));
        assert_eq!(meters["weekly"]["status"], json!("ok"));
        assert_eq!(meters["weekly"]["percent"].as_f64(), Some(40.0));
        assert_eq!(meters["monthly"]["status"], json!("rate-limited"));
        assert_eq!(meters["monthly"]["percent"].as_f64(), Some(99.0));
        let captured = server.captured();
        assert!(captured.starts_with("GET /v1/usage"), "request: {captured}");
        assert_eq!(server.captured_header("Authorization").as_deref(), Some("Bearer test-key-usage"));
        assert_eq!(server.captured_header("x-opencode-session"), None);
    }

    #[tokio::test]
    async fn fetch_models_401_error_surfaces_status_without_leaking_key() {
        let server = spawn_fake_server(401, "Unauthorized", json!({ "error": "unauthorized" }).to_string());
        let secret = "test-key-401-do-not-leak";
        let provider = GoProvider::new(Some(secret.to_owned()), server.base_url.clone());

        let err = tokio::time::timeout(Duration::from_secs(2), provider.fetch_models())
            .await
            .expect("fetch_models timed out")
            .expect_err("401 must fail");
        let message = format!("{err:#}");

        assert!(message.contains("401"), "error: {message}");
        assert!(message.contains("unauthorized"), "error: {message}");
        assert!(!message.contains(secret), "error leaked key: {message}");
        assert!(!message.contains("Bearer"), "error leaked auth: {message}");
        // The key really was sent, so the leak assertions above bite.
        let expected_auth = format!("Bearer {secret}");
        assert_eq!(server.captured_header("Authorization").as_deref(), Some(expected_auth.as_str()));
    }

    #[tokio::test]
    async fn chat_stream_429_error_includes_truncated_body() {
        let long_body = format!("rate-limited-{}", "x".repeat(2_000));
        let server = spawn_fake_server(429, "Too Many Requests", long_body.clone());
        let provider = GoProvider::new(Some("test-key-chat-429".into()), server.base_url.clone()).with_retry_policy(no_retry());
        let model = model_with(Value::Null, BTreeMap::new());
        let messages = [ChatMessage::text("user", "hi")];

        let err = match tokio::time::timeout(
            Duration::from_secs(2),
            provider.stream_chat(&model, &messages, &[], "ses_chat_429", &[]),
        )
        .await
        .expect("chat request timed out")
        {
            Ok(_) => panic!("429 must fail"),
            Err(err) => err,
        };
        let message = format!("{err:#}");

        assert!(message.contains("429"), "error: {message}");
        assert!(!message.contains(&long_body), "full body leaked into error");
        assert!(!message.contains(&"x".repeat(600)), "body not truncated: {message}");
        // `truncate_body(.., 512)` keeps at most 512 chars of body,
        // plus a trailing ellipsis marker when it cuts.
        let truncated = message.rsplit(": ").next().expect("body after status");
        let truncated_content = truncated.trim_end_matches('…');
        assert!(
            truncated_content.chars().count() <= 512,
            "truncated body too long ({} chars): {truncated}",
            truncated_content.chars().count()
        );
        assert_eq!(truncated_content.chars().count(), 512);
        assert!(truncated.ends_with('…'), "truncated body: {truncated}");
        assert!(truncated.starts_with("rate-limited-"), "truncated body: {truncated}");
        // Unlike the GETs above, chat does send the session header.
        let captured = server.captured();
        assert!(captured.starts_with("POST /openai/v1/chat/completions"), "request: {captured}");
        assert_eq!(server.captured_header("Authorization").as_deref(), Some("Bearer test-key-chat-429"));
        assert_eq!(server.captured_header("x-opencode-session").as_deref(), Some("ses_chat_429"));
    }

    /// Run `stream_chat` against a fake server and collect the full
    /// event stream (both awaits bounded so a wedged stream fails the
    /// test instead of hanging it).
    async fn collect_go_stream(
        provider: &GoProvider,
        model: &ModelInfo,
        messages: &[ChatMessage],
        tools: &[ToolDef],
        session_id: &str,
        trace_headers: &[(String, String)],
    ) -> Vec<StreamEvent> {
        use futures_util::StreamExt as _;
        let mut stream = tokio::time::timeout(
            Duration::from_secs(2),
            provider.stream_chat(model, messages, tools, session_id, trace_headers),
        )
        .await
        .expect("go stream_chat timed out")
        .expect("go stream_chat succeeds");
        let results = tokio::time::timeout(Duration::from_secs(2), async move {
            let mut out = Vec::new();
            while let Some(event) = stream.next().await {
                out.push(event);
            }
            out
        })
        .await
        .expect("go stream collect timed out");
        parser_events(results)
    }

    fn stream_text(events: &[StreamEvent]) -> String {
        events
            .iter()
            .filter_map(|event| match event {
                StreamEvent::TextDelta(text) => Some(text.as_str()),
                _ => None,
            })
            .collect()
    }

    #[tokio::test]
    async fn anthropic_hint_posts_messages_path_headers_and_translated_body() {
        let sse = concat!(
            "data: {\"type\":\"message_start\",\"message\":{\"usage\":{\"input_tokens\":10,\"output_tokens\":1}}}\n",
            "data: {\"type\":\"content_block_delta\",\"index\":0,\"delta\":{\"type\":\"text_delta\",\"text\":\"Hel\"}}\n",
            "data: {\"type\":\"content_block_delta\",\"index\":0,\"delta\":{\"type\":\"text_delta\",\"text\":\"lo\"}}\n",
            "data: {\"type\":\"message_delta\",\"delta\":{\"stop_reason\":\"end_turn\"},\"usage\":{\"output_tokens\":5}}\n",
            "data: {\"type\":\"message_stop\"}\n",
        );
        let server = spawn_fake_server(200, "OK", sse.to_owned());
        let provider = GoProvider::new(Some("test-key-anthropic".into()), server.base_url.clone());
        let model = model_with(json!({ "api": "anthropic" }), BTreeMap::new());
        let mut assistant = ChatMessage::text("assistant", "checking");
        assistant.tool_calls = Some(json!([{
            "id": "toolu_1",
            "type": "function",
            "function": { "name": "get_weather", "arguments": "{\"location\":\"SF\"}" },
        }]));
        let mut tool_result = ChatMessage::text("tool", "sunny");
        tool_result.tool_call_id = Some("toolu_1".into());
        let messages = [
            ChatMessage::text("system", "be concise"),
            ChatMessage::text("user", "weather in SF?"),
            assistant,
            tool_result,
        ];
        let tools = [ToolDef {
            name: "get_weather".into(),
            description: "look something up".into(),
            parameters: json!({ "type": "object", "properties": { "location": { "type": "string" } }, "required": ["location"] }),
            freeform: None,
        }];

        let events = collect_go_stream(&provider, &model, &messages, &tools, "ses_anthropic", &[]).await;

        assert_eq!(stream_text(&events), "Hello");
        assert!(events.iter().any(|event| matches!(event, StreamEvent::Done { .. })));
        let captured = server.captured();
        assert!(captured.starts_with("POST /anthropic/v1/messages"), "request: {captured}");
        assert_eq!(
            server.captured_header("Authorization").as_deref(),
            Some("Bearer test-key-anthropic")
        );
        assert_eq!(server.captured_header("anthropic-version").as_deref(), Some("2023-06-01"));
        assert_eq!(server.captured_header("x-api-key"), None);
        assert_eq!(server.captured_header("x-opencode-session").as_deref(), Some("ses_anthropic"));

        let body = server.captured_body();
        assert_eq!(body["model"], json!("muse-ember-1.1-free"));
        assert_eq!(body["stream"], json!(true));
        assert_eq!(body["max_tokens"], json!(4096));
        // System is separate, never a chat message.
        assert_eq!(body["system"], json!("be concise"));
        let messages = body["messages"].as_array().expect("messages array");
        assert_eq!(messages.len(), 3);
        assert_eq!(messages[0]["role"], json!("user"));
        assert_eq!(messages[0]["content"][0], json!({ "type": "text", "text": "weather in SF?" }));
        assert_eq!(messages[1]["role"], json!("assistant"));
        assert_eq!(messages[1]["content"][0], json!({ "type": "text", "text": "checking" }));
        assert_eq!(
            messages[1]["content"][1],
            json!({ "type": "tool_use", "id": "toolu_1", "name": "get_weather", "input": { "location": "SF" } })
        );
        assert_eq!(messages[2]["role"], json!("user"));
        assert_eq!(
            messages[2]["content"][0],
            json!({ "type": "tool_result", "tool_use_id": "toolu_1", "content": "sunny" })
        );
        // Tools use the Messages `input_schema` shape, unwrapped.
        assert_eq!(body["tools"][0]["name"], json!("get_weather"));
        assert_eq!(body["tools"][0]["description"], json!("look something up"));
        assert_eq!(body["tools"][0]["input_schema"]["required"], json!(["location"]));
        assert!(body["tools"][0].get("parameters").is_none());
        assert!(body["tools"][0].get("function").is_none());
    }

    #[tokio::test]
    async fn responses_hint_posts_responses_path_and_parses_input_items() {
        let sse = concat!(
            "data: {\"type\":\"response.output_text.delta\",\"output_index\":0,\"delta\":\"Hel\"}\n",
            "data: {\"type\":\"response.output_text.delta\",\"output_index\":0,\"delta\":\"lo\"}\n",
            "data: {\"type\":\"response.completed\",\"response\":{\"id\":\"resp_1\",\"status\":\"completed\",\"output\":[],\"usage\":{\"input_tokens\":3,\"output_tokens\":2,\"total_tokens\":5}}}\n",
        );
        let server = spawn_fake_server(200, "OK", sse.to_owned());
        let provider = GoProvider::new(Some("test-key-responses".into()), server.base_url.clone());
        let model = model_with(json!({ "api": "responses" }), BTreeMap::new());
        let mut assistant = ChatMessage::text("assistant", "");
        assistant.tool_calls = Some(json!([{
            "id": "call_1",
            "type": "function",
            "function": { "name": "get_weather", "arguments": "{\"location\":\"SF\"}" },
        }]));
        let mut tool_result = ChatMessage::text("tool", "sunny");
        tool_result.tool_call_id = Some("call_1".into());
        let messages = [ChatMessage::text("user", "weather in SF?"), assistant, tool_result];
        let tools = [ToolDef {
            name: "get_weather".into(),
            description: "look something up".into(),
            parameters: json!({ "type": "object" }),
            freeform: None,
        }];

        let events = collect_go_stream(&provider, &model, &messages, &tools, "ses_responses", &[]).await;

        assert_eq!(stream_text(&events), "Hello");
        assert!(
            events
                .iter()
                .any(|event| matches!(event, StreamEvent::Done { finish_reason: Some(reason) } if reason == "stop"))
        );
        let captured = server.captured();
        assert!(captured.starts_with("POST /openai/v1/responses"), "request: {captured}");
        assert_eq!(
            server.captured_header("Authorization").as_deref(),
            Some("Bearer test-key-responses")
        );
        assert_eq!(server.captured_header("anthropic-version"), None);

        let body = server.captured_body();
        assert_eq!(body["model"], json!("muse-ember-1.1-free"));
        assert_eq!(body["stream"], json!(true));
        assert!(body.get("messages").is_none());
        let input = body["input"].as_array().expect("input array");
        assert_eq!(input.len(), 3);
        assert_eq!(input[0]["type"], json!("message"));
        assert_eq!(input[0]["role"], json!("user"));
        assert_eq!(input[0]["content"][0], json!({ "type": "input_text", "text": "weather in SF?" }));
        assert_eq!(input[1]["type"], json!("function_call"));
        assert_eq!(input[1]["call_id"], json!("call_1"));
        assert_eq!(input[1]["name"], json!("get_weather"));
        assert_eq!(input[1]["arguments"], json!("{\"location\":\"SF\"}"));
        assert_eq!(input[2]["type"], json!("function_call_output"));
        assert_eq!(input[2]["call_id"], json!("call_1"));
        assert_eq!(input[2]["output"], json!("sunny"));
        // Tools are flat Responses functions, no chat wrapper.
        assert_eq!(body["tools"][0]["type"], json!("function"));
        assert_eq!(body["tools"][0]["name"], json!("get_weather"));
        assert!(body["tools"][0].get("function").is_none());
    }

    #[tokio::test]
    async fn stream_chat_sends_trace_headers_replacing_model_traceparent() {
        let sse = "data: {\"choices\":[{\"delta\":{\"content\":\"hi\"},\"finish_reason\":\"stop\"}]}\n\ndata: [DONE]\n";
        let server = spawn_fake_server(200, "OK", sse.to_owned());
        let provider = GoProvider::new(Some("test-key-trace".into()), server.base_url.clone());
        // Stale per-model traceparent must lose to the inbound pair.
        let model = model_with(
            Value::Null,
            BTreeMap::from([("Traceparent".to_string(), "00-stale-01".to_string())]),
        );
        let messages = [ChatMessage::text("user", "hi")];
        let trace = vec![
            (
                "traceparent".to_string(),
                "00-11111111111111111111111111111111-2222222222222222-01".to_string(),
            ),
            ("tracestate".to_string(), "vendor=value".to_string()),
        ];

        let events = collect_go_stream(&provider, &model, &messages, &[], "ses_trace", &trace).await;

        assert_eq!(stream_text(&events), "hi");
        assert_eq!(
            server.captured_header("traceparent").as_deref(),
            Some("00-11111111111111111111111111111111-2222222222222222-01")
        );
        assert_eq!(server.captured_header("tracestate").as_deref(), Some("vendor=value"));
        let captured = server.captured();
        let traceparent_lines = captured
            .lines()
            .filter(|line| {
                line.split_once(':')
                    .is_some_and(|(name, _)| name.trim().eq_ignore_ascii_case("traceparent"))
            })
            .count();
        assert_eq!(traceparent_lines, 1, "traceparent sent exactly once: {captured}");
        assert!(!captured.contains("00-stale-01"), "stale model traceparent leaked: {captured}");
    }

    #[tokio::test]
    async fn default_hint_still_posts_translated_chat_completions() {
        let sse = concat!(
            "data: {\"choices\":[{\"delta\":{\"content\":\"Hel\"},\"finish_reason\":null}]}\n",
            "data: {\"choices\":[{\"delta\":{\"content\":\"lo\"},\"finish_reason\":\"stop\"}]}\n",
            "data: [DONE]\n",
        );
        let server = spawn_fake_server(200, "OK", sse.to_owned());
        let provider = GoProvider::new(Some("test-key-chat".into()), server.base_url.clone());
        let model = model_with(Value::Null, BTreeMap::new());
        let messages = [ChatMessage::text("user", "hi")];

        let events = collect_go_stream(&provider, &model, &messages, &[], "ses_chat", &[]).await;

        assert_eq!(stream_text(&events), "Hello");
        let captured = server.captured();
        assert!(captured.starts_with("POST /openai/v1/chat/completions"), "request: {captured}");
        assert_eq!(server.captured_header("Authorization").as_deref(), Some("Bearer test-key-chat"));
        assert_eq!(server.captured_header("anthropic-version"), None);
        let body = server.captured_body();
        assert_eq!(body["messages"][0]["content"], json!("hi"));
        assert_eq!(body["stream_options"], json!({ "include_usage": true }));
    }

    /// Collect a parser result that must carry no `Err` entries.
    fn parser_events(events: Vec<anyhow::Result<StreamEvent>>) -> Vec<StreamEvent> {
        events
            .into_iter()
            .collect::<anyhow::Result<Vec<StreamEvent>>>()
            .expect("parser yielded no error")
    }

    #[test]
    fn anthropic_message_start_emits_raw_usage_and_non_data_lines_are_ignored() {
        let events = parser_events(parse_anthropic_sse_line(
            r#"data: {"type":"message_start","message":{"id":"msg_01","type":"message","role":"assistant","model":"claude-test","content":[],"stop_reason":null,"stop_sequence":null,"usage":{"input_tokens":25,"cache_creation_input_tokens":0,"cache_read_input_tokens":0,"output_tokens":1}}}"#,
        ));
        assert_eq!(events.len(), 1);
        match &events[0] {
            StreamEvent::Usage(usage) => {
                assert_eq!(usage["input_tokens"], json!(25));
                assert_eq!(usage["output_tokens"], json!(1));
            }
            other => panic!("unexpected event: {other:?}"),
        }
        // `event:` lines only name the following payload; blank and
        // comment lines carry nothing.
        assert!(parse_anthropic_sse_line("event: message_start").is_empty());
        assert!(parse_anthropic_sse_line("").is_empty());
        assert!(parse_anthropic_sse_line(": keep-alive comment").is_empty());
    }

    #[test]
    fn anthropic_block_deltas_map_text_thinking_and_tool_json_by_index() {
        let mut events = Vec::new();
        events.extend(parse_anthropic_sse_line(
            r#"{"type":"content_block_start","index":0,"content_block":{"type":"thinking","thinking":"","signature":""}}"#,
        ));
        events.extend(parse_anthropic_sse_line(
            r#"{"type":"content_block_delta","index":0,"delta":{"type":"thinking_delta","thinking":"Plan "}}"#,
        ));
        events.extend(parse_anthropic_sse_line(
            r#"{"type":"content_block_start","index":1,"content_block":{"type":"text","text":""}}"#,
        ));
        events.extend(parse_anthropic_sse_line(
            r#"data: {"type":"content_block_delta","index":1,"delta":{"type":"text_delta","text":"Hello"}}"#,
        ));
        events.extend(parse_anthropic_sse_line(
            r#"{"type":"content_block_start","index":2,"content_block":{"type":"tool_use","id":"toolu_01","name":"get_weather","input":{}}}"#,
        ));
        events.extend(parse_anthropic_sse_line(
            r#"{"type":"content_block_delta","index":2,"delta":{"type":"input_json_delta","partial_json":"{\"location\":"}}"#,
        ));
        events.extend(parse_anthropic_sse_line(
            "event: content_block_delta\ndata: {\"type\":\"content_block_delta\",\"index\":2,\"delta\":{\"type\":\"input_json_delta\",\"partial_json\":\"\\\"SF\\\"}\"}}",
        ));
        // Signature deltas carry no displayable text.
        events.extend(parse_anthropic_sse_line(
            r#"{"type":"content_block_delta","index":0,"delta":{"type":"signature_delta","signature":"abc"}}"#,
        ));
        let events = parser_events(events);
        assert_eq!(events.len(), 5);
        assert!(matches!(&events[0], StreamEvent::ReasoningDelta(text) if text == "Plan "));
        assert!(matches!(&events[1], StreamEvent::TextDelta(text) if text == "Hello"));
        match &events[2] {
            StreamEvent::ToolCallDelta {
                index,
                id,
                name,
                args_delta,
            } => {
                assert_eq!(*index, 2);
                assert_eq!(id.as_deref(), Some("toolu_01"));
                assert_eq!(name.as_deref(), Some("get_weather"));
                assert!(args_delta.is_empty(), "initial {{}} input carries no args: {args_delta}");
            }
            other => panic!("unexpected event: {other:?}"),
        }
        match &events[3] {
            StreamEvent::ToolCallDelta {
                index,
                id,
                name,
                args_delta,
            } => {
                assert_eq!(*index, 2);
                assert_eq!(*id, None);
                assert_eq!(*name, None);
                assert_eq!(args_delta, "{\"location\":");
            }
            other => panic!("unexpected event: {other:?}"),
        }
        match &events[4] {
            StreamEvent::ToolCallDelta {
                index,
                id,
                name,
                args_delta,
            } => {
                assert_eq!(*index, 2);
                assert_eq!(*id, None);
                assert_eq!(*name, None);
                assert_eq!(args_delta, "\"SF\"}");
            }
            other => panic!("unexpected event: {other:?}"),
        }
    }

    #[test]
    fn anthropic_message_delta_emits_usage_then_done_and_message_stop_finishes() {
        let events = parser_events(parse_anthropic_sse_line(
            r#"{"type":"message_delta","delta":{"stop_reason":"tool_use","stop_sequence":null},"usage":{"output_tokens":42}}"#,
        ));
        assert_eq!(events.len(), 2);
        match &events[0] {
            StreamEvent::Usage(usage) => assert_eq!(usage["output_tokens"], json!(42)),
            other => panic!("unexpected event: {other:?}"),
        }
        assert!(matches!(&events[1], StreamEvent::Done { finish_reason: Some(reason) } if reason == "tool_calls"));

        let events = parser_events(parse_anthropic_sse_line(
            r#"{"type":"message_delta","delta":{"stop_reason":"end_turn","stop_sequence":null},"usage":{"output_tokens":3}}"#,
        ));
        assert!(matches!(&events[1], StreamEvent::Done { finish_reason: Some(reason) } if reason == "stop"));

        // No stop_reason yet: usage only, no `Done`.
        let events = parser_events(parse_anthropic_sse_line(
            r#"{"type":"message_delta","delta":{"stop_reason":null,"stop_sequence":null},"usage":{"output_tokens":7}}"#,
        ));
        assert_eq!(events.len(), 1);
        assert!(matches!(&events[0], StreamEvent::Usage(_)));

        let events = parser_events(parse_anthropic_sse_line(r#"{"type":"message_stop"}"#));
        assert!(matches!(&events[0], StreamEvent::Done { finish_reason: None }));

        assert!(parse_anthropic_sse_line(r#"{"type":"ping"}"#).is_empty());
        assert!(parse_anthropic_sse_line("event: ping\ndata: {\"type\":\"ping\"}").is_empty());
        assert!(parse_anthropic_sse_line(r#"{"type":"content_block_stop","index":0}"#).is_empty());
    }

    #[test]
    fn anthropic_error_and_malformed_payloads_are_single_errors() {
        let mut events = parse_anthropic_sse_line(r#"{"type":"error","error":{"type":"overloaded_error","message":"Overloaded"}}"#);
        assert_eq!(events.len(), 1);
        let message = format!("{:#}", events.pop().expect("one event").expect_err("error event"));
        assert!(message.contains("overloaded_error"), "error: {message}");
        assert!(message.contains("Overloaded"), "error: {message}");

        let mut events = parse_anthropic_sse_line("data: {not json");
        assert_eq!(events.len(), 1);
        assert!(events.pop().expect("one event").is_err());
    }

    #[test]
    fn responses_text_and_reasoning_deltas_map_to_text_and_reasoning() {
        let mut events = Vec::new();
        events.extend(parse_responses_sse_line(
            r#"{"type":"response.output_text.delta","item_id":"msg_1","output_index":0,"content_index":0,"delta":"Hel","sequence_number":2}"#,
        ));
        events.extend(parse_responses_sse_line(
            r#"data: {"type":"response.output_text.delta","item_id":"msg_1","output_index":0,"content_index":0,"delta":"lo","sequence_number":3}"#,
        ));
        events.extend(parse_responses_sse_line(
            r#"{"type":"response.reasoning_text.delta","item_id":"rs_1","output_index":0,"content_index":0,"delta":"thinking...","sequence_number":1}"#,
        ));
        events.extend(parse_responses_sse_line(
            r#"{"type":"response.reasoning_summary_text.delta","item_id":"rs_1","output_index":0,"summary_index":0,"delta":" summary","sequence_number":4}"#,
        ));
        let events = parser_events(events);
        assert_eq!(events.len(), 4);
        assert!(matches!(&events[0], StreamEvent::TextDelta(text) if text == "Hel"));
        assert!(matches!(&events[1], StreamEvent::TextDelta(text) if text == "lo"));
        assert!(matches!(&events[2], StreamEvent::ReasoningDelta(text) if text == "thinking..."));
        assert!(matches!(&events[3], StreamEvent::ReasoningDelta(text) if text == " summary"));
    }

    #[test]
    fn responses_function_call_added_and_argument_deltas_stitch_by_output_index() {
        let mut events = Vec::new();
        events.extend(parse_responses_sse_line(
            r#"{"type":"response.output_item.added","output_index":1,"item":{"id":"fc_123","type":"function_call","call_id":"call_123","name":"get_weather","arguments":"","status":"in_progress"}}"#,
        ));
        events.extend(parse_responses_sse_line(
            r#"{"type":"response.function_call_arguments.delta","item_id":"fc_123","output_index":1,"delta":"{\"location\":"}"#,
        ));
        events.extend(parse_responses_sse_line(
            "event: response.function_call_arguments.delta\ndata: {\"type\":\"response.function_call_arguments.delta\",\"item_id\":\"fc_123\",\"output_index\":1,\"delta\":\"\\\"SF\\\"}\"}",
        ));
        let events = parser_events(events);
        assert_eq!(events.len(), 3);
        match &events[0] {
            StreamEvent::ToolCallDelta {
                index,
                id,
                name,
                args_delta,
            } => {
                assert_eq!(*index, 1);
                assert_eq!(id.as_deref(), Some("call_123"));
                assert_eq!(name.as_deref(), Some("get_weather"));
                assert!(args_delta.is_empty(), "added arguments start empty: {args_delta}");
            }
            other => panic!("unexpected event: {other:?}"),
        }
        match &events[1] {
            StreamEvent::ToolCallDelta {
                index,
                id,
                name,
                args_delta,
            } => {
                assert_eq!(*index, 1);
                assert_eq!(*id, None);
                assert_eq!(*name, None);
                assert_eq!(args_delta, "{\"location\":");
            }
            other => panic!("unexpected event: {other:?}"),
        }
        match &events[2] {
            StreamEvent::ToolCallDelta {
                index,
                id,
                name,
                args_delta,
            } => {
                assert_eq!(*index, 1);
                assert_eq!(*id, None);
                assert_eq!(*name, None);
                assert_eq!(args_delta, "\"SF\"}");
            }
            other => panic!("unexpected event: {other:?}"),
        }
    }

    #[test]
    fn responses_completed_emits_usage_then_done_stop_tool_calls_or_length() {
        let events = parser_events(parse_responses_sse_line(
            r#"{"type":"response.completed","response":{"id":"resp_1","status":"completed","model":"gpt-test","output":[{"type":"message","id":"msg_1"}],"usage":{"input_tokens":10,"output_tokens":5,"total_tokens":15}}}"#,
        ));
        assert_eq!(events.len(), 2);
        match &events[0] {
            StreamEvent::Usage(usage) => assert_eq!(usage["total_tokens"], json!(15)),
            other => panic!("unexpected event: {other:?}"),
        }
        assert!(matches!(&events[1], StreamEvent::Done { finish_reason: Some(reason) } if reason == "stop"));

        let events = parser_events(parse_responses_sse_line(
            r#"{"type":"response.completed","response":{"id":"resp_2","status":"completed","output":[{"type":"function_call","call_id":"call_1","name":"get_weather","arguments":"{}"}],"usage":{"input_tokens":3,"output_tokens":2,"total_tokens":5}}}"#,
        ));
        assert_eq!(events.len(), 2);
        assert!(matches!(&events[1], StreamEvent::Done { finish_reason: Some(reason) } if reason == "tool_calls"));

        let events = parser_events(parse_responses_sse_line(
            r#"{"type":"response.completed","response":{"id":"resp_3","status":"incomplete","incomplete_details":{"reason":"max_output_tokens"},"output":[]}}"#,
        ));
        assert_eq!(events.len(), 1);
        assert!(matches!(&events[0], StreamEvent::Done { finish_reason: Some(reason) } if reason == "length"));
    }

    #[test]
    fn responses_done_variants_are_ignored_and_errors_surface() {
        // `*_done` payloads repeat the full text/arguments the deltas
        // already carried; lifecycle and metadata events carry nothing.
        for line in [
            r#"{"type":"response.created","response":{"id":"resp_1","status":"in_progress"}}"#,
            r#"{"type":"response.output_text.done","item_id":"msg_1","output_index":0,"content_index":0,"text":"Hello"}"#,
            r#"{"type":"response.function_call_arguments.done","item_id":"fc_1","output_index":0,"arguments":"{}"}"#,
            r#"{"type":"response.output_item.done","output_index":0,"item":{"type":"message","content":[{"type":"output_text","text":"Hello"}]}}"#,
            "event: response.output_text.delta",
            "",
        ] {
            assert!(parse_responses_sse_line(line).is_empty(), "line: {line}");
        }
        assert!(matches!(
            parser_events(parse_responses_sse_line("[DONE]")).as_slice(),
            [StreamEvent::Done { finish_reason: None }]
        ));

        let mut events =
            parse_responses_sse_line(r#"{"type":"error","code":"server_error","message":"boom","param":null,"sequence_number":9}"#);
        assert_eq!(events.len(), 1);
        let message = format!("{:#}", events.pop().expect("one event").expect_err("error event"));
        assert!(message.contains("server_error"), "error: {message}");
        assert!(message.contains("boom"), "error: {message}");

        let mut events = parse_responses_sse_line(
            r#"{"type":"response.failed","response":{"id":"resp_9","status":"failed","error":{"code":"rate_limit","message":"slow down"}}}"#,
        );
        assert_eq!(events.len(), 1);
        assert!(events.pop().expect("one event").is_err());

        let mut events = parse_responses_sse_line("data: {oops");
        assert_eq!(events.len(), 1);
        assert!(events.pop().expect("one event").is_err());
    }

    #[test]
    fn transcription_multipart_builder_layout_and_name_helpers() {
        let body = build_transcription_multipart("whisper-1", "clip.MP3", b"abc", "BOUNDARY");
        let expected = concat!(
            "--BOUNDARY\r\n",
            "Content-Disposition: form-data; name=\"file\"; filename=\"clip.MP3\"\r\n",
            "Content-Type: audio/mpeg\r\n",
            "\r\n",
            "abc\r\n",
            "--BOUNDARY\r\n",
            "Content-Disposition: form-data; name=\"model\"\r\n",
            "\r\n",
            "whisper-1\r\n",
            "--BOUNDARY--\r\n",
        );
        assert_eq!(body, expected.as_bytes());
        assert_eq!(audio_file_name("/tmp/a/b/clip.wav"), "clip.wav");
        assert_eq!(audio_file_name("C:\\media\\clip.flac"), "clip.flac");
        assert_eq!(audio_file_name("/tmp/a/b/"), "b");
        assert_eq!(audio_file_name(""), "audio");
        assert_eq!(audio_content_type("clip.WAV"), "audio/wav");
        assert_eq!(audio_content_type("clip.unknown"), "application/octet-stream");
        assert_eq!(audio_content_type("clip"), "application/octet-stream");
        assert_eq!(multipart_file_name("a\"b\\c.wav"), "a_b_c.wav");
    }

    #[tokio::test]
    async fn transcribe_posts_manual_multipart_file_and_model_fields() {
        let server = spawn_fake_server(200, "OK", json!({ "text": "hello world", "language": "en" }).to_string());
        let provider = GoProvider::new(Some("test-key-transcribe".into()), server.base_url.clone());
        let audio_path = std::env::temp_dir().join(format!("opencode-go-transcribe-test-{}.wav", std::process::id()));
        std::fs::write(&audio_path, b"fake-wav-bytes").expect("write audio fixture");
        let audio_path_str = audio_path.to_string_lossy().into_owned();

        let value = tokio::time::timeout(Duration::from_secs(2), provider.transcribe("whisper-1", &audio_path_str))
            .await
            .expect("transcribe timed out")
            .expect("transcribe succeeds");
        let _ = std::fs::remove_file(&audio_path);

        assert_eq!(value["text"], json!("hello world"));
        assert_eq!(value["language"], json!("en"));
        let captured = server.captured();
        assert!(captured.starts_with("POST /openai/v1/audio/transcriptions"), "request: {captured}");
        assert_eq!(
            server.captured_header("Authorization").as_deref(),
            Some("Bearer test-key-transcribe")
        );
        let content_type = server.captured_header("Content-Type").expect("content type present");
        let boundary = content_type
            .strip_prefix("multipart/form-data; boundary=")
            .expect("multipart content type with boundary");
        assert!(!boundary.is_empty(), "request: {captured}");
        let expected_name = format!("opencode-go-transcribe-test-{}.wav", std::process::id());
        assert!(
            captured.contains(&format!(
                "--{boundary}\r\nContent-Disposition: form-data; name=\"file\"; filename=\"{expected_name}\""
            )),
            "request: {captured}"
        );
        assert!(captured.contains("Content-Type: audio/wav"), "request: {captured}");
        assert!(captured.contains("\r\n\r\nfake-wav-bytes\r\n"), "request: {captured}");
        assert!(captured.contains("name=\"model\"\r\n\r\nwhisper-1\r\n"), "request: {captured}");
        assert!(captured.contains(&format!("--{boundary}--\r\n")), "request: {captured}");
    }

    #[tokio::test]
    async fn embed_posts_model_and_input_and_parses_embedding_vectors() {
        let server = spawn_fake_server(
            200,
            "OK",
            json!({
                "object": "list",
                "model": "text-embedding-3-small",
                "data": [
                    { "object": "embedding", "index": 0, "embedding": [0.1, 0.2, 0.3] },
                    { "object": "embedding", "index": 1, "embedding": [0.4, 0.5, 0.6] },
                ],
                "usage": { "prompt_tokens": 2, "total_tokens": 2 },
            })
            .to_string(),
        );
        let provider = GoProvider::new(Some("test-key-embed".into()), server.base_url.clone());
        let input = ["hello world".to_owned(), "goodbye".to_owned()];

        let value = tokio::time::timeout(Duration::from_secs(2), provider.embed("text-embedding-3-small", &input))
            .await
            .expect("embed timed out")
            .expect("embed succeeds");

        assert_eq!(value["model"], json!("text-embedding-3-small"));
        let first = value["data"][0]["embedding"].as_array().expect("first embedding array");
        assert_eq!(first.len(), 3);
        assert_eq!(first[0].as_f64(), Some(0.1));
        assert_eq!(first[1].as_f64(), Some(0.2));
        assert_eq!(first[2].as_f64(), Some(0.3));
        assert_eq!(value["data"][1]["embedding"][2].as_f64(), Some(0.6));
        assert_eq!(value["usage"]["total_tokens"], json!(2));

        let captured = server.captured();
        assert!(captured.starts_with("POST /openai/v1/embeddings"), "request: {captured}");
        assert_eq!(server.captured_header("Authorization").as_deref(), Some("Bearer test-key-embed"));
        let body = server.captured_body();
        assert_eq!(body["model"], json!("text-embedding-3-small"));
        assert_eq!(body["input"], json!(["hello world", "goodbye"]));
    }

    #[tokio::test]
    async fn speech_posts_model_input_voice_and_returns_raw_bytes() {
        let server = spawn_fake_server(200, "OK", "fake-mp3-bytes".to_owned());
        let provider = GoProvider::new(Some("test-key-speech".into()), server.base_url.clone());

        let bytes = tokio::time::timeout(Duration::from_secs(2), provider.speech("tts-1", "Say hello", "alloy"))
            .await
            .expect("speech timed out")
            .expect("speech succeeds");

        assert_eq!(bytes.as_slice(), b"fake-mp3-bytes".as_slice());
        let captured = server.captured();
        assert!(captured.starts_with("POST /openai/v1/audio/speech"), "request: {captured}");
        assert_eq!(server.captured_header("Authorization").as_deref(), Some("Bearer test-key-speech"));
        let body = server.captured_body();
        assert_eq!(body["model"], json!("tts-1"));
        assert_eq!(body["input"], json!("Say hello"));
        assert_eq!(body["voice"], json!("alloy"));
    }

    #[tokio::test]
    async fn transcribe_missing_file_and_embed_without_key_fail_before_request() {
        let provider = GoProvider::new(Some("test-key-transcribe-missing".into()), "http://127.0.0.1:9/openai/v1");
        let missing = std::env::temp_dir().join(format!("opencode-go-missing-{}.wav", std::process::id()));
        let missing_str = missing.to_string_lossy().into_owned();
        let err = provider
            .transcribe("whisper-1", &missing_str)
            .await
            .expect_err("missing audio file must fail");
        let message = format!("{err:#}");
        assert!(message.contains("failed to read audio file"), "error: {message}");
        assert!(!message.contains("test-key-transcribe-missing"), "error leaked key: {message}");

        let provider = GoProvider::new(None, "http://127.0.0.1:9/openai/v1");
        let err = provider
            .embed("text-embedding-3-small", &["hi".to_owned()])
            .await
            .expect_err("missing API key must fail");
        assert_eq!(format!("{err:#}"), "OPENCODE_API_KEY not set");
    }

    #[test]
    fn build_systemone_body_shape_is_model_state_questions_verbatim() {
        let questions = json!([{ "id": "q1", "question": "Ship it?", "options": ["yes", "no"] }]);

        let body = build_systemone_body("systemone-1", "state-abc", &questions);

        assert_eq!(
            body,
            json!({ "model": "systemone-1", "state": "state-abc", "questions": questions })
        );
        assert_eq!(body.as_object().map(Map::len), Some(3));
    }

    #[tokio::test]
    async fn decisions_systemone_posts_without_session_header_and_parses_reply_passthrough() {
        let reply = json!({
            "model": "systemone-1",
            "decisions": [{ "id": "q1", "answer": "yes", "confidence": 0.9 }],
            "usage": { "total_tokens": 42 },
        });
        let server = spawn_fake_server(200, "OK", reply.to_string());
        let mut provider = GoProvider::new(Some("test-key-systemone".into()), server.base_url.clone());
        provider.org_id = Some("org_systemone".into());
        let questions = json!([{ "id": "q1", "question": "Ship it?", "options": ["yes", "no"] }]);

        let value = tokio::time::timeout(
            Duration::from_secs(2),
            provider.decisions_systemone("systemone-1", "state-abc", &questions),
        )
        .await
        .expect("decisions_systemone timed out")
        .expect("decisions_systemone succeeds");

        // Reply passthrough: decoded verbatim, nothing added or dropped.
        assert_eq!(value, reply);
        let captured = server.captured();
        assert!(captured.starts_with("POST /systemone/v1/systemone"), "request: {captured}");
        assert_eq!(
            server.captured_header("Authorization").as_deref(),
            Some("Bearer test-key-systemone")
        );
        let user_agent = server.captured_header("User-Agent").expect("user agent present");
        assert!(user_agent.starts_with("opencode-rust/"), "user agent: {user_agent}");
        assert_eq!(server.captured_header("x-opencode-org-id").as_deref(), Some("org_systemone"));
        // Decision models need no session header (Go docs).
        assert_eq!(server.captured_header("x-opencode-session"), None);
        let body = server.captured_body();
        assert_eq!(body, build_systemone_body("systemone-1", "state-abc", &questions));
        assert_eq!(body["model"], json!("systemone-1"));
        assert_eq!(body["state"], json!("state-abc"));
        assert_eq!(body["questions"], questions);
    }

    #[tokio::test]
    async fn decisions_systemone_error_truncates_body_without_leaking_key() {
        let long_body = format!("systemone-failed-{}", "x".repeat(2_000));
        let server = spawn_fake_server(500, "Internal Server Error", long_body.clone());
        let secret = "test-key-systemone-error-do-not-leak";
        let provider = GoProvider::new(Some(secret.to_owned()), server.base_url.clone()).with_retry_policy(no_retry());
        let questions = json!([{ "id": "q1", "question": "Ship it?" }]);

        let err = tokio::time::timeout(
            Duration::from_secs(2),
            provider.decisions_systemone("systemone-1", "state-abc", &questions),
        )
        .await
        .expect("decisions_systemone timed out")
        .expect_err("500 must fail");
        let message = format!("{err:#}");

        assert!(message.contains("500"), "error: {message}");
        assert!(!message.contains(&long_body), "full body leaked into error");
        assert!(!message.contains(&"x".repeat(600)), "body not truncated: {message}");
        assert!(!message.contains(secret), "error leaked key: {message}");
        let truncated = message.rsplit(": ").next().expect("body after status");
        let truncated_content = truncated.trim_end_matches('…');
        assert_eq!(truncated_content.chars().count(), 512);
        assert!(truncated.ends_with('…'), "truncated body: {truncated}");
        // No session header is sent on the error path either.
        assert_eq!(server.captured_header("x-opencode-session"), None);
    }

    #[test]
    fn voice_live_sessions_url_rewrites_go_root_onto_zen_hosted_path() {
        // Upstream hosted GPT-Live lives on the Zen inference host, not
        // under the Go inference root.
        assert_eq!(
            voice_live_sessions_url("https://opencode.ai/inference/go/openai/v1"),
            "https://opencode.ai/inference/openai/v1/live/sessions"
        );
        assert_eq!(
            voice_live_sessions_url("https://opencode.ai/inference/openai/v1"),
            "https://opencode.ai/inference/openai/v1/live/sessions"
        );
        assert_eq!(
            voice_live_sessions_url("http://127.0.0.1:9/openai/v1/"),
            "http://127.0.0.1:9/openai/v1/live/sessions"
        );
    }

    #[test]
    fn build_voice_session_body_forces_model_into_session_object() {
        let body = build_voice_session_body("gpt-live-1", Some(&json!({ "voice": "marin", "model": "stale" })), "v=0");
        assert_eq!(
            body,
            json!({
                "session": { "voice": "marin", "model": "gpt-live-1" },
                "transport": { "type": "webrtc", "sdp": "v=0" },
            })
        );
        // A missing/non-object session starts from just the model.
        let non_object = json!("nope");
        for session in [None, Some(&non_object)] {
            assert_eq!(
                build_voice_session_body("gpt-live-1", session, "v=0")["session"],
                json!({ "model": "gpt-live-1" })
            );
        }
    }

    #[tokio::test]
    async fn voice_session_posts_sdp_offer_and_returns_answer_passthrough() {
        let reply = json!({
            "session": { "id": "sess_1" },
            "transport": { "type": "webrtc", "sdp": "v=0\r\no=answer\r\n" },
        });
        let server = spawn_fake_server(200, "OK", reply.to_string());
        let mut provider = GoProvider::new(Some("test-key-voice".into()), server.base_url.clone());
        provider.org_id = Some("org_voice".into());

        let value = tokio::time::timeout(Duration::from_secs(2), provider.voice_session("v=0 offer"))
            .await
            .expect("voice_session timed out")
            .expect("voice_session succeeds");

        assert_eq!(value, reply);
        let captured = server.captured();
        assert!(captured.starts_with("POST /openai/v1/live/sessions"), "request: {captured}");
        assert_eq!(server.captured_header("Authorization").as_deref(), Some("Bearer test-key-voice"));
        assert_eq!(server.captured_header("x-opencode-org-id").as_deref(), Some("org_voice"));
        assert_eq!(server.captured_header("x-opencode-session"), None);
        assert_eq!(
            server.captured_body(),
            build_voice_session_body(VOICE_LIVE_MODEL, None, "v=0 offer")
        );
    }

    #[tokio::test]
    async fn voice_session_403_surfaces_status_without_leaking_key() {
        let server = spawn_fake_server(
            403,
            "Forbidden",
            json!({ "error": { "type": "permission_error", "message": "no live access" } }).to_string(),
        );
        let secret = "test-key-voice-live-do-not-leak";
        let provider = GoProvider::new(Some(secret.to_owned()), server.base_url.clone());

        let err = tokio::time::timeout(Duration::from_secs(2), provider.voice_session("v=0 offer"))
            .await
            .expect("voice_session timed out")
            .expect_err("403 must fail");
        let message = format!("{err:#}");

        assert!(message.contains("403"), "error: {message}");
        assert!(message.contains("permission_error"), "error: {message}");
        assert!(!message.contains(secret), "error leaked key: {message}");
        assert!(!message.contains("Bearer"), "error leaked auth: {message}");
        // The key really was sent, so the leak assertions above bite.
        let expected_auth = format!("Bearer {secret}");
        assert_eq!(server.captured_header("Authorization").as_deref(), Some(expected_auth.as_str()));
    }

    #[tokio::test]
    async fn voice_session_rejects_empty_inputs_and_missing_key_before_request() {
        let provider = GoProvider::new(Some("test-key-voice-empty".into()), "http://127.0.0.1:9/openai/v1");
        let err = provider.voice_session("  ").await.expect_err("empty sdp must fail");
        assert!(format!("{err:#}").contains("sdp offer is empty"), "error: {err:#}");
        let err = provider
            .voice_session_for(" ", None, "v=0")
            .await
            .expect_err("empty model must fail");
        assert!(format!("{err:#}").contains("model is empty"), "error: {err:#}");

        let no_key = GoProvider::new(None, "http://127.0.0.1:9/openai/v1");
        let err = no_key.voice_session("v=0").await.expect_err("missing key must fail");
        assert_eq!(format!("{err:#}"), "OPENCODE_API_KEY not set");
    }

    #[tokio::test]
    async fn active_integration_credential_overrides_config_and_updates_immediately() {
        let _guard = crate::providers::lock_credential_tests();
        let model = model_with(Value::Null, BTreeMap::new());
        let messages = [ChatMessage::text("user", "hi")];
        let sse = "data: {\"choices\":[{\"delta\":{\"content\":\"hi\"},\"finish_reason\":\"stop\"}]}\n\ndata: [DONE]\n";

        let mut provider = GoProvider::from_env().with_registry_credentials();
        provider.api_key = Some("config-go-key".into());
        provider.org_id = None;
        provider.retry = no_retry();

        // 1. Active key credential for integration `opencode` overrides the
        // configured/env key.
        let server1 = spawn_fake_server(200, "OK", sse.to_owned());
        provider.base_url = server1.base_url.clone();
        crate::providers::apply_active_credentials(&[json!({
            "id": "cred_go_1",
            "integrationID": "opencode",
            "label": "one",
            "active": true,
            "value": {"type": "key", "key": "active-go-key-1"}
        })]);
        let events = collect_go_stream(&provider, &model, &messages, &[], "ses_go_cred_1", &[]).await;
        assert_eq!(stream_text(&events), "hi");
        assert_eq!(server1.captured_header("Authorization").as_deref(), Some("Bearer active-go-key-1"));

        // 2. Switching credentials updates the next request; the
        // `opencode-go` integration alias also maps to this provider.
        let server2 = spawn_fake_server(200, "OK", sse.to_owned());
        provider.base_url = server2.base_url.clone();
        crate::providers::apply_active_credentials(&[json!({
            "id": "cred_go_2",
            "integrationID": "opencode-go",
            "label": "two",
            "active": true,
            "value": {"type": "key", "key": "active-go-key-2"}
        })]);
        let _ = collect_go_stream(&provider, &model, &messages, &[], "ses_go_cred_2", &[]).await;
        assert_eq!(server2.captured_header("Authorization").as_deref(), Some("Bearer active-go-key-2"));

        // 3. Deleting/clearing the active credential falls back to config.
        let server3 = spawn_fake_server(200, "OK", sse.to_owned());
        provider.base_url = server3.base_url.clone();
        crate::providers::apply_active_credentials(&[]);
        let _ = collect_go_stream(&provider, &model, &messages, &[], "ses_go_cred_3", &[]).await;
        assert_eq!(server3.captured_header("Authorization").as_deref(), Some("Bearer config-go-key"));

        // 4. No key anywhere keeps the existing error.
        let no_key = GoProvider::new(None, "http://127.0.0.1:9/openai/v1");
        let err = match no_key.stream_chat(&model, &messages, &[], "ses_go_cred_none", &[]).await {
            Ok(_) => panic!("missing key must fail"),
            Err(err) => err,
        };
        assert!(err.to_string().contains("OPENCODE_API_KEY not set"), "{err}");

        // 5. Instance-local override works without the global map.
        provider.set_integration_credential(Some("instance-go-key".into()));
        assert_eq!(provider.resolved_api_key().as_deref(), Some("instance-go-key"));
        provider.set_integration_credential(None);
        assert_eq!(provider.resolved_api_key().as_deref(), Some("config-go-key"));
    }

    #[test]
    fn build_responses_body_encodes_freeform_patch_custom_tool_and_replays() {
        let mut model = model_with(json!({}), BTreeMap::new());
        model.capabilities = json!({"tools": true, "freeform": ["lark"]}).into();
        let grammar = "start: begin_patch hunk+ end_patch\n";
        let tool = ToolDef {
            name: "patch".into(),
            description: "Patch files".into(),
            parameters: json!({
                "type": "object",
                "properties": {"patchText": {"type": "string"}},
                "required": ["patchText"]
            }),
            freeform: Some(json!({"type": "lark", "grammar": grammar})),
        };
        let chat = build_body(&model, &[], std::slice::from_ref(&tool)).expect("chat body");
        assert_eq!(chat["tools"][0]["type"], json!("custom"));
        assert_eq!(chat["tools"][0]["custom"]["format"]["grammar"]["syntax"], json!("lark"));

        let messages = [
            ChatMessage {
                role: "assistant".into(),
                content: Some(json!(null)),
                tool_calls: Some(json!([{
                    "id": "call_1",
                    "type": "function",
                    "function": {"name": "patch", "arguments": "{\"patchText\":\"raw patch\"}"}
                }])),
                tool_call_id: None,
                name: None,
            },
            ChatMessage {
                role: "tool".into(),
                content: Some(json!("ok")),
                tool_calls: None,
                tool_call_id: Some("call_1".into()),
                name: Some("patch".into()),
            },
        ];
        let body = build_responses_body(&model, &messages, &[tool]).expect("responses body");
        assert_eq!(
            body["tools"],
            json!([{
                "type": "custom",
                "name": "patch",
                "description": "Patch files",
                "format": {"type": "grammar", "syntax": "lark", "definition": grammar}
            }])
        );
        assert_eq!(
            body["input"][0],
            json!({
                "type": "custom_tool_call",
                "call_id": "call_1",
                "name": "patch",
                "input": "raw patch",
                "status": "completed"
            })
        );
        assert_eq!(
            body["input"][1],
            json!({"type": "custom_tool_call_output", "call_id": "call_1", "output": "ok"})
        );
    }

    #[test]
    fn go_responses_custom_parser_streams_json_argument_fragments() {
        let mut parser = GoResponsesCustomParser::new(HashMap::from([("patch".to_string(), "patchText".to_string())]));
        let added = json!({
            "type": "response.output_item.added",
            "output_index": 0,
            "item": {
                "id": "ctc_1",
                "type": "custom_tool_call",
                "call_id": "call_1",
                "name": "patch",
                "input": ""
            }
        });
        let delta = json!({
            "type": "response.custom_tool_call_input.delta",
            "item_id": "ctc_1",
            "output_index": 0,
            "delta": "*** Begin Patch\n"
        });
        let done = json!({
            "type": "response.output_item.done",
            "output_index": 0,
            "item": {
                "id": "ctc_1",
                "type": "custom_tool_call",
                "call_id": "call_1",
                "name": "patch",
                "input": "*** Begin Patch\n"
            }
        });
        let completed = json!({"type": "response.completed", "response": {"id": "resp_1", "status": "completed"}});
        let chunk = format!("data: {added}\n\ndata: {delta}\n\ndata: {done}\n\ndata: {completed}\n\n");
        let events = parser.push_chunk(&chunk);
        let mut args = String::new();
        let mut saw_id = false;
        let mut saw_done = false;
        for event in events {
            match event.expect("event parses") {
                StreamEvent::ToolCallDelta { id, name, args_delta, .. } => {
                    if id.as_deref() == Some("call_1") && name.as_deref() == Some("patch") {
                        saw_id = true;
                    }
                    args.push_str(&args_delta);
                }
                StreamEvent::Done { .. } => saw_done = true,
                _ => {}
            }
        }
        assert!(saw_id, "custom call announces id/name");
        assert!(saw_done, "response completion yields Done");
        let parsed: Value = serde_json::from_str(&args).expect("closed JSON arguments");
        assert_eq!(parsed, json!({"patchText": "*** Begin Patch\n"}));
    }
}

impl GoProvider {
    /// Normalized SystemOne decisions: call
    /// [`GoProvider::decisions_systemone`], then normalize the reply
    /// to `{"answers": [...]}` (see `decisions_result_from_systemone_reply`).
    ///
    /// # Errors
    /// Propagates `decisions_systemone` errors (no API key, request
    /// failure, non-success status, or non-JSON body). Errors never
    /// contain the API key.
    #[allow(dead_code)]
    pub async fn decisions(&self, model: &str, state: &str, questions: &Value) -> anyhow::Result<Value> {
        let reply = self.decisions_systemone(model, state, questions).await?;
        Ok(decisions_result_from_systemone_reply(&reply, questions))
    }
}

/// `(name, type)` per question in `questions` (an array of
/// `{name, ...}` objects), in order; entries without a non-empty
/// string `name` are skipped. `type` is kept only when it names a
/// typed decision kind (`predicate`/`choice`/`score`/`error`).
#[allow(dead_code)]
fn decisions_question_specs(questions: &Value) -> Vec<(String, Option<String>)> {
    let Some(items) = questions.as_array() else {
        return Vec::new();
    };
    items
        .iter()
        .filter_map(|question| {
            let name = question
                .get("name")
                .and_then(Value::as_str)
                .filter(|name| !name.trim().is_empty())?;
            let kind = question.get("type").and_then(Value::as_str).and_then(|kind| {
                let kind = kind.trim().to_ascii_lowercase();
                matches!(kind.as_str(), "predicate" | "choice" | "score" | "error").then_some(kind)
            });
            Some((name.to_owned(), kind))
        })
        .collect()
}

/// One present map entry as an answer for `name`: object entries are
/// kept verbatim except a missing `name`/`type` is filled (type from
/// the question's declared kind, else inferred from a
/// `choice`/`score`/`probability` field); a bare number for a
/// predicate question becomes a clamped predicate answer; any other
/// value passes through as-is.
#[allow(dead_code)]
fn decisions_map_answer(entry: &Value, name: &str, question_type: Option<&str>) -> Value {
    match entry {
        Value::Object(obj) => {
            let mut answer = obj.clone();
            answer.entry("name".to_owned()).or_insert_with(|| Value::String(name.to_owned()));
            if !answer.contains_key("type") {
                let kind = question_type.map(ToOwned::to_owned).or_else(|| {
                    if obj.contains_key("choice") {
                        Some("choice".to_owned())
                    } else if obj.contains_key("score") {
                        Some("score".to_owned())
                    } else if obj.contains_key("probability") {
                        Some("predicate".to_owned())
                    } else {
                        None
                    }
                });
                if let Some(kind) = kind {
                    answer.insert("type".to_owned(), Value::String(kind));
                }
            }
            Value::Object(answer)
        }
        Value::Number(_) if question_type == Some("predicate") => {
            let probability = match entry.as_f64().filter(|probability| probability.is_finite()) {
                Some(probability) if (0.0..=1.0).contains(&probability) => entry.clone(),
                Some(probability) => json!(probability.clamp(0.0, 1.0)),
                None => entry.clone(),
            };
            json!({ "type": "predicate", "name": name, "probability": probability })
        }
        other => other.clone(),
    }
}

/// Normalize a SystemOne reply to `{"answers": [...]}`. Minimal
/// replica of the shape of `providers::decisions_result_from_reply`
/// (private in `mod.rs`, so not callable here): an `answers` array
/// (or a bare array reply) is wrapped verbatim as `{"answers": ...}`;
/// otherwise the reply — or its `answers` object — is read as a
/// name-to-answer map and converted in question order (names from
/// `questions`), with a missing entry becoming
/// `{"type": "error", "name": ..., "reason": "no_answer"}`. Unlike
/// the `mod.rs` original there is no strict typed validation:
/// present entries are kept as-is (see `decisions_map_answer`).
#[allow(dead_code)]
fn decisions_result_from_systemone_reply(reply: &Value, questions: &Value) -> Value {
    if let Some(answers) = reply.get("answers").and_then(Value::as_array) {
        return json!({ "answers": answers });
    }
    if let Some(answers) = reply.as_array() {
        return json!({ "answers": answers });
    }
    let source = reply
        .get("answers")
        .filter(|answers| answers.is_object())
        .and_then(Value::as_object)
        .or_else(|| reply.as_object());
    let answers = decisions_question_specs(questions)
        .iter()
        .map(|(name, kind)| match source.and_then(|map| map.get(name)) {
            Some(entry) => decisions_map_answer(entry, name, kind.as_deref()),
            None => json!({ "type": "error", "name": name, "reason": "no_answer" }),
        })
        .collect::<Vec<_>>();
    json!({ "answers": answers })
}

#[cfg(test)]
mod decisions_normalization_tests {
    use super::*;
    use std::io::{Read, Write};
    use std::time::Duration;

    /// One-shot fake HTTP server on an ephemeral port replying `200`
    /// with `body`; returns the base URL (with the `/openai/v1`
    /// suffix `decisions_systemone` strips via `inference_root`).
    fn spawn_fake_server(body: String) -> String {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("bind fake server");
        let port = listener.local_addr().expect("fake server addr").port();
        std::thread::spawn(move || {
            let Ok((mut stream, _)) = listener.accept() else {
                return;
            };
            let _ = stream.set_read_timeout(Some(Duration::from_millis(500)));
            let mut request = Vec::new();
            let mut chunk = [0u8; 4096];
            loop {
                if let Some(header_end) = request.windows(4).position(|window| window == &b"\r\n\r\n"[..]) {
                    let headers = String::from_utf8_lossy(&request[..header_end]);
                    let content_length = headers
                        .lines()
                        .find_map(|line| {
                            let (name, value) = line.split_once(':')?;
                            name.trim()
                                .eq_ignore_ascii_case("content-length")
                                .then_some(value.trim().parse::<usize>().unwrap_or(0))
                        })
                        .unwrap_or(0);
                    if request.len() >= header_end + 4 + content_length {
                        break;
                    }
                }
                match stream.read(&mut chunk) {
                    Ok(0) | Err(_) => break,
                    Ok(read) => request.extend_from_slice(&chunk[..read]),
                }
            }
            let response = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            );
            let _ = stream.write_all(response.as_bytes());
            let _ = stream.flush();
        });
        format!("http://127.0.0.1:{port}/openai/v1")
    }

    fn decisions_questions() -> Value {
        json!([
            { "type": "predicate", "name": "refund", "instructions": "Is this a refund request?" },
            { "type": "choice", "name": "channel", "instructions": "Which channel?", "choices": [{ "value": "phone" }, { "value": "email" }] },
            { "type": "predicate", "name": "urgent", "instructions": "Is it urgent?" },
        ])
    }

    #[tokio::test]
    async fn decisions_passes_through_systemone_answers_array() {
        let reply = json!({
            "answers": [
                { "type": "predicate", "name": "refund", "probability": 0.8 },
                { "type": "choice", "name": "channel", "choice": "email", "probabilities": [{ "value": "email", "probability": 1.0 }], "confidence": 0.9 },
            ],
            "usage": { "total_tokens": 42 },
        });
        let provider = GoProvider::new(Some("test-key-decisions-passthrough".into()), spawn_fake_server(reply.to_string()));

        let value = tokio::time::timeout(
            Duration::from_secs(2),
            provider.decisions("systemone-1", "state-abc", &decisions_questions()),
        )
        .await
        .expect("decisions timed out")
        .expect("decisions succeeds");

        // Answers array verbatim, wrapped as {answers}; other
        // top-level reply fields (usage) are dropped.
        assert_eq!(value, json!({ "answers": reply["answers"].clone() }));
    }

    #[tokio::test]
    async fn decisions_converts_name_map_in_question_order_with_no_answer_errors() {
        // Map order differs from question order on purpose; `urgent`
        // is absent. The `refund` entry omits type/name, which the
        // conversion fills from the question.
        let reply = json!({
            "channel": { "type": "choice", "name": "channel", "choice": "phone", "probabilities": [{ "value": "phone", "probability": 0.7 }, { "value": "email", "probability": 0.3 }], "confidence": 0.7 },
            "refund": { "probability": 0.9 },
        });
        let provider = GoProvider::new(Some("test-key-decisions-map".into()), spawn_fake_server(reply.to_string()));

        let value = tokio::time::timeout(
            Duration::from_secs(2),
            provider.decisions("systemone-1", "state-abc", &decisions_questions()),
        )
        .await
        .expect("decisions timed out")
        .expect("decisions succeeds");

        assert_eq!(
            value,
            json!({
                "answers": [
                    { "type": "predicate", "name": "refund", "probability": 0.9 },
                    { "type": "choice", "name": "channel", "choice": "phone", "probabilities": [{ "value": "phone", "probability": 0.7 }, { "value": "email", "probability": 0.3 }], "confidence": 0.7 },
                    { "type": "error", "name": "urgent", "reason": "no_answer" },
                ]
            })
        );
    }
}

// --- Console usage limits + OAuth token exchange ---
//
// Upstream evidence (`/tmp/opencode/upstream/packages/core/src/usage-limits.ts`,
// `readBudgets`): budgets come from
// `GET {server}/api/policies/current-budgets`, where `{server}` is
// `ConsoleAccess.server(credential)`
// (`packages/core/src/console-access.ts`: default
// `https://opencode.ai/console`, credential `metadata.server` override,
// legacy `https://console.opencode.ai` rewritten onto the default).
// Auth for that endpoint is `ConsoleAccess.headers`: `authorization:
// Bearer <key-or-oauth-access>` plus `x-org-id: <orgID>` (note: the
// budgets endpoint uses `x-org-id`; `x-opencode-org-id` is the separate
// Go-usage endpoint's header). The wire response is a bare JSON array
// of `ConsoleBudget` objects (`ruleID`, `limitDollars`, `spentDollars`,
// `scope`, `per`, `coverage`, `models[]`, `vendors[]`, `picked`,
// `shared`, `resetsAt`); upstream maps each to its `Info.budgets[]`
// shape and answers 403 with an empty budget list (a service account's
// key is refused and has no budgets). Every failure there is an
// `UnavailableError` with message `OpenCode Console budgets are
// unavailable: ...`; [`GoProvider::usage_limits`] mirrors that as a
// typed unavailable error string. For robustness it also accepts the
// `{"limits": [...]}` / `{"budgets": [...]}` wrapper shapes.

/// Default OpenCode Console server (upstream `ConsoleAccess.defaultServer`).
#[allow(dead_code)]
pub const CONSOLE_DEFAULT_SERVER: &str = "https://opencode.ai/console";
/// Console budgets path, relative to [`CONSOLE_DEFAULT_SERVER`].
#[allow(dead_code)]
pub const CONSOLE_BUDGETS_PATH: &str = "/api/policies/current-budgets";
/// Prefix of every [`GoProvider::usage_limits`] failure (upstream
/// `UsageLimits.UnavailableError` message for budgets).
#[allow(dead_code)]
pub const USAGE_LIMITS_UNAVAILABLE_PREFIX: &str = "OpenCode Console budgets are unavailable";

#[allow(dead_code)]
fn usage_limits_unavailable(detail: impl std::fmt::Display) -> String {
    format!("{USAGE_LIMITS_UNAVAILABLE_PREFIX}: {detail}")
}

/// Console server for a configured Go `base_url`: the origin of the
/// base plus `/console` — for the default base
/// (`https://opencode.ai/inference/go/openai/v1`) that is exactly
/// upstream's default server `https://opencode.ai/console`. The legacy
/// `https://console.opencode.ai` origin rewrites onto the default
/// server, mirroring upstream `ConsoleAccess.server`.
#[allow(dead_code)]
fn console_server_for_base(base_url: &str) -> String {
    let trimmed = base_url.trim().trim_end_matches('/');
    let origin = match trimmed.find("://") {
        Some(scheme_end) => {
            let rest = &trimmed[scheme_end + 3..];
            let host_end = rest.find('/').unwrap_or(rest.len());
            &trimmed[..scheme_end + 3 + host_end]
        }
        None => trimmed,
    };
    if origin == "https://console.opencode.ai" {
        CONSOLE_DEFAULT_SERVER.to_owned()
    } else {
        format!("{origin}/console")
    }
}

/// Full Console budgets URL for a configured Go `base_url` (see
/// [`console_server_for_base`]): `{console-server}/api/policies/current-budgets`.
#[must_use]
#[allow(dead_code)]
pub fn console_budgets_url(base_url: &str) -> String {
    format!("{}{CONSOLE_BUDGETS_PATH}", console_server_for_base(base_url))
}

/// Insert `alias` into `object` as a clone of `source` when `alias` is
/// absent and `source` is present (upstream wire name → mapped name).
#[allow(dead_code)]
fn insert_value_alias(object: &mut Map<String, Value>, alias: &str, source: &str) {
    if object.contains_key(alias) {
        return;
    }
    let cloned = object.get(source).cloned();
    if let Some(value) = cloned {
        object.insert(alias.to_owned(), value);
    }
}

/// One Console budget normalized towards upstream's `Info.budgets[]`
/// shape: the raw wire object is kept verbatim, with mapped aliases
/// added (`id` ← `ruleID`, `limit` ← `limitDollars`, `spent` ←
/// `spentDollars`, per-model `spent` ← `spentDollars`) and `vendors`
/// reduced from `{id, name}` objects (or strings) to plain names, as
/// upstream maps them. Non-object entries pass through unchanged.
#[allow(dead_code)]
fn normalize_console_budget(budget: &Value) -> Value {
    let Some(mut object) = budget.as_object().cloned() else {
        return budget.clone();
    };
    insert_value_alias(&mut object, "id", "ruleID");
    insert_value_alias(&mut object, "limit", "limitDollars");
    insert_value_alias(&mut object, "spent", "spentDollars");
    if let Some(models) = object.get_mut("models").and_then(Value::as_array_mut) {
        for model in models {
            if let Some(model_object) = model.as_object_mut() {
                insert_value_alias(model_object, "spent", "spentDollars");
            }
        }
    }
    let vendors = object.get("vendors").and_then(Value::as_array).cloned();
    if let Some(vendors) = vendors {
        let names = vendors
            .iter()
            .map(
                |vendor| match vendor.as_str().or_else(|| vendor.get("name").and_then(Value::as_str)) {
                    Some(name) => Value::String(name.to_owned()),
                    None => vendor.clone(),
                },
            )
            .collect();
        object.insert("vendors".to_owned(), Value::Array(names));
    }
    Value::Object(object)
}

/// Budget list carried by a Console budgets response: a bare array
/// (upstream's actual wire shape), or a `{"limits": [...]}` /
/// `{"budgets": [...]}` wrapper. `None` for any other shape.
#[allow(dead_code)]
fn console_budget_limits(value: &Value) -> Option<Vec<Value>> {
    let raw = value
        .as_array()
        .or_else(|| value.get("limits").and_then(|v| v.as_array()))
        .or_else(|| value.get("budgets").and_then(|v| v.as_array()))?;
    Some(raw.iter().map(normalize_console_budget).collect())
}

#[allow(dead_code)]
fn usage_limits_value(workspace: &str, limits: Vec<Value>) -> Value {
    json!({ "workspace": workspace, "limits": limits.clone(), "budgets": limits })
}

/// Percent-encode one `application/x-www-form-urlencoded` component:
/// unreserved bytes pass through, space becomes `+`, everything else
/// becomes `%XX` (uppercase hex of the UTF-8 bytes).
#[allow(dead_code)]
fn form_urlencode_component(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    for &byte in input.as_bytes() {
        match byte {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => out.push(byte as char),
            b' ' => out.push('+'),
            _ => out.push_str(&format!("%{byte:02X}")),
        }
    }
    out
}

/// Pure: `application/x-www-form-urlencoded` body for an OAuth 2.0
/// authorization-code token exchange (`grant_type=authorization_code`,
/// `code`, `redirect_uri`, plus `code_verifier` / `client_id` when
/// present and non-empty). Values are form-encoded; secrets appear
/// only in the returned body, never in errors.
#[must_use]
#[allow(dead_code)]
pub fn build_oauth_token_form(code: &str, redirect_uri: &str, code_verifier: Option<&str>, client_id: Option<&str>) -> String {
    let mut fields: Vec<(&str, &str)> = vec![("grant_type", "authorization_code"), ("code", code), ("redirect_uri", redirect_uri)];
    if let Some(verifier) = code_verifier.filter(|verifier| !verifier.is_empty()) {
        fields.push(("code_verifier", verifier));
    }
    if let Some(client_id) = client_id.filter(|client_id| !client_id.is_empty()) {
        fields.push(("client_id", client_id));
    }
    fields
        .iter()
        .map(|(name, value)| format!("{}={}", form_urlencode_component(name), form_urlencode_component(value)))
        .collect::<Vec<_>>()
        .join("&")
}

/// OAuth `error` detail (string, or `message`/`code` of an object
/// error) from a token-response value, truncated. `None` when absent
/// or empty. Only the error field is ever surfaced — never the raw
/// body, which a hostile endpoint could make echo request secrets.
#[allow(dead_code)]
fn oauth_error_field(value: &Value) -> Option<String> {
    let error = value.get("error")?;
    let detail = error
        .as_str()
        .or_else(|| error.get("message").and_then(Value::as_str))
        .or_else(|| error.get("code").and_then(Value::as_str))?;
    let detail = truncate_body(detail, 512);
    (!detail.is_empty()).then_some(detail)
}

#[allow(dead_code)]
fn oauth_error_detail(text: &str) -> Option<String> {
    let value: Value = serde_json::from_str(text).ok()?;
    oauth_error_field(&value)
}

/// Pure: normalize a successful OAuth token response to
/// `{access_token, access, refresh_token?, refresh?, expires_in?,
/// expires_at?, token_type?, scope?}`. `access_token`/`access` are
/// required non-empty (either wire name accepted); `refresh_token` /
/// `refresh` and `token_type` / `scope` pass through when present;
/// `expires_at` is taken verbatim from `expires_at`/`expires` when
/// present, else computed as now + `expires_in` seconds. A response
/// carrying an `error` field is an error even on HTTP 200.
///
/// # Errors
/// Fails when the response carries an `error`, or no usable access
/// token. Errors never contain token material.
#[allow(dead_code)]
pub fn normalize_oauth_token_response(value: &Value) -> anyhow::Result<Value> {
    if let Some(detail) = oauth_error_field(value) {
        anyhow::bail!("opencode-go oauth token exchange failed: {detail}");
    }
    let access = value
        .get("access_token")
        .or_else(|| value.get("access"))
        .and_then(Value::as_str)
        .filter(|access| !access.is_empty())
        .ok_or_else(|| anyhow::anyhow!("opencode-go oauth token exchange: response missing access token"))?
        .to_owned();
    let mut out = Map::new();
    out.insert("access_token".to_owned(), Value::String(access.clone()));
    out.insert("access".to_owned(), Value::String(access));
    if let Some(refresh) = value
        .get("refresh_token")
        .or_else(|| value.get("refresh"))
        .and_then(Value::as_str)
        .filter(|refresh| !refresh.is_empty())
    {
        out.insert("refresh_token".to_owned(), Value::String(refresh.to_owned()));
        out.insert("refresh".to_owned(), Value::String(refresh.to_owned()));
    }
    if let Some(expires_in) = value.get("expires_in") {
        out.insert("expires_in".to_owned(), expires_in.clone());
    }
    let explicit_expiry = value.get("expires_at").or_else(|| value.get("expires")).cloned();
    let expires_at = match explicit_expiry {
        Some(expiry) => Some(expiry),
        None => {
            let now_seconds = i64::try_from(
                std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .map_or(0, |duration| duration.as_secs()),
            )
            .unwrap_or(i64::MAX);
            match value.get("expires_in").and_then(Value::as_i64) {
                Some(seconds) => Some(json!(now_seconds.saturating_add(seconds))),
                None => value
                    .get("expires_in")
                    .and_then(Value::as_f64)
                    .map(|seconds| json!(now_seconds as f64 + seconds)),
            }
        }
    };
    if let Some(expires_at) = expires_at {
        out.insert("expires_at".to_owned(), expires_at);
    }
    for key in ["token_type", "scope"] {
        if let Some(field) = value.get(key) {
            out.insert(key.to_owned(), field.clone());
        }
    }
    Ok(Value::Object(out))
}

#[allow(dead_code)]
impl GoProvider {
    /// Console usage limits for `workspace`:
    /// `GET {console-server}/api/policies/current-budgets` (see
    /// [`console_budgets_url`]), authenticated with the configured Go
    /// key as `Authorization: Bearer ...` and `x-org-id: <workspace>`
    /// (upstream `ConsoleAccess.headers`). On success returns
    /// `{"workspace": ..., "limits": [...], "budgets": [...]}`
    /// (`budgets` aliases `limits`, upstream's `Info` field name),
    /// each entry normalized per [`normalize_console_budget`]. A 403
    /// (service-account key / no budgets, per upstream) succeeds with
    /// an empty list.
    ///
    /// # Errors
    /// Every failure is the typed unavailable error string
    /// `OpenCode Console budgets are unavailable: ...` (missing
    /// workspace or API key, transport failure, non-success status
    /// other than 403, invalid JSON, or an unexpected response shape).
    /// Errors never contain the API key.
    pub async fn usage_limits(&self, workspace: &str) -> Result<Value, String> {
        let workspace = workspace.trim();
        if workspace.is_empty() {
            return Err(usage_limits_unavailable("missing workspace"));
        }
        let Some(key) = self.resolved_api_key() else {
            return Err(usage_limits_unavailable("OPENCODE_API_KEY not set"));
        };
        let url = console_budgets_url(&self.base_url);
        let mut headers = Vec::new();
        push_header(&mut headers, "Authorization", &format!("Bearer {key}"));
        push_header(&mut headers, "x-org-id", workspace);
        push_header(&mut headers, "Accept", "application/json");
        let response = crate::providers::with_retry(&self.retry, || apply_headers(self.client.get(&url), &headers).send())
            .await
            .map_err(|err| usage_limits_unavailable(format!("request failed: {err}")))?;
        let status = response.status();
        if status == reqwest::StatusCode::FORBIDDEN {
            return Ok(usage_limits_value(workspace, Vec::new()));
        }
        if !status.is_success() {
            let text = truncate_body(&response.text().await.unwrap_or_default(), 512);
            return Err(if text.is_empty() {
                usage_limits_unavailable(format!("request failed with status {status}"))
            } else {
                usage_limits_unavailable(format!("request failed with status {status}: {text}"))
            });
        }
        let value: Value = response
            .json()
            .await
            .map_err(|err| usage_limits_unavailable(format!("response was not valid JSON: {err}")))?;
        let limits = console_budget_limits(&value)
            .ok_or_else(|| usage_limits_unavailable("unexpected response shape (expected a budgets array)"))?;
        Ok(usage_limits_value(workspace, limits))
    }

    /// Exchange an OAuth 2.0 authorization code at `token_url`:
    /// form-encoded `POST` (`application/x-www-form-urlencoded`, see
    /// [`build_oauth_token_form`]) and normalize the token response
    /// (see [`normalize_oauth_token_response`]).
    ///
    /// No `Authorization` header is sent — not even the configured Go
    /// key: `token_url` is a caller-supplied endpoint (possibly a
    /// different origin), so the Go API key must never leak to it. The
    /// caller-supplied `code` / PKCE `code_verifier` travel only in
    /// the request body. Transport-error sources are dropped (they
    /// can embed the request URL) and non-success bodies contribute
    /// only their OAuth `error` field, so errors never contain the
    /// API key, code, verifier, or token material.
    ///
    /// # Errors
    /// Fails on an empty `token_url`/`code`/`redirect_uri`, a failed
    /// request, a non-success status (with the OAuth `error` detail
    /// when available), a non-JSON body, or a response with no usable
    /// access token.
    pub async fn exchange_oauth_code(
        &self,
        token_url: &str,
        code: &str,
        redirect_uri: &str,
        code_verifier: Option<&str>,
        client_id: Option<&str>,
    ) -> anyhow::Result<Value> {
        if token_url.trim().is_empty() {
            anyhow::bail!("opencode-go oauth token exchange: missing token_url");
        }
        if code.is_empty() {
            anyhow::bail!("opencode-go oauth token exchange: missing code");
        }
        if redirect_uri.is_empty() {
            anyhow::bail!("opencode-go oauth token exchange: missing redirect_uri");
        }
        let body = build_oauth_token_form(code, redirect_uri, code_verifier, client_id);
        let mut headers = Vec::new();
        push_header(&mut headers, "User-Agent", &user_agent());
        push_header(&mut headers, "Accept", "application/json");
        push_header(&mut headers, "Content-Type", "application/x-www-form-urlencoded");
        let response = apply_headers(self.client.post(token_url), &headers)
            .body(body)
            .send()
            .await
            .map_err(|_| anyhow::anyhow!("opencode-go oauth token exchange request failed"))?;
        let status = response.status();
        if !status.is_success() {
            let text = response.text().await.unwrap_or_default();
            match oauth_error_detail(&text) {
                Some(detail) => anyhow::bail!("opencode-go oauth token exchange failed with status {status}: {detail}"),
                None => anyhow::bail!("opencode-go oauth token exchange failed with status {status}"),
            }
        }
        let value: Value = response
            .json()
            .await
            .map_err(|_| anyhow::anyhow!("opencode-go oauth token exchange response was not valid JSON"))?;
        normalize_oauth_token_response(&value)
    }
}

#[cfg(test)]
mod usage_limits_oauth_tests {
    use super::*;
    use std::io::{Read, Write};
    use std::sync::{Arc, Mutex};
    use std::time::Duration;

    /// One-shot fake HTTP server on an ephemeral port: captures the
    /// raw request and replies with a canned status/body. `base_url`
    /// carries the `/openai/v1` suffix (origin extraction keeps the
    /// port, so Console budgets land on `/console/...` here);
    /// `token_url` is a standalone path for OAuth exchanges.
    struct FakeServer {
        base_url: String,
        token_url: String,
        captured_request: Arc<Mutex<String>>,
    }

    impl FakeServer {
        fn captured(&self) -> String {
            self.captured_request.lock().expect("capture lock").clone()
        }

        fn captured_header(&self, name: &str) -> Option<String> {
            header_from_raw_request(&self.captured(), name)
        }

        fn captured_body(&self) -> String {
            self.captured().split("\r\n\r\n").nth(1).unwrap_or("").to_owned()
        }
    }

    fn header_from_raw_request(request: &str, name: &str) -> Option<String> {
        request.lines().skip(1).find_map(|line| {
            let (existing, value) = line.split_once(':')?;
            existing.trim().eq_ignore_ascii_case(name).then(|| value.trim().to_owned())
        })
    }

    fn spawn_fake_server(status: u16, reason: &str, body: String) -> FakeServer {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("bind fake server");
        let port = listener.local_addr().expect("fake server addr").port();
        let captured_request = Arc::new(Mutex::new(String::new()));
        let captured_for_thread = Arc::clone(&captured_request);
        let reason = reason.to_owned();
        std::thread::spawn(move || {
            let Ok((mut stream, _)) = listener.accept() else {
                return;
            };
            let _ = stream.set_read_timeout(Some(Duration::from_millis(500)));
            let mut request = Vec::new();
            let mut chunk = [0u8; 4096];
            loop {
                if let Some(header_end) = request.windows(4).position(|window| window == &b"\r\n\r\n"[..]) {
                    let headers = String::from_utf8_lossy(&request[..header_end]);
                    let content_length = headers
                        .lines()
                        .find_map(|line| {
                            let (name, value) = line.split_once(':')?;
                            name.trim()
                                .eq_ignore_ascii_case("content-length")
                                .then_some(value.trim().parse::<usize>().unwrap_or(0))
                        })
                        .unwrap_or(0);
                    if request.len() >= header_end + 4 + content_length {
                        break;
                    }
                }
                match stream.read(&mut chunk) {
                    Ok(0) | Err(_) => break,
                    Ok(read) => request.extend_from_slice(&chunk[..read]),
                }
            }
            if let Ok(mut slot) = captured_for_thread.lock() {
                *slot = String::from_utf8_lossy(&request).into_owned();
            }
            let response = format!(
                "HTTP/1.1 {status} {reason}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            );
            let _ = stream.write_all(response.as_bytes());
            let _ = stream.flush();
        });
        FakeServer {
            base_url: format!("http://127.0.0.1:{port}/openai/v1"),
            token_url: format!("http://127.0.0.1:{port}/oauth/token"),
            captured_request,
        }
    }

    fn console_budget() -> Value {
        json!({
            "ruleID": "rule_1",
            "limitDollars": 10.0,
            "spentDollars": 2.5,
            "scope": "each",
            "per": "set",
            "coverage": "models",
            "models": [{ "providerID": "opencode-go", "modelID": "muse-ember-1.1-free", "name": "Muse Ember", "spentDollars": 1.0 }],
            "vendors": [{ "id": "anthropic", "name": "Anthropic" }],
            "picked": true,
            "shared": false,
            "resetsAt": "2027-01-01T00:00:00Z",
        })
    }

    #[test]
    fn console_budgets_url_matches_upstream_default_and_legacy_rewrite() {
        assert_eq!(
            console_budgets_url("https://opencode.ai/inference/go/openai/v1"),
            "https://opencode.ai/console/api/policies/current-budgets"
        );
        assert_eq!(
            console_budgets_url("http://127.0.0.1:9/openai/v1"),
            "http://127.0.0.1:9/console/api/policies/current-budgets"
        );
        // Retired console host rewrites onto the default server.
        assert_eq!(
            console_budgets_url("https://console.opencode.ai/inference/go/openai/v1"),
            "https://opencode.ai/console/api/policies/current-budgets"
        );
    }

    #[tokio::test]
    async fn usage_limits_parses_bare_budgets_array_and_sends_org_header() {
        let server = spawn_fake_server(200, "OK", json!([console_budget()]).to_string());
        let secret = "test-key-usage-limits";
        let provider = GoProvider::new(Some(secret.into()), server.base_url.clone());

        let value = tokio::time::timeout(Duration::from_secs(2), provider.usage_limits("ws_123"))
            .await
            .expect("usage_limits timed out")
            .expect("usage_limits succeeds");

        assert_eq!(value["workspace"], json!("ws_123"));
        let limits = value["limits"].as_array().expect("limits array");
        assert_eq!(limits.len(), 1);
        assert_eq!(value["budgets"], value["limits"]);
        assert_eq!(limits[0]["id"], json!("rule_1"));
        assert_eq!(limits[0]["ruleID"], json!("rule_1"));
        assert_eq!(limits[0]["limit"], json!(10.0));
        assert_eq!(limits[0]["spent"], json!(2.5));
        assert_eq!(limits[0]["models"][0]["spent"], json!(1.0));
        assert_eq!(limits[0]["vendors"], json!(["Anthropic"]));
        assert_eq!(limits[0]["resetsAt"], json!("2027-01-01T00:00:00Z"));
        // Upstream budgets auth: Bearer key + x-org-id (not x-opencode-org-id).
        let captured = server.captured();
        assert!(
            captured.starts_with("GET /console/api/policies/current-budgets"),
            "request: {captured}"
        );
        assert_eq!(
            server.captured_header("Authorization").as_deref(),
            Some("Bearer test-key-usage-limits")
        );
        assert_eq!(server.captured_header("x-org-id").as_deref(), Some("ws_123"));
        assert_eq!(server.captured_header("x-opencode-org-id"), None);
    }

    #[tokio::test]
    async fn usage_limits_parses_limits_wrapper() {
        let server = spawn_fake_server(200, "OK", json!({ "limits": [console_budget()] }).to_string());
        let provider = GoProvider::new(Some("test-key-usage-wrapper".into()), server.base_url.clone());

        let value = tokio::time::timeout(Duration::from_secs(2), provider.usage_limits("ws_9"))
            .await
            .expect("usage_limits timed out")
            .expect("usage_limits succeeds");

        assert_eq!(value["limits"][0]["id"], json!("rule_1"));
        assert_eq!(value["workspace"], json!("ws_9"));
    }

    #[tokio::test]
    async fn usage_limits_403_succeeds_with_empty_limits() {
        // Upstream: Console refuses a service account's key with 403,
        // and such a member has no budgets.
        let server = spawn_fake_server(403, "Forbidden", json!({ "error": "service account" }).to_string());
        let provider = GoProvider::new(Some("test-key-usage-403".into()), server.base_url.clone());

        let value = tokio::time::timeout(Duration::from_secs(2), provider.usage_limits("ws_123"))
            .await
            .expect("usage_limits timed out")
            .expect("403 yields empty limits");

        assert_eq!(value["limits"], json!([]));
        assert_eq!(value["budgets"], json!([]));
        assert_eq!(value["workspace"], json!("ws_123"));
    }

    #[tokio::test]
    async fn usage_limits_503_is_unavailable_without_leaking_key() {
        let server = spawn_fake_server(503, "Service Unavailable", json!({ "error": "down" }).to_string());
        let secret = "test-key-usage-503-do-not-leak";
        let provider = GoProvider::new(Some(secret.to_owned()), server.base_url.clone()).with_retry_policy(crate::providers::RetryPolicy {
            max_retries: 0,
            base_delay_ms: 0,
        });

        let err = tokio::time::timeout(Duration::from_secs(2), provider.usage_limits("ws_123"))
            .await
            .expect("usage_limits timed out")
            .expect_err("503 must fail");

        assert!(err.starts_with(USAGE_LIMITS_UNAVAILABLE_PREFIX), "error: {err}");
        assert!(err.contains("503"), "error: {err}");
        assert!(err.contains("down"), "error: {err}");
        assert!(!err.contains(secret), "error leaked key: {err}");
        assert!(!err.contains("Bearer"), "error leaked auth: {err}");
        // The key really was sent, so the leak assertions above bite.
        let expected_auth = format!("Bearer {secret}");
        assert_eq!(server.captured_header("Authorization").as_deref(), Some(expected_auth.as_str()));
    }

    #[tokio::test]
    async fn usage_limits_missing_workspace_or_key_is_unavailable_without_a_request() {
        let no_key = GoProvider::new(None, "http://127.0.0.1:9/openai/v1");
        let err = no_key.usage_limits("ws_123").await.expect_err("missing key must fail");
        assert!(err.starts_with(USAGE_LIMITS_UNAVAILABLE_PREFIX), "error: {err}");
        assert!(err.contains("OPENCODE_API_KEY not set"), "error: {err}");

        let provider = GoProvider::new(Some("test-key".into()), "http://127.0.0.1:9/openai/v1");
        let err = provider.usage_limits("  ").await.expect_err("empty workspace must fail");
        assert!(err.starts_with(USAGE_LIMITS_UNAVAILABLE_PREFIX), "error: {err}");
        assert!(err.contains("missing workspace"), "error: {err}");
    }

    #[test]
    fn oauth_token_form_encodes_values_and_omits_absent_optionals() {
        let form = build_oauth_token_form(
            "co de+1",
            "http://127.0.0.1:9/call back?x=1&y=2",
            Some("verifier-xyz.abc~"),
            Some("client 1"),
        );
        assert_eq!(
            form,
            "grant_type=authorization_code&code=co+de%2B1&redirect_uri=http%3A%2F%2F127.0.0.1%3A9%2Fcall+back%3Fx%3D1%26y%3D2&code_verifier=verifier-xyz.abc~&client_id=client+1"
        );
        let bare = build_oauth_token_form("code", "https://example/cb", None, Some(""));
        assert_eq!(
            bare,
            "grant_type=authorization_code&code=code&redirect_uri=https%3A%2F%2Fexample%2Fcb"
        );
        assert!(!bare.contains("code_verifier"));
        assert!(!bare.contains("client_id"));
    }

    #[test]
    fn oauth_token_response_normalization_accepts_access_aliases_and_explicit_expiry() {
        let value = normalize_oauth_token_response(&json!({
            "access": "access-1",
            "refresh": "refresh-1",
            "expires": 123_456,
            "scope": "read",
        }))
        .expect("token response normalizes");
        assert_eq!(value["access_token"], json!("access-1"));
        assert_eq!(value["refresh_token"], json!("refresh-1"));
        assert_eq!(value["expires_at"], json!(123_456));
        assert_eq!(value["scope"], json!("read"));

        let err = normalize_oauth_token_response(&json!({ "refresh_token": "r" })).expect_err("missing access token must fail");
        assert!(format!("{err:#}").contains("missing access token"));
    }

    #[tokio::test]
    async fn exchange_oauth_code_posts_form_parses_tokens_and_never_sends_go_key() {
        let server = spawn_fake_server(
            200,
            "OK",
            json!({
                "access_token": "access-secret",
                "refresh_token": "refresh-secret",
                "expires_in": 3600,
                "token_type": "Bearer",
            })
            .to_string(),
        );
        // The provider's Go key must not travel to the token endpoint.
        let provider = GoProvider::new(Some("go-key-must-not-leak".into()), "https://opencode.ai/inference/go/openai/v1");
        let before = i64::try_from(
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .expect("clock after epoch")
                .as_secs(),
        )
        .expect("epoch seconds fit i64");

        let value = tokio::time::timeout(
            Duration::from_secs(2),
            provider.exchange_oauth_code(
                &server.token_url,
                "code-123_abc",
                "http://127.0.0.1:9/callback?x=1 y",
                Some("verifier-xyz.abc~"),
                Some("client-1"),
            ),
        )
        .await
        .expect("exchange timed out")
        .expect("exchange succeeds");
        let after = i64::try_from(
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .expect("clock after epoch")
                .as_secs(),
        )
        .expect("epoch seconds fit i64");

        assert_eq!(value["access_token"], json!("access-secret"));
        assert_eq!(value["access"], json!("access-secret"));
        assert_eq!(value["refresh_token"], json!("refresh-secret"));
        assert_eq!(value["refresh"], json!("refresh-secret"));
        assert_eq!(value["expires_in"], json!(3600));
        assert_eq!(value["token_type"], json!("Bearer"));
        let expires_at = value["expires_at"].as_i64().expect("expires_at derived from expires_in");
        assert!(
            (before + 3600..=after + 3600).contains(&expires_at),
            "expires_at {expires_at} outside now+3600 window"
        );

        let captured = server.captured();
        assert!(captured.starts_with("POST /oauth/token"), "request: {captured}");
        assert_eq!(
            server.captured_header("Content-Type").as_deref(),
            Some("application/x-www-form-urlencoded")
        );
        assert_eq!(server.captured_header("Authorization"), None);
        assert_eq!(
            server.captured_body(),
            "grant_type=authorization_code&code=code-123_abc&redirect_uri=http%3A%2F%2F127.0.0.1%3A9%2Fcallback%3Fx%3D1+y&code_verifier=verifier-xyz.abc~&client_id=client-1"
        );
    }

    #[tokio::test]
    async fn exchange_oauth_code_error_surfaces_oauth_error_without_leaking_secrets() {
        let server = spawn_fake_server(
            400,
            "Bad Request",
            json!({ "error": "invalid_grant", "error_description": "bad code code-secret-value verifier-secret-value" }).to_string(),
        );
        let provider = GoProvider::new(Some("go-key-must-not-leak".into()), "https://opencode.ai/inference/go/openai/v1");

        let err = tokio::time::timeout(
            Duration::from_secs(2),
            provider.exchange_oauth_code(
                &server.token_url,
                "code-secret-value",
                "https://example/cb",
                Some("verifier-secret-value"),
                None,
            ),
        )
        .await
        .expect("exchange timed out")
        .expect_err("400 must fail");
        let message = format!("{err:#}");

        assert!(message.contains("400"), "error: {message}");
        assert!(message.contains("invalid_grant"), "error: {message}");
        assert!(!message.contains("code-secret-value"), "error leaked code: {message}");
        assert!(!message.contains("verifier-secret-value"), "error leaked verifier: {message}");
        assert!(!message.contains("go-key-must-not-leak"), "error leaked key: {message}");
        assert!(!message.contains("bad code"), "error leaked description: {message}");
        // The form really was sent (without auth), so the assertions bite.
        assert_eq!(server.captured_header("Authorization"), None);
        assert!(
            server.captured_body().contains("code=code-secret-value"),
            "request: {}",
            server.captured()
        );
    }
}
