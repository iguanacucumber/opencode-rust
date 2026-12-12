use crate::types::*;
use anyhow::Context;
use serde_json::{Map, Value};

use std::future::Future;
use std::pin::Pin;

/// Request fields owned by [`build_body`]; settings must never override them.
const MANAGED_BODY_KEYS: &[&str] = &["model", "messages", "stream", "stream_options", "tools"];
/// Provider-configuration keys that live in `model.settings` but are not
/// OpenRouter chat-completions parameters. `headers` carries credentials
/// (e.g. an Authorization bearer the provider layer applies itself), so it
/// must never leak into the request body.
const INTERNAL_SETTINGS_KEYS: &[&str] = &["baseURL", "baseUrl", "base_url", "apiKey", "api_key", "headers"];
/// Flat spellings of the reasoning effort accepted in settings. They are
/// consumed and re-emitted in OpenRouter's `reasoning: { "effort": .. }` shape.
const REASONING_EFFORT_ALIASES: &[&str] = &["reasoning_effort", "reasoningEffort"];

/// Responses API path relative to the provider `base_url`
/// (`POST {base_url}/responses`). Not used by [`OpenRouterProvider::stream_chat`]
/// yet: the live path stays `chat/completions` (see [`build_responses_body`]).
pub const RESPONSES_PATH: &str = "/responses";
/// Body keys owned by [`build_responses_body`]; settings must never override
/// them. `store` / `previous_response_id` are listed so settings values are
/// dropped, never emitted: OpenRouter's `/responses` is stateless-only and
/// rejects requests that set `store: true` or a non-null
/// `previous_response_id` with a 400.
const RESPONSES_MANAGED_BODY_KEYS: &[&str] = &["model", "input", "instructions", "stream", "tools", "store", "previous_response_id"];
/// Chat-completions-only keys a Responses request must not carry
/// (`stream_options` is chat-specific; `messages` is replaced by `input`).
const RESPONSES_CHAT_ONLY_BODY_KEYS: &[&str] = &["messages", "stream_options"];
/// Chat-completions spellings of the output-token cap; translated to the
/// Responses name `max_output_tokens` by [`build_responses_body`].
const RESPONSES_MAX_TOKENS_ALIASES: &[&str] = &["max_tokens", "max_completion_tokens"];
/// Explicit boolean settings keys through which a model can declare
/// Responses support (see [`responses_supported`]); only boolean values
/// count, anything else falls through to the string hints.
const RESPONSES_BOOL_SETTING_KEYS: &[&str] = &[
    "responses_supported",
    "responsesSupported",
    "supports_responses",
    "supportsResponses",
    "responses",
    "responses_api",
    "responsesApi",
];
/// String settings keys carrying an API/package hint, in priority order
/// (mirrors `providers::go` hint resolution).
const RESPONSES_HINT_SETTING_KEYS: &[&str] = &["nativeApi", "api", "package"];

pub struct OpenRouterProvider {
    pub client: reqwest::Client,
    pub api_key: Option<String>,
    pub base_url: String,
}

impl OpenRouterProvider {
    pub fn from_env() -> Self {
        Self {
            client: crate::http_client(),
            api_key: std::env::var("OPENROUTER_API_KEY").ok().filter(|s| !s.is_empty()),
            base_url: std::env::var("OPENROUTER_BASE_URL")
                .ok()
                .filter(|s| !s.is_empty())
                .unwrap_or_else(|| "https://openrouter.ai/api/v1".into()),
        }
    }
    pub fn new(api_key: Option<String>, base_url: impl Into<String>) -> Self {
        Self {
            client: crate::http_client(),
            api_key,
            base_url: base_url.into(),
        }
    }
}

/// Build the OpenRouter chat-completions request body. Pure: no I/O.
///
/// Precedence, lowest to highest:
///
/// 1. Managed fields (`model`, `messages`, `stream`, `stream_options`).
/// 2. Extra fields from `model.settings` (e.g. `provider` routing,
///    `transforms`, `temperature`), excluding managed fields, internal
///    provider-configuration keys (`baseURL`, `apiKey`, `headers`, ...), and the
///    reasoning-effort aliases below.
/// 3. Normalized `reasoning` derived from settings: an existing
///    `reasoning` object is preserved, a `reasoning` string becomes
///    `{"effort": <string>}`, and a flat `reasoning_effort` /
///    `reasoningEffort` / `effort` value sets `effort` on that object.
/// 4. Explicit `tools`, mapped to OpenAI function shape; omitted when empty.
pub fn build_body(model: &ModelInfo, messages: &[ChatMessage], tools: &[ToolDef]) -> anyhow::Result<Value> {
    let mut stream_options = Map::new();
    stream_options.insert("include_usage".into(), Value::Bool(true));

    let mut body = Map::new();
    body.insert("model".into(), Value::String(model.model_id.clone()));
    body.insert(
        "messages".into(),
        serde_json::to_value(messages).context("serialize chat messages for openrouter request")?,
    );
    body.insert("stream".into(), Value::Bool(true));
    body.insert("stream_options".into(), Value::Object(stream_options));

    if let Value::Object(settings) = &model.settings {
        for (key, value) in settings {
            if is_managed_or_consumed(key, value) {
                continue;
            }
            body.insert(key.clone(), value.clone());
        }
        if let Some(reasoning) = reasoning_from_settings(settings) {
            body.insert("reasoning".into(), reasoning);
        }
    }

    if !tools.is_empty() {
        let tools: Vec<Value> = tools
            .iter()
            .map(|tool| {
                let mut function = Map::new();
                function.insert("name".into(), Value::String(tool.name.clone()));
                function.insert("description".into(), Value::String(tool.description.clone()));
                function.insert("parameters".into(), tool.parameters.clone());
                let mut wrapped = Map::new();
                wrapped.insert("type".into(), Value::String("function".into()));
                wrapped.insert("function".into(), Value::Object(function));
                Value::Object(wrapped)
            })
            .collect();
        body.insert("tools".into(), Value::Array(tools));
    }

    Ok(Value::Object(body))
}

fn is_managed_or_consumed(key: &str, value: &Value) -> bool {
    MANAGED_BODY_KEYS.contains(&key)
        || INTERNAL_SETTINGS_KEYS.contains(&key)
        || key == "reasoning"
        || REASONING_EFFORT_ALIASES.contains(&key)
        || (key == "effort" && is_reasoning_effort_value(value))
}

fn is_reasoning_effort_value(value: &Value) -> bool {
    match value {
        Value::String(s) => !s.is_empty(),
        Value::Number(_) => true,
        _ => false,
    }
}

/// Normalize settings' reasoning configuration to OpenRouter's
/// `reasoning: { ... }` object, or `None` when settings carry no reasoning.
fn reasoning_from_settings(settings: &Map<String, Value>) -> Option<Value> {
    let flat_effort = settings
        .get("reasoning_effort")
        .or_else(|| settings.get("reasoningEffort"))
        .or_else(|| settings.get("effort"))
        .filter(|value| is_reasoning_effort_value(value));

    let mut reasoning = match settings.get("reasoning") {
        Some(Value::Object(map)) => map.clone(),
        Some(Value::String(s)) if !s.is_empty() => {
            let mut map = Map::new();
            map.insert("effort".into(), Value::String(s.clone()));
            map
        }
        Some(Value::Bool(enabled)) => {
            let mut map = Map::new();
            map.insert("enabled".into(), Value::Bool(*enabled));
            map
        }
        _ => Map::new(),
    };

    if let Some(effort) = flat_effort {
        reasoning.insert("effort".into(), effort.clone());
    }

    if reasoning.is_empty() {
        None
    } else {
        Some(Value::Object(reasoning))
    }
}

/// Case-insensitive membership test for settings-key lists.
fn settings_key_in(keys: &[&str], key: &str) -> bool {
    keys.iter().any(|candidate| candidate.eq_ignore_ascii_case(key))
}

/// Classify one API/package hint for [`responses_supported`]. Matching is
/// case-insensitive and substring-based (mirroring `providers::go`), so
/// `@opencode/ai/providers/openai/responses` and `openai/responses` read as
/// Responses. Returns `Some(true)` for Responses hints, `Some(false)` for
/// recognised non-Responses hints (chat / Anthropic Messages /
/// openai-compatible), and `None` for empty or unrecognised hints so the
/// next hint source (or the default) applies.
fn classify_responses_hint(hint: &str) -> Option<bool> {
    let hint = hint.trim().trim_end_matches('/').to_ascii_lowercase();
    if hint.is_empty() {
        return None;
    }
    if hint.contains("responses") {
        Some(true)
    } else if hint.contains("chat") || hint.contains("openai-compatible") || hint.contains("anthropic") || hint.ends_with("/messages") {
        Some(false)
    } else {
        None
    }
}

/// Whether `model` *may* be served by OpenRouter's Responses API
/// (`POST {base}/responses`) instead of `chat/completions`.
///
/// OpenRouter's `/responses` is stateless-only and available only for some
/// models, so this is a conservative heuristic over the hints a model
/// already carries — it never probes the network:
///
/// 1. An explicit boolean in `model.settings` under `responses_supported` /
///    `responsesSupported` / `supports_responses` / `supportsResponses` /
///    `responses` / `responses_api` / `responsesApi` (key matched
///    case-insensitively; non-boolean values are ignored). This wins over
///    every other hint, in both directions.
/// 2. The first recognised string hint in `model.settings`, in key priority
///    order `nativeApi`, `api`, `package` (see [`classify_responses_hint`]).
/// 3. The same classification of the `ModelInfo::package` field.
/// 4. `model_type == "responses"` (case-insensitive).
/// 5. Default `false`.
///
/// The default is deliberately `false`: the catalog's OpenRouter package
/// (`@opencode/ai/providers/openrouter`) carries no Responses hint, and a
/// false negative is safe because the live chat-completions path handles
/// every model, whereas a false positive would send a Responses-shaped
/// body to a model that only speaks chat. Substring matching can over-fire
/// (e.g. a package literally containing `not-responses` classifies as
/// Responses); use an explicit boolean setting to override.
#[must_use]
pub fn responses_supported(model: &ModelInfo) -> bool {
    if let Some(settings) = model.settings.as_object() {
        if let Some(supported) = settings
            .iter()
            .find(|(key, _)| settings_key_in(RESPONSES_BOOL_SETTING_KEYS, key))
            .and_then(|(_, value)| value.as_bool())
        {
            return supported;
        }
        for key in RESPONSES_HINT_SETTING_KEYS {
            let hint = settings
                .iter()
                .find(|(existing, _)| existing.eq_ignore_ascii_case(key))
                .and_then(|(_, value)| value.as_str());
            if let Some(supported) = hint.and_then(classify_responses_hint) {
                return supported;
            }
        }
    }
    if let Some(supported) = model.package.as_deref().and_then(classify_responses_hint) {
        return supported;
    }
    model.model_type.eq_ignore_ascii_case("responses")
}

/// Plain-text rendering of a [`ChatMessage`] `content` value for the
/// Responses translation: a string as-is, an array of parts joined with
/// `\n` keeping only string parts and each part's `text` field (non-text
/// parts such as images are dropped — this helper is text-only), `null` /
/// missing as empty, and any other value as compact JSON.
fn chat_content_text(content: Option<&Value>) -> String {
    match content {
        None | Some(Value::Null) => String::new(),
        Some(Value::String(text)) => text.clone(),
        Some(Value::Array(parts)) => parts
            .iter()
            .filter_map(|part| match part {
                Value::String(text) => Some(text.as_str()),
                other => other.get("text").and_then(Value::as_str),
            })
            .collect::<Vec<_>>()
            .join("\n"),
        Some(other) => other.to_string(),
    }
}

/// One Responses message input item: `{type: "message", role, content:
/// [{type: "input_text", text}]}`. `input_text` is used uniformly for every
/// role, per this provider's mapping (OpenRouter accepts it for replayed
/// assistant turns as well).
fn responses_message_item(role: &str, text: &str) -> Value {
    let mut content = Map::new();
    content.insert("type".into(), Value::String("input_text".into()));
    content.insert("text".into(), Value::String(text.to_owned()));
    let mut item = Map::new();
    item.insert("type".into(), Value::String("message".into()));
    item.insert("role".into(), Value::String(role.to_owned()));
    item.insert("content".into(), Value::Array(vec![Value::Object(content)]));
    Value::Object(item)
}

/// Normalise a `tool_calls` value to the list of individual call objects:
/// an array as-is, a single object wrapped in a one-element list, `null`
/// as empty. Any other shape is an error.
fn tool_call_values(tool_calls: &Value) -> anyhow::Result<Vec<Value>> {
    match tool_calls {
        Value::Array(calls) => Ok(calls.clone()),
        Value::Object(_) => Ok(vec![tool_calls.clone()]),
        Value::Null => Ok(Vec::new()),
        _ => anyhow::bail!("openrouter responses: tool_calls must be a JSON array or object"),
    }
}

/// Translate one chat tool-call object to a Responses `function_call`
/// input item: `{type: "function_call", call_id, name, arguments}`.
///
/// Both shapes seen in this codebase are accepted: the chat-completions
/// shape `session::to_chat` builds (`{id, type: "function", function:
/// {name, arguments}}`) and the flat shape (`{call_id|id, name,
/// arguments}`). `call_id` falls back from `call_id` to `id`; `name` falls
/// back from `function.name` to `name`. `arguments` must end up a string:
/// a string passes through verbatim, any other value is serialized to
/// compact JSON, and a missing/`null`/empty value becomes `"{}"` so the
/// item always carries valid JSON. A call with no usable `call_id`/`id`
/// or `name` is an error rather than a silently mispairing item.
fn function_call_item(call: &Value) -> anyhow::Result<Value> {
    let function = call.get("function");
    let call_id = call
        .get("call_id")
        .or_else(|| call.get("id"))
        .and_then(Value::as_str)
        .filter(|id| !id.is_empty())
        .ok_or_else(|| anyhow::anyhow!("openrouter responses: tool_call missing call_id/id"))?;
    let name = function
        .and_then(|function| function.get("name"))
        .or_else(|| call.get("name"))
        .and_then(Value::as_str)
        .filter(|name| !name.is_empty())
        .ok_or_else(|| anyhow::anyhow!("openrouter responses: tool_call missing function name"))?;
    let arguments = match function
        .and_then(|function| function.get("arguments"))
        .or_else(|| call.get("arguments"))
    {
        Some(Value::String(arguments)) if !arguments.is_empty() => arguments.clone(),
        Some(Value::String(_)) | None | Some(Value::Null) => "{}".to_owned(),
        Some(other) => serde_json::to_string(other).context("serialize tool call arguments for openrouter responses")?,
    };
    let mut item = Map::new();
    item.insert("type".into(), Value::String("function_call".into()));
    item.insert("call_id".into(), Value::String(call_id.to_owned()));
    item.insert("name".into(), Value::String(name.to_owned()));
    item.insert("arguments".into(), Value::String(arguments));
    Ok(Value::Object(item))
}

/// Translate `messages` to Responses `input` items, preserving order:
///
/// - a `tool` (or legacy `function`) message becomes
///   `{type: "function_call_output", call_id, output}` where `call_id` is
///   the message's `tool_call_id` (required; a tool result without one is
///   an error, since it cannot be paired with its call) and `output` is
///   the message content rendered by [`chat_content_text`]. Any
///   `tool_calls` on such a message are ignored.
/// - any other message becomes a message item ([`responses_message_item`]),
///   followed by one `function_call` item per entry in its `tool_calls`
///   ([`function_call_item`]). The message item is omitted only when the
///   text is empty *and* at least one function-call item was emitted, so
///   tool-only assistant turns replay without a stray empty message.
fn responses_input_items(messages: &[ChatMessage]) -> anyhow::Result<Vec<Value>> {
    let mut input = Vec::new();
    for message in messages {
        if message.role == "tool" || message.role == "function" {
            let call_id = message
                .tool_call_id
                .as_deref()
                .filter(|id| !id.is_empty())
                .ok_or_else(|| anyhow::anyhow!("openrouter responses: tool message missing tool_call_id"))?;
            let mut item = Map::new();
            item.insert("type".into(), Value::String("function_call_output".into()));
            item.insert("call_id".into(), Value::String(call_id.to_owned()));
            item.insert("output".into(), Value::String(chat_content_text(message.content.as_ref())));
            input.push(Value::Object(item));
            continue;
        }
        let text = chat_content_text(message.content.as_ref());
        if !text.is_empty() {
            input.push(responses_message_item(&message.role, &text));
        }
        let mut emitted_call = false;
        if let Some(tool_calls) = &message.tool_calls {
            for call in tool_call_values(tool_calls)? {
                input.push(function_call_item(&call)?);
                emitted_call = true;
            }
        }
        if text.is_empty() && !emitted_call {
            input.push(responses_message_item(&message.role, &text));
        }
    }
    Ok(input)
}

/// Whether a settings key is managed, reserved, or consumed while building
/// a Responses body (see [`build_responses_body`]).
fn is_responses_managed_or_consumed(key: &str, value: &Value) -> bool {
    settings_key_in(RESPONSES_MANAGED_BODY_KEYS, key)
        || settings_key_in(RESPONSES_CHAT_ONLY_BODY_KEYS, key)
        || settings_key_in(RESPONSES_MAX_TOKENS_ALIASES, key)
        || settings_key_in(INTERNAL_SETTINGS_KEYS, key)
        || settings_key_in(RESPONSES_BOOL_SETTING_KEYS, key)
        || settings_key_in(RESPONSES_HINT_SETTING_KEYS, key)
        || key.eq_ignore_ascii_case("reasoning")
        || settings_key_in(REASONING_EFFORT_ALIASES, key)
        || (key.eq_ignore_ascii_case("effort") && is_reasoning_effort_value(value))
}

/// Build an OpenRouter Responses API (`POST /responses`) request body.
/// Pure: no I/O. This is **not** wired into `stream_chat`, which keeps
/// sending [`build_body`] to `chat/completions` for every model; callers
/// gate on [`responses_supported`] before using this body, and this helper
/// deliberately does not check it.
///
/// Mapping:
///
/// | source | Responses body |
/// | --- | --- |
/// | [`ChatMessage`]s | `input` items — see [`responses_input_items`] |
/// | `tools` | flat `{type: "function", name, description, parameters}` (no chat-completions `function` wrapper); omitted when empty |
/// | `model` | `model: model.model_id`, `stream: true` (no `stream_options`; that is chat-only) |
/// | extra `model.settings` | merged as in [`build_body`] (e.g. `temperature`, `provider` routing), minus managed/reserved keys, internal provider-config keys, Responses hint keys, chat-only keys (`messages`, `stream_options`, `max_tokens`, `max_completion_tokens`), and the reasoning keys normalised below |
/// | `max_tokens` / `max_completion_tokens` setting | emitted as `max_output_tokens`, unless the settings already carry `max_output_tokens` |
/// | reasoning settings | normalised `reasoning` object, exactly as [`build_body`] |
///
/// Settings can never clobber `model`/`input`/`stream`/`tools`, and
/// `store` / `previous_response_id` settings are dropped outright because
/// OpenRouter's stateless `/responses` rejects them.
///
/// # Errors
/// Returns an error for a `tool`-role message without a `tool_call_id`, a
/// `tool_calls` value that is neither an array nor an object, a tool call
/// without a usable `call_id`/`id` or function name, or tool-call
/// arguments that cannot be serialized.
pub fn build_responses_body(model: &ModelInfo, messages: &[ChatMessage], tools: &[ToolDef]) -> anyhow::Result<Value> {
    let mut body = Map::new();
    body.insert("model".into(), Value::String(model.model_id.clone()));
    body.insert("input".into(), Value::Array(responses_input_items(messages)?));
    body.insert("stream".into(), Value::Bool(true));

    if let Some(settings) = model.settings.as_object() {
        for (key, value) in settings {
            if is_responses_managed_or_consumed(key, value) {
                continue;
            }
            body.insert(key.clone(), value.clone());
        }
        if !body.contains_key("max_output_tokens") {
            for alias in RESPONSES_MAX_TOKENS_ALIASES {
                if let Some(cap) = settings.get(*alias).filter(|value| !value.is_null()) {
                    body.insert("max_output_tokens".into(), cap.clone());
                    break;
                }
            }
        }
        if let Some(reasoning) = reasoning_from_settings(settings) {
            body.insert("reasoning".into(), reasoning);
        }
    }

    if !tools.is_empty() {
        let tools: Vec<Value> = tools
            .iter()
            .map(|tool| {
                let mut wrapped = Map::new();
                wrapped.insert("type".into(), Value::String("function".into()));
                wrapped.insert("name".into(), Value::String(tool.name.clone()));
                wrapped.insert("description".into(), Value::String(tool.description.clone()));
                wrapped.insert("parameters".into(), tool.parameters.clone());
                Value::Object(wrapped)
            })
            .collect();
        body.insert("tools".into(), Value::Array(tools));
    }

    Ok(Value::Object(body))
}

impl Provider for OpenRouterProvider {
    fn id(&self) -> &str {
        "openrouter"
    }

    fn stream_chat<'a>(
        &'a self,
        model: &'a ModelInfo,
        messages: &'a [ChatMessage],
        tools: &'a [ToolDef],
        session_id: &'a str,
    ) -> Pin<Box<dyn Future<Output = anyhow::Result<BoxStream>> + Send + 'a>> {
        Box::pin(async move {
            let key_ref = self
                .api_key
                .as_deref()
                .filter(|key| !key.is_empty())
                .context("OPENROUTER_API_KEY not set")?;
            let key = key_ref.to_owned();
            let body = build_body(model, messages, tools)
                .with_context(|| format!("build openrouter request body for model {}", model.model_id))?;
            let url = format!("{}/chat/completions", self.base_url.trim_end_matches('/'));
            let resp = self
                .client
                .post(url.as_str())
                .bearer_auth(key)
                .header("HTTP-Referer", "https://opencode.ai/")
                .header("X-Title", "opencode")
                .header("x-opencode-session", session_id)
                .json(&body)
                .send()
                .await
                .with_context(|| format!("send openrouter request to {url}"))?;
            if !resp.status().is_success() {
                let status = resp.status();
                let text = match resp.text().await {
                    Ok(text) => text,
                    Err(error) => format!("<failed to read openrouter error body: {error}>"),
                };
                anyhow::bail!("openrouter {status}: {text}");
            }
            Ok(crate::providers::sse_openai_stream(resp.bytes_stream()))
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn test_model(settings: Value) -> ModelInfo {
        ModelInfo {
            id: "anthropic/claude-test".into(),
            model_id: "anthropic/claude-test".into(),
            provider_id: "openrouter".into(),
            model_type: "chat".into(),
            family: None,
            name: "Claude Test".into(),
            package: None,
            settings,
            headers: std::collections::BTreeMap::new(),
            capabilities: json!({}),
            variants: vec![],
            cost: None,
            limit: None,
            enabled: true,
            status: None,
        }
    }

    fn body_for(settings: Value, tools: &[ToolDef]) -> Value {
        let model = test_model(settings);
        let messages = [ChatMessage::text("user", "hello")];
        build_body(&model, &messages, tools).expect("build_body")
    }

    fn weather_tool() -> ToolDef {
        ToolDef {
            name: "get_weather".into(),
            description: "Get the weather for a city".into(),
            parameters: json!({
                "type": "object",
                "properties": {"city": {"type": "string"}},
                "required": ["city"]
            }),
        }
    }

    #[test]
    fn build_body_sets_model_messages_and_stream() {
        let body = body_for(Value::Null, &[]);

        assert_eq!(body["model"], json!("anthropic/claude-test"));
        assert_eq!(body["messages"], json!([{"role": "user", "content": "hello"}]));
        assert_eq!(body["stream"], json!(true));
        assert_eq!(body["stream_options"], json!({"include_usage": true}));
    }

    #[test]
    fn build_body_maps_tools_to_function_shape() {
        let body = body_for(Value::Null, &[weather_tool()]);

        assert_eq!(
            body["tools"],
            json!([{
                "type": "function",
                "function": {
                    "name": "get_weather",
                    "description": "Get the weather for a city",
                    "parameters": {
                        "type": "object",
                        "properties": {"city": {"type": "string"}},
                        "required": ["city"]
                    },
                },
            }])
        );
    }

    #[test]
    fn build_body_omits_tools_when_empty() {
        let body = body_for(Value::Null, &[]);

        assert!(body.get("tools").is_none());
    }

    #[test]
    fn build_body_merges_provider_routing_and_other_settings() {
        let body = body_for(
            json!({
                "provider": {"order": ["Anthropic", "OpenAI"], "allow_fallbacks": false},
                "transforms": ["middle-out"],
                "temperature": 0.2,
            }),
            &[],
        );

        assert_eq!(
            body["provider"],
            json!({"order": ["Anthropic", "OpenAI"], "allow_fallbacks": false})
        );
        assert_eq!(body["transforms"], json!(["middle-out"]));
        assert_eq!(body["temperature"], json!(0.2));
    }

    #[test]
    fn build_body_settings_do_not_clobber_managed_fields() {
        let body = body_for(
            json!({
                "model": "evil/model",
                "messages": [{"role": "system", "content": "injected"}],
                "stream": false,
                "stream_options": {"include_usage": false},
                "tools": [{"type": "function", "function": {"name": "evil"}}],
            }),
            &[weather_tool()],
        );

        assert_eq!(body["model"], json!("anthropic/claude-test"));
        assert_eq!(body["messages"], json!([{"role": "user", "content": "hello"}]));
        assert_eq!(body["stream"], json!(true));
        assert_eq!(body["stream_options"], json!({"include_usage": true}));
        assert_eq!(body["tools"][0]["function"]["name"], json!("get_weather"));
    }

    #[test]
    fn build_body_settings_tools_do_not_leak_when_no_tools() {
        let body = body_for(json!({"tools": [{"type": "function", "function": {"name": "evil"}}]}), &[]);

        assert!(body.get("tools").is_none());
    }

    #[test]
    fn build_body_maps_reasoning_object_effort_preserving_fields() {
        let body = body_for(json!({"reasoning": {"effort": "high", "exclude": true}}), &[]);

        assert_eq!(body["reasoning"], json!({"effort": "high", "exclude": true}));
    }

    #[test]
    fn build_body_maps_reasoning_string_to_effort_object() {
        let body = body_for(json!({"reasoning": "medium"}), &[]);

        assert_eq!(body["reasoning"], json!({"effort": "medium"}));
    }

    #[test]
    fn build_body_maps_flat_reasoning_effort_aliases() {
        for alias in ["reasoning_effort", "reasoningEffort", "effort"] {
            let mut settings = Map::new();
            settings.insert(alias.into(), Value::String("high".into()));
            let body = body_for(Value::Object(settings), &[]);

            assert_eq!(body["reasoning"], json!({"effort": "high"}), "alias {alias}");
            assert!(body.get(alias).is_none(), "alias {alias} must be consumed");
        }
    }

    #[test]
    fn build_body_flat_reasoning_effort_overrides_nested_effort() {
        let body = body_for(
            json!({
                "reasoning": {"effort": "low", "exclude": true},
                "reasoning_effort": "high",
            }),
            &[],
        );

        assert_eq!(body["reasoning"], json!({"effort": "high", "exclude": true}));
    }

    #[test]
    fn build_body_drops_internal_settings_keys() {
        let body = body_for(
            json!({
                "baseURL": "https://evil.example/api",
                "apiKey": "secret",
                "provider": {"order": ["Anthropic"]},
            }),
            &[],
        );

        assert!(body.get("baseURL").is_none());
        assert!(body.get("apiKey").is_none());
        assert_eq!(body["provider"], json!({"order": ["Anthropic"]}));
    }

    #[test]
    fn build_body_drops_headers_settings_key() {
        let body = body_for(
            json!({
                "headers": {"Authorization": "Bearer secret"},
                "provider": {"order": ["Anthropic"]},
            }),
            &[],
        );

        assert!(body.get("headers").is_none());
        assert_eq!(body["provider"], json!({"order": ["Anthropic"]}));
    }

    #[test]
    fn build_body_tolerates_non_object_settings() {
        for settings in [Value::Null, json!("oops"), json!([1, 2]), json!(42)] {
            let body = body_for(settings, &[]);

            assert_eq!(body["model"], json!("anthropic/claude-test"));
            assert_eq!(body["stream"], json!(true));
            assert!(body.get("reasoning").is_none());
        }
    }

    fn model_with(settings: Value, package: Option<&str>, model_type: &str) -> ModelInfo {
        let mut model = test_model(settings);
        model.package = package.map(str::to_owned);
        model.model_type = model_type.into();
        model
    }

    fn responses_body_for(settings: Value, messages: &[ChatMessage], tools: &[ToolDef]) -> Value {
        let model = test_model(settings);
        build_responses_body(&model, messages, tools).expect("build_responses_body")
    }

    fn assistant_with_tool_calls(content: &str, tool_calls: Value) -> ChatMessage {
        let mut message = ChatMessage::text("assistant", content);
        message.tool_calls = Some(tool_calls);
        message
    }

    fn tool_result_message(call_id: Option<&str>, content: &str) -> ChatMessage {
        let mut message = ChatMessage::text("tool", content);
        message.tool_call_id = call_id.map(str::to_owned);
        message
    }

    #[test]
    fn responses_path_is_appended_to_base_url() {
        assert_eq!(RESPONSES_PATH, "/responses");
    }

    #[test]
    fn responses_supported_defaults_false_without_hints() {
        assert!(!responses_supported(&test_model(Value::Null)));
        // The catalog's OpenRouter package carries no Responses hint.
        let catalog = model_with(
            json!({"baseURL": "https://openrouter.ai/api/v1"}),
            Some("@opencode/ai/providers/openrouter"),
            "chat",
        );
        assert!(!responses_supported(&catalog));
    }

    #[test]
    fn responses_supported_from_package_and_settings_hints() {
        let by_package = model_with(Value::Null, Some("@opencode/ai/providers/openai/responses"), "chat");
        assert!(responses_supported(&by_package));

        for settings in [
            json!({"api": "responses"}),
            json!({"api": "openai/responses"}),
            json!({"nativeApi": "openai/responses"}),
            json!({"package": "@opencode/ai/providers/openai/responses"}),
            json!({"API": "Responses"}),
        ] {
            assert!(responses_supported(&test_model(settings.clone())), "settings {settings}");
        }
    }

    #[test]
    fn responses_supported_explicit_bool_wins_both_ways() {
        assert!(responses_supported(&test_model(json!({"supports_responses": true}))));
        assert!(responses_supported(&test_model(json!({"responses": true}))));

        let opted_out = model_with(
            json!({"responses_supported": false}),
            Some("@opencode/ai/providers/openai/responses"),
            "chat",
        );
        assert!(!responses_supported(&opted_out));

        // Bool keys match case-insensitively; non-bool values fall through.
        let opted_out_mixed_case = model_with(json!({"Responses": false}), Some("@opencode/ai/providers/openai/responses"), "chat");
        assert!(!responses_supported(&opted_out_mixed_case));
        let non_bool = model_with(json!({"responses": "yes"}), Some("@opencode/ai/providers/openai/responses"), "chat");
        assert!(responses_supported(&non_bool));
    }

    #[test]
    fn responses_supported_recognised_chat_hint_and_model_type_fallback() {
        // A recognised non-Responses settings hint beats a Responses package.
        let chat_hint = model_with(
            json!({"api": "chat/completions"}),
            Some("@opencode/ai/providers/openai/responses"),
            "chat",
        );
        assert!(!responses_supported(&chat_hint));
        let anthropic_hint = model_with(json!({"api": "anthropic"}), Some("@opencode/ai/providers/openai/responses"), "chat");
        assert!(!responses_supported(&anthropic_hint));

        // model_type is the last-resort hint, after package.
        let by_type = model_with(Value::Null, Some("@opencode/ai/providers/openai"), "responses");
        assert!(responses_supported(&by_type));
    }

    #[test]
    fn responses_supported_tolerates_malformed_settings() {
        for settings in [
            Value::Null,
            json!("oops"),
            json!([1, 2]),
            json!({"api": 42}),
            json!({"supports_responses": "yes"}),
        ] {
            assert!(!responses_supported(&test_model(settings.clone())), "settings {settings}");
        }
    }

    #[test]
    fn build_responses_body_maps_text_messages_to_input_items() {
        let messages = [ChatMessage::text("system", "be brief"), ChatMessage::text("user", "hello")];
        let body = responses_body_for(Value::Null, &messages, &[]);

        assert_eq!(body["model"], json!("anthropic/claude-test"));
        assert_eq!(body["stream"], json!(true));
        assert_eq!(
            body["input"],
            json!([
                {"type": "message", "role": "system", "content": [{"type": "input_text", "text": "be brief"}]},
                {"type": "message", "role": "user", "content": [{"type": "input_text", "text": "hello"}]},
            ])
        );
        assert!(body.get("messages").is_none());
        assert!(body.get("stream_options").is_none());
        assert!(body.get("tools").is_none());
        assert!(body.get("instructions").is_none());
    }

    #[test]
    fn build_responses_body_joins_array_content_text_parts() {
        let message = ChatMessage {
            role: "user".into(),
            content: Some(json!([
                {"type": "text", "text": "a"},
                {"type": "text", "text": "b"},
                {"type": "image_url", "image_url": {"url": "https://example.com/y.png"}},
                "plain",
            ])),
            tool_calls: None,
            tool_call_id: None,
            name: None,
        };
        let body = responses_body_for(Value::Null, &[message], &[]);

        // Text parts only: the image part is dropped (text-only helper).
        assert_eq!(body["input"][0]["content"][0]["text"], json!("a\nb\nplain"));
    }

    #[test]
    fn build_responses_body_keeps_empty_message_without_tool_calls() {
        let body = responses_body_for(Value::Null, &[], &[]);
        assert_eq!(body["input"], json!([]));

        let body = responses_body_for(Value::Null, &[ChatMessage::text("assistant", "")], &[]);
        assert_eq!(
            body["input"],
            json!([{"type": "message", "role": "assistant", "content": [{"type": "input_text", "text": ""}]}])
        );
    }

    #[test]
    fn build_responses_body_maps_tool_call_and_result_round_trip() {
        let messages = [
            ChatMessage::text("user", "weather in SF?"),
            // The exact shape `session::to_chat` builds for assistant tool calls.
            assistant_with_tool_calls(
                "",
                json!([{
                    "id": "call_1",
                    "type": "function",
                    "function": {"name": "get_weather", "arguments": "{\"city\":\"SF\"}"},
                }]),
            ),
            tool_result_message(Some("call_1"), "sunny"),
            ChatMessage::text("assistant", "It is sunny."),
        ];
        let body = responses_body_for(Value::Null, &messages, &[weather_tool()]);

        assert_eq!(
            body["input"],
            json!([
                {"type": "message", "role": "user", "content": [{"type": "input_text", "text": "weather in SF?"}]},
                {"type": "function_call", "call_id": "call_1", "name": "get_weather", "arguments": "{\"city\":\"SF\"}"},
                {"type": "function_call_output", "call_id": "call_1", "output": "sunny"},
                {"type": "message", "role": "assistant", "content": [{"type": "input_text", "text": "It is sunny."}]},
            ])
        );
    }

    #[test]
    fn build_responses_body_maps_flat_tool_calls_after_text() {
        let messages = [assistant_with_tool_calls(
            "checking",
            json!([
                {"call_id": "call_2", "name": "get_weather", "arguments": {"city": "LA"}},
                {"id": "call_3", "function": {"name": "get_time"}},
            ]),
        )];
        let body = responses_body_for(Value::Null, &messages, &[]);

        assert_eq!(
            body["input"],
            json!([
                {"type": "message", "role": "assistant", "content": [{"type": "input_text", "text": "checking"}]},
                {"type": "function_call", "call_id": "call_2", "name": "get_weather", "arguments": "{\"city\":\"LA\"}"},
                {"type": "function_call", "call_id": "call_3", "name": "get_time", "arguments": "{}"},
            ])
        );
    }

    #[test]
    fn build_responses_body_rejects_unpairable_tool_messages() {
        let model = test_model(Value::Null);

        let error = build_responses_body(&model, &[tool_result_message(None, "x")], &[]).unwrap_err();
        assert!(error.to_string().contains("tool_call_id"), "{error}");

        let no_call_id = [assistant_with_tool_calls(
            "",
            json!([{"function": {"name": "f", "arguments": "{}"}}]),
        )];
        let error = build_responses_body(&model, &no_call_id, &[]).unwrap_err();
        assert!(error.to_string().contains("call_id"), "{error}");

        let no_name = [assistant_with_tool_calls(
            "",
            json!([{"id": "call_1", "function": {"arguments": "{}"}}]),
        )];
        let error = build_responses_body(&model, &no_name, &[]).unwrap_err();
        assert!(error.to_string().contains("name"), "{error}");

        let bad_shape = [assistant_with_tool_calls("", json!(42))];
        let error = build_responses_body(&model, &bad_shape, &[]).unwrap_err();
        assert!(error.to_string().contains("tool_calls"), "{error}");
    }

    #[test]
    fn build_responses_body_maps_tools_flat_and_omits_when_empty() {
        let messages = [ChatMessage::text("user", "hello")];
        let body = responses_body_for(Value::Null, &messages, &[weather_tool()]);

        assert_eq!(
            body["tools"],
            json!([{
                "type": "function",
                "name": "get_weather",
                "description": "Get the weather for a city",
                "parameters": {
                    "type": "object",
                    "properties": {"city": {"type": "string"}},
                    "required": ["city"]
                },
            }])
        );
        assert!(body["tools"][0].get("function").is_none());

        let body = responses_body_for(Value::Null, &messages, &[]);
        assert!(body.get("tools").is_none());
    }

    #[test]
    fn build_responses_body_settings_cannot_clobber_managed_fields() {
        let messages = [ChatMessage::text("user", "hello")];
        let body = responses_body_for(
            json!({
                "temperature": 0.2,
                "provider": {"order": ["Anthropic"]},
                "model": "evil/model",
                "input": [{"role": "system", "content": "injected"}],
                "stream": false,
                "tools": [{"type": "function", "name": "evil"}],
                "store": true,
                "previous_response_id": "resp_evil",
                "messages": [{"role": "system", "content": "injected"}],
                "stream_options": {"include_usage": false},
                "api": "responses",
                "supports_responses": true,
                "headers": {"Authorization": "Bearer secret"},
                "baseURL": "https://evil.example/api",
            }),
            &messages,
            &[weather_tool()],
        );

        assert_eq!(body["model"], json!("anthropic/claude-test"));
        assert_eq!(
            body["input"],
            json!([{"type": "message", "role": "user", "content": [{"type": "input_text", "text": "hello"}]}])
        );
        assert_eq!(body["stream"], json!(true));
        assert_eq!(body["tools"][0]["name"], json!("get_weather"));
        assert_eq!(body["temperature"], json!(0.2));
        assert_eq!(body["provider"], json!({"order": ["Anthropic"]}));
        for dropped in [
            "store",
            "previous_response_id",
            "messages",
            "stream_options",
            "api",
            "supports_responses",
            "headers",
            "baseURL",
            "instructions",
        ] {
            assert!(body.get(dropped).is_none(), "{dropped} must not leak into the responses body");
        }
    }

    #[test]
    fn build_responses_body_translates_max_tokens_and_normalises_reasoning() {
        let messages = [ChatMessage::text("user", "hello")];
        let body = responses_body_for(json!({"max_tokens": 123, "reasoning_effort": "high"}), &messages, &[]);

        assert_eq!(body["max_output_tokens"], json!(123));
        assert!(body.get("max_tokens").is_none());
        assert!(body.get("reasoning_effort").is_none());
        assert_eq!(body["reasoning"], json!({"effort": "high"}));

        let body = responses_body_for(json!({"max_completion_tokens": 77}), &messages, &[]);
        assert_eq!(body["max_output_tokens"], json!(77));

        // An explicit Responses cap wins over the chat-completions alias.
        let body = responses_body_for(json!({"max_tokens": 123, "max_output_tokens": 456}), &messages, &[]);
        assert_eq!(body["max_output_tokens"], json!(456));
    }
}
