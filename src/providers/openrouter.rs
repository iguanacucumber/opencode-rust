use crate::types::*;
use anyhow::Context;
use serde_json::{Map, Value};

use std::future::Future;
use std::pin::Pin;
use std::sync::{Arc, RwLock};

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
/// Flat spellings of the reasoning token budget accepted in settings
/// (top-level and inside a `reasoning` object). They are consumed and
/// re-emitted as OpenRouter's `reasoning: { "max_tokens": .. }`: OpenRouter's
/// reasoning object takes `effort` / `max_tokens` / `exclude`, and has no
/// `budget_tokens` key (that is the Anthropic spelling), so `budget_tokens`
/// is only an input alias here and never reaches the wire.
const REASONING_BUDGET_ALIASES: &[&str] = &["budget_tokens", "budgetTokens"];

/// Responses API path relative to the provider `base_url`
/// (`POST {base_url}/responses`). Used by [`OpenRouterProvider::stream_chat`]
/// when [`responses_supported`] holds for the model; otherwise the live
/// path stays `chat/completions` (see [`build_responses_body`]).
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
    pub retry: crate::providers::RetryPolicy,
    /// Instance-local override set by [`OpenRouterProvider::set_integration_credential`].
    integration_credential: Arc<RwLock<Option<String>>>,
    /// Whether this provider consults the process-wide active credential map
    /// populated by `Registry::apply_active_credentials`. On for production
    /// construction (`from_env`), off for direct test `new` constructors so
    /// tests with explicit keys stay isolated unless they opt in.
    registry_credentials: bool,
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
            retry: crate::providers::RetryPolicy::from_env(),
            integration_credential: Arc::new(RwLock::new(None)),
            registry_credentials: true,
        }
    }
    // Test-only constructor: used by unit tests here and in `routes_misc`;
    // kept alongside `from_env` for parity with the other providers.
    #[allow(dead_code)]
    pub fn new(api_key: Option<String>, base_url: impl Into<String>) -> Self {
        Self {
            client: crate::http_client(),
            api_key,
            base_url: base_url.into(),
            retry: crate::providers::RetryPolicy::from_env(),
            integration_credential: Arc::new(RwLock::new(None)),
            registry_credentials: false,
        }
    }

    /// Opt this provider into process-wide DB-derived active credentials
    /// (integration `openrouter`).
    #[must_use]
    #[allow(dead_code)]
    pub fn with_registry_credentials(mut self) -> Self {
        self.registry_credentials = true;
        self
    }

    /// Set or clear an instance-local credential override (active stored key
    /// for integration `openrouter`). `None` clears the override so the
    /// provider falls back to registry credentials / configured key.
    #[allow(dead_code)]
    pub fn set_integration_credential(&self, key: Option<String>) {
        let mut guard = self.integration_credential.write().unwrap_or_else(|poisoned| poisoned.into_inner());
        *guard = key.filter(|key| !key.is_empty());
    }

    /// Request-time API key: instance override, then active `openrouter`
    /// credential applied through the registry, then configured/env key.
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
            if let Some(key) = crate::providers::integration_credential_key("openrouter") {
                return Some(key);
            }
        }
        self.api_key.as_deref().filter(|key| !key.is_empty()).map(ToOwned::to_owned)
    }

    /// Replace the provider's retry budget (builder form; used by tests to
    /// keep retries immediate).
    #[must_use]
    #[allow(dead_code)]
    pub fn with_retry_policy(mut self, retry: crate::providers::RetryPolicy) -> Self {
        self.retry = retry;
        self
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
///    reasoning-effort / reasoning-budget aliases below.
/// 3. Normalized `reasoning` derived from settings: an existing
///    `reasoning` object is preserved, a `reasoning` string becomes
///    `{"effort": <string>}`, and a flat `reasoning_effort` /
///    `reasoningEffort` / `effort` value sets `effort` on that object. A
///    `budget_tokens` / `budgetTokens` budget (nested in `reasoning` or flat)
///    is mapped to the OpenRouter reasoning key `max_tokens` (see
///    [`reasoning_from_settings`]), preserving any `effort` alongside it.
/// 4. Explicit `tools`, mapped to OpenAI function shape; omitted when empty.
fn chat_body_with_messages(
    model: &ModelInfo,
    tools: &[ToolDef],
    customs: &crate::providers::freeform::CustomTools,
    messages: Value,
) -> anyhow::Result<Value> {
    let mut stream_options = Map::new();
    stream_options.insert("include_usage".into(), Value::Bool(true));

    let mut body = Map::new();
    body.insert("model".into(), Value::String(model.model_id.clone()));
    body.insert("messages".into(), messages);
    body.insert("stream".into(), Value::Bool(true));
    body.insert("stream_options".into(), Value::Object(stream_options));

    if let Some(settings) = model.settings.as_object() {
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
            .map(|tool| crate::providers::freeform::chat_tool(tool, customs.get(&tool.name)))
            .collect();
        body.insert("tools".into(), Value::Array(tools));
    }

    Ok(Value::Object(body))
}

pub fn build_body(model: &ModelInfo, messages: &[ChatMessage], tools: &[ToolDef]) -> anyhow::Result<Value> {
    let (folded_tools, folded) = crate::providers::tool_updates::fold_all(messages, tools);
    let customs = crate::providers::freeform::custom_tools(model, &folded_tools);
    let messages =
        crate::providers::openai_compatible_messages_value(&folded, &customs).context("serialize chat messages for openrouter request")?;
    chat_body_with_messages(model, &folded_tools, &customs, messages)
}

fn build_body_owned(model: &ModelInfo, messages: Vec<ChatMessage>, tools: &[ToolDef]) -> anyhow::Result<Value> {
    let (folded_tools, folded) = crate::providers::tool_updates::fold_all(&messages, tools);
    let customs = crate::providers::freeform::custom_tools(model, &folded_tools);
    let messages = crate::providers::openai_compatible_messages_value_owned(folded, &customs)
        .context("serialize chat messages for openrouter request")?;
    chat_body_with_messages(model, &folded_tools, &customs, messages)
}

fn is_managed_or_consumed(key: &str, value: &Value) -> bool {
    MANAGED_BODY_KEYS.contains(&key)
        || INTERNAL_SETTINGS_KEYS.contains(&key)
        || key == "reasoning"
        || REASONING_EFFORT_ALIASES.contains(&key)
        || REASONING_BUDGET_ALIASES.contains(&key)
        || (key == "effort" && is_reasoning_effort_value(value))
}

fn is_reasoning_effort_value(value: &Value) -> bool {
    match value {
        Value::String(s) => !s.is_empty(),
        Value::Number(_) => true,
        _ => false,
    }
}

/// A reasoning budget is a positive token count; anything else (zero,
/// negative, fractional, or non-numeric) is dropped rather than emitted as
/// an invalid `reasoning.max_tokens`.
fn is_reasoning_budget_value(value: &Value) -> bool {
    value.as_u64().is_some_and(|budget| budget > 0)
}

/// Normalize settings' reasoning configuration to OpenRouter's
/// `reasoning: { ... }` object, or `None` when settings carry no reasoning.
///
/// OpenRouter's reasoning object takes `effort` / `max_tokens` / `exclude`
/// (other keys present in a settings `reasoning` object are preserved
/// as-is). A token budget may be spelled Anthropic-style as
/// `budget_tokens` (or `budgetTokens`), either nested
/// (`reasoning: { "budget_tokens": N }`) or flat (top-level
/// `budget_tokens` in settings); it is mapped onto the OpenRouter key
/// `max_tokens` and the `budget_tokens` spelling never reaches the wire.
/// `effort` and the budget are independent fields: when both are given,
/// both are emitted (`{"effort": .., "max_tokens": ..}`).
///
/// Budget precedence, highest first: a valid flat `budget_tokens` /
/// `budgetTokens`, then an explicit nested `reasoning.max_tokens`, then a
/// valid nested `reasoning.budget_tokens` alias. (Flat-over-nested mirrors
/// flat effort; native-over-alias mirrors the Responses max-token
/// translation.) Only positive integer budgets count
/// ([`is_reasoning_budget_value`]); an invalid budget is dropped.
fn reasoning_from_settings(settings: &Map<String, Value>) -> Option<Value> {
    let flat_effort = settings
        .get("reasoning_effort")
        .or_else(|| settings.get("reasoningEffort"))
        .or_else(|| settings.get("effort"))
        .filter(|value| is_reasoning_effort_value(value));

    let mut flat_budget: Option<Value> = None;
    for alias in REASONING_BUDGET_ALIASES {
        if let Some(value) = settings.get(*alias).filter(|value| is_reasoning_budget_value(value)) {
            flat_budget = Some(value.clone());
            break;
        }
    }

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

    // Consume every nested budget spelling (never emitted), remembering the
    // first valid one as the alias-tier candidate for `max_tokens`.
    let mut nested_budget: Option<Value> = None;
    for alias in REASONING_BUDGET_ALIASES {
        if let Some(value) = reasoning.remove(*alias) {
            if nested_budget.is_none() && is_reasoning_budget_value(&value) {
                nested_budget = Some(value);
            }
        }
    }
    if let Some(budget) = flat_budget {
        reasoning.insert("max_tokens".into(), budget);
    } else if !reasoning.contains_key("max_tokens") {
        if let Some(budget) = nested_budget {
            reasoning.insert("max_tokens".into(), budget);
        }
    }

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
    crate::providers::message_content_text(content)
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
fn tool_call_values(tool_calls: &Value) -> anyhow::Result<&[Value]> {
    match tool_calls {
        Value::Array(calls) => Ok(calls.as_slice()),
        Value::Object(_) => Ok(std::slice::from_ref(tool_calls)),
        Value::Null => Ok(&[]),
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
fn custom_tool_call_item(call: &Value, custom: &crate::providers::freeform::CustomTool) -> anyhow::Result<Value> {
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
    let input = match function
        .and_then(|function| function.get("arguments"))
        .or_else(|| call.get("arguments"))
    {
        Some(Value::String(arguments)) if !arguments.is_empty() => {
            serde_json::from_str(arguments).unwrap_or_else(|_| Value::String(arguments.clone()))
        }
        Some(Value::String(_)) | None | Some(Value::Null) => serde_json::json!({}),
        Some(other) => other.clone(),
    };
    let mut item = Map::new();
    item.insert("type".into(), Value::String("custom_tool_call".into()));
    item.insert("call_id".into(), Value::String(call_id.to_owned()));
    item.insert("name".into(), Value::String(name.to_owned()));
    item.insert("input".into(), Value::String(crate::providers::freeform::raw_input(custom, &input)));
    item.insert("status".into(), Value::String("completed".into()));
    Ok(Value::Object(item))
}

fn responses_input_items_with_custom(
    messages: &[ChatMessage],
    customs: &crate::providers::freeform::CustomTools,
    declares_in_place: bool,
) -> anyhow::Result<Vec<Value>> {
    let mut input = Vec::new();
    let mut custom_call_ids: std::collections::HashSet<String> = std::collections::HashSet::new();
    let mut tool_update_state = crate::providers::tool_updates::ResponsesToolUpdates::new(declares_in_place);
    for message in messages {
        if let Some(changes) = crate::providers::tool_updates::parse_marker(message) {
            input.extend(tool_update_state.lower(&changes, |tool| {
                crate::providers::freeform::responses_tool(tool, customs.get(&tool.name))
            }));
            continue;
        }
        if message.role == "tool" || message.role == "function" {
            let call_id = message
                .tool_call_id
                .as_deref()
                .filter(|id| !id.is_empty())
                .ok_or_else(|| anyhow::anyhow!("openrouter responses: tool message missing tool_call_id"))?;
            let custom_output = message.name.as_deref().is_some_and(|name| customs.contains_key(name)) || custom_call_ids.contains(call_id);
            let mut item = Map::new();
            item.insert(
                "type".into(),
                Value::String(if custom_output {
                    "custom_tool_call_output".into()
                } else {
                    "function_call_output".into()
                }),
            );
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
                let name = crate::providers::freeform::custom_call_name(call);
                if let Some(custom) = name.and_then(|name| customs.get(name)) {
                    let item = custom_tool_call_item(call, custom)?;
                    if let Some(call_id) = item.get("call_id").and_then(Value::as_str) {
                        custom_call_ids.insert(call_id.to_owned());
                    }
                    input.push(item);
                } else {
                    input.push(function_call_item(call)?);
                }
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
        || settings_key_in(REASONING_BUDGET_ALIASES, key)
        || (key.eq_ignore_ascii_case("effort") && is_reasoning_effort_value(value))
}

/// Build an OpenRouter Responses API (`POST /responses`) request body.
/// Pure: no I/O. `stream_chat` uses this body only when
/// [`responses_supported`] holds for the model, and keeps sending
/// [`build_body`] to `chat/completions` otherwise; this helper
/// deliberately does not check [`responses_supported`] itself.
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
    let (planned_tools, planned_messages) = crate::providers::tool_updates::plan_responses(model, messages, tools);
    let declares_in_place = crate::providers::tool_updates::responses_declares_in_place(model);
    let all_tools = crate::providers::tool_updates::tools_with_markers(&planned_tools, &planned_messages);
    let customs = crate::providers::freeform::custom_tools(model, &all_tools);
    let mut input = Vec::new();
    let declared_in_place = declares_in_place && !planned_tools.is_empty();
    if declared_in_place {
        input.push(crate::providers::tool_updates::responses_additional_tools(
            planned_tools
                .iter()
                .map(|tool| crate::providers::freeform::responses_tool(tool, customs.get(&tool.name)))
                .collect(),
        ));
    }
    input.extend(responses_input_items_with_custom(&planned_messages, &customs, declared_in_place)?);
    let mut body = Map::new();
    body.insert("model".into(), Value::String(model.model_id.clone()));
    body.insert("input".into(), Value::Array(input));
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

    if !declares_in_place && !planned_tools.is_empty() {
        let tools: Vec<Value> = planned_tools
            .iter()
            .map(|tool| crate::providers::freeform::responses_tool(tool, customs.get(&tool.name)))
            .collect();
        body.insert("tools".into(), Value::Array(tools));
    }

    Ok(Value::Object(body))
}

fn set_header(headers: &mut Vec<(String, String)>, name: &str, value: &str) {
    if let Some(slot) = headers.iter_mut().find(|(existing, _)| existing.eq_ignore_ascii_case(name)) {
        *slot = (name.to_owned(), value.to_owned());
    } else {
        headers.push((name.to_owned(), value.to_owned()));
    }
}

/// Trace-context pairs to send on an OpenRouter request: `trace_headers`
/// minus any name already carried by `model.headers` (case-insensitive;
/// model headers win) and minus repeats within `trace_headers` itself
/// (first occurrence wins).
fn applicable_trace_headers<'a>(model: &ModelInfo, trace_headers: &'a [(String, String)]) -> Vec<&'a (String, String)> {
    let mut applied: Vec<String> = Vec::new();
    let mut out = Vec::new();
    for pair in trace_headers {
        let name = &pair.0;
        if model.headers.keys().any(|existing| existing.eq_ignore_ascii_case(name)) {
            continue;
        }
        if applied.iter().any(|existing| existing.eq_ignore_ascii_case(name)) {
            continue;
        }
        applied.push(name.clone());
        out.push(pair);
    }
    out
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
            let key = self.resolved_api_key().context("OPENROUTER_API_KEY not set")?;
            let use_responses = responses_supported(model);
            let base = self.base_url.trim_end_matches('/');
            let mut messages = Some(messages);
            let (mut body, url) = if use_responses {
                let body = build_responses_body(model, messages.as_ref().map(Vec::as_slice).unwrap_or(&[]), tools)
                    .with_context(|| format!("build openrouter responses request body for model {}", model.model_id))?;
                (body, format!("{base}{RESPONSES_PATH}"))
            } else {
                let body = build_body_owned(model, messages.take().unwrap_or_default(), tools)
                    .with_context(|| format!("build openrouter request body for model {}", model.model_id))?;
                (body, format!("{base}/chat/completions"))
            };
            // `stream_chat` has no variant parameter, so the selected variant
            // comes from `model.settings["variant"]` when present as a string.
            // Apply it after the body is built, and drop the selector itself:
            // `variant` is session state, not an OpenRouter request field, so
            // it must not leak into the wire body via the settings passthrough.
            let variant_id = model
                .settings
                .get("variant")
                .and_then(Value::as_str)
                .filter(|variant_id| !variant_id.is_empty());
            if variant_id.is_some() {
                apply_variant(model, variant_id, &mut body);
                if let Some(body) = body.as_object_mut() {
                    body.remove("variant");
                }
            }
            drop(messages);
            let request_body = crate::providers::serialize_json_chunks(body).context("serialize openrouter request body")?;
            let content_length = request_body.len();
            let mut header_list: Vec<(String, String)> = Vec::new();
            set_header(&mut header_list, "HTTP-Referer", "https://opencode.ai/");
            set_header(&mut header_list, "X-Title", "opencode");
            set_header(&mut header_list, "x-opencode-session", session_id);
            // Caller (provider/model config) headers override defaults,
            // including Authorization and Content-Type.
            for (name, value) in model.headers.iter() {
                set_header(&mut header_list, name, value);
            }
            if !header_list.iter().any(|(name, _)| name.eq_ignore_ascii_case("authorization")) {
                set_header(&mut header_list, "Authorization", &format!("Bearer {key}"));
            }
            if !header_list.iter().any(|(name, _)| name.eq_ignore_ascii_case("content-type")) {
                set_header(&mut header_list, "content-type", "application/json");
            }
            if !header_list.iter().any(|(name, _)| name.eq_ignore_ascii_case("content-length")) {
                set_header(&mut header_list, "Content-Length", &content_length.to_string());
            }
            // Echo inbound trace context, guarded against duplicates in
            // `model.headers` and repeats (see `applicable_trace_headers`).
            for (name, value) in applicable_trace_headers(model, trace_headers) {
                set_header(&mut header_list, name, value);
            }
            let resp = crate::providers::with_retry(&self.retry, || {
                let mut request = self.client.post(url.as_str());
                for (name, value) in &header_list {
                    if let (Ok(name), Ok(value)) = (
                        reqwest::header::HeaderName::from_bytes(name.as_bytes()),
                        reqwest::header::HeaderValue::from_str(value),
                    ) {
                        request = request.header(name, value);
                    }
                }
                request.body(request_body.reqwest_body()).send()
            })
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
            let custom_fields = crate::providers::freeform::custom_fields(model, tools);
            if use_responses {
                Ok(responses_sse_stream(resp.bytes_stream(), custom_fields))
            } else {
                Ok(crate::providers::sse_openai_stream_with_custom(resp.bytes_stream(), custom_fields))
            }
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use std::io::{Read, Write};
    use std::sync::{Arc, Mutex};
    use std::time::Duration;

    fn test_model(settings: Value) -> ModelInfo {
        ModelInfo {
            id: "anthropic/claude-test".into(),
            model_id: "anthropic/claude-test".into(),
            provider_id: "openrouter".into(),
            model_type: "chat".into(),
            family: None,
            name: "Claude Test".into(),
            package: None,
            settings: settings.into(),
            headers: std::collections::BTreeMap::new().into(),
            capabilities: json!({}).into(),
            variants: Arc::from([]),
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
            freeform: None,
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
                    "strict": false,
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

    /// One-shot fake HTTP server on an ephemeral port (pattern copied from
    /// the `providers::go` tests): captures the raw request before
    /// responding, then replies `200` with a canned body.
    struct FakeServer {
        base_url: String,
        captured_request: Arc<Mutex<String>>,
    }

    impl FakeServer {
        fn captured(&self) -> String {
            self.captured_request.lock().expect("capture lock").clone()
        }

        fn captured_header(&self, name: &str) -> Option<String> {
            self.captured().lines().skip(1).find_map(|line| {
                let (existing, value) = line.split_once(':')?;
                existing.trim().eq_ignore_ascii_case(name).then(|| value.trim().to_owned())
            })
        }

        fn captured_body(&self) -> Value {
            let captured = self.captured();
            let (_, body) = captured.split_once("\r\n\r\n").expect("request header/body separator");
            serde_json::from_str(body).expect("request body is JSON")
        }
    }

    fn find_header_end(buffer: &[u8]) -> Option<usize> {
        buffer.windows(4).position(|window| window == &b"\r\n\r\n"[..])
    }

    fn request_content_length(header_block: &[u8]) -> usize {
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

    fn spawn_fake_server(content_type: &str, body: String) -> FakeServer {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("bind fake server");
        let port = listener.local_addr().expect("fake server addr").port();
        let captured_request = Arc::new(Mutex::new(String::new()));
        let captured_for_thread = Arc::clone(&captured_request);
        let content_type = content_type.to_owned();
        std::thread::spawn(move || {
            let Ok((mut stream, _)) = listener.accept() else {
                return;
            };
            let _ = stream.set_read_timeout(Some(Duration::from_millis(500)));
            let mut request = Vec::new();
            let mut chunk = [0u8; 4096];
            loop {
                if let Some(header_end) = find_header_end(&request) {
                    if request.len() >= header_end + 4 + request_content_length(&request[..header_end]) {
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
                "HTTP/1.1 200 OK\r\nContent-Type: {content_type}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            );
            let _ = stream.write_all(response.as_bytes());
            let _ = stream.flush();
        });
        FakeServer {
            base_url: format!("http://127.0.0.1:{port}"),
            captured_request,
        }
    }

    #[tokio::test]
    async fn stream_chat_posts_to_responses_when_supported() {
        use futures_util::StreamExt as _;
        let sse = concat!(
            "event: response.output_text.delta\n",
            "data: {\"type\":\"response.output_text.delta\",\"delta\":\"Hel\",\"item_id\":\"msg_1\",\"output_index\":0}\n\n",
            "data: {\"type\":\"response.output_text.delta\",\"delta\":\"lo\",\"item_id\":\"msg_1\",\"output_index\":0}\n\n",
            "data: {\"type\":\"response.completed\",\"response\":{\"id\":\"resp_1\",\"status\":\"completed\",\"usage\":{\"input_tokens\":1,\"output_tokens\":2,\"total_tokens\":3}}}\n\n",
        );
        let server = spawn_fake_server("text/event-stream", sse.to_owned());
        let provider = OpenRouterProvider::new(Some("test-key-responses".into()), server.base_url.clone());
        let model = test_model(json!({"supports_responses": true}));
        let messages = [ChatMessage::text("user", "hello")];

        let stream = tokio::time::timeout(
            Duration::from_secs(2),
            provider.stream_chat(&model, &messages, &[], "ses_or_responses", &[]),
        )
        .await
        .expect("responses request timed out")
        .expect("responses stream opens");
        let results: Vec<anyhow::Result<StreamEvent>> = tokio::time::timeout(Duration::from_secs(2), stream.collect())
            .await
            .expect("responses stream timed out");
        let events: Vec<StreamEvent> = results
            .into_iter()
            .collect::<anyhow::Result<Vec<_>>>()
            .expect("responses events parse");

        assert_eq!(events.len(), 4, "{events:?}");
        assert!(matches!(&events[0], StreamEvent::TextDelta(text) if text == "Hel"));
        assert!(matches!(&events[1], StreamEvent::TextDelta(text) if text == "lo"));
        assert!(
            matches!(&events[2], StreamEvent::Usage(usage) if *usage == json!({"input_tokens": 1, "output_tokens": 2, "total_tokens": 3}))
        );
        assert!(matches!(&events[3], StreamEvent::Done { finish_reason: Some(reason) } if reason == "stop"));

        let captured = server.captured();
        assert!(captured.starts_with("POST /responses"), "request: {captured}");
        assert_eq!(
            server.captured_header("Authorization").as_deref(),
            Some("Bearer test-key-responses")
        );
        assert_eq!(server.captured_header("x-opencode-session").as_deref(), Some("ses_or_responses"));
        let body = server.captured_body();
        assert_eq!(body["model"], json!("anthropic/claude-test"));
        assert_eq!(
            body["input"],
            json!([{"type": "message", "role": "user", "content": [{"type": "input_text", "text": "hello"}]}])
        );
        assert!(body.get("messages").is_none(), "responses body must not carry messages: {body}");
    }

    #[tokio::test]
    async fn stream_chat_posts_to_chat_completions_by_default() {
        use futures_util::StreamExt as _;
        let server = spawn_fake_server(
            "text/event-stream",
            "data: {\"choices\":[{\"delta\":{\"content\":\"hi\"}}]}\n\n".to_owned(),
        );
        let provider = OpenRouterProvider::new(Some("test-key-chat".into()), server.base_url.clone());
        let model = test_model(Value::Null);
        let messages = [ChatMessage::text("user", "hello")];

        let stream = tokio::time::timeout(
            Duration::from_secs(2),
            provider.stream_chat(&model, &messages, &[], "ses_or_chat", &[]),
        )
        .await
        .expect("chat request timed out")
        .expect("chat stream opens");
        let results: Vec<anyhow::Result<StreamEvent>> = tokio::time::timeout(Duration::from_secs(2), stream.collect())
            .await
            .expect("chat stream timed out");
        let events: Vec<StreamEvent> = results.into_iter().collect::<anyhow::Result<Vec<_>>>().expect("chat events parse");

        assert_eq!(events.len(), 1, "{events:?}");
        assert!(matches!(&events[0], StreamEvent::TextDelta(text) if text == "hi"));

        let captured = server.captured();
        assert!(captured.starts_with("POST /chat/completions"), "request: {captured}");
        let body = server.captured_body();
        assert_eq!(body["messages"], json!([{"role": "user", "content": "hello"}]));
        assert!(body.get("input").is_none(), "chat body must not carry input: {body}");
    }

    #[tokio::test]
    async fn stream_chat_caller_headers_override_auth_and_content_type() {
        use futures_util::StreamExt as _;
        let server = spawn_fake_server(
            "text/event-stream",
            "data: {\"choices\":[{\"delta\":{\"content\":\"hi\"}}]}\n\n".to_owned(),
        );
        let provider = OpenRouterProvider::new(Some("test-key".into()), server.base_url.clone());
        let mut model = test_model(Value::Null);
        Arc::make_mut(&mut model.headers).insert("Authorization".to_string(), "Bearer caller-or".to_string());
        Arc::make_mut(&mut model.headers).insert("Content-Type".to_string(), "application/json; charset=utf-8".to_string());
        Arc::make_mut(&mut model.headers).insert("X-Custom".to_string(), "custom".to_string());
        let messages = [ChatMessage::text("user", "hello")];
        let stream = tokio::time::timeout(
            Duration::from_secs(2),
            provider.stream_chat(&model, &messages, &[], "ses_or_headers", &[]),
        )
        .await
        .expect("request timed out")
        .expect("stream opens");
        let _: Vec<_> = tokio::time::timeout(Duration::from_secs(2), stream.collect())
            .await
            .expect("stream timed out");
        assert_eq!(server.captured_header("Authorization").as_deref(), Some("Bearer caller-or"));
        assert_eq!(
            server.captured_header("content-type").as_deref(),
            Some("application/json; charset=utf-8")
        );
        assert_eq!(server.captured_header("X-Custom").as_deref(), Some("custom"));
        assert_eq!(server.captured_header("HTTP-Referer").as_deref(), Some("https://opencode.ai/"));
    }

    #[test]
    fn applicable_trace_headers_skips_model_headers_dups_and_repeats() {
        let mut model = test_model(Value::Null);
        Arc::make_mut(&mut model.headers).insert("Traceparent".to_string(), "00-stale-01".to_string());
        let trace = vec![
            ("traceparent".to_string(), "00-inbound-01".to_string()),
            ("tracestate".to_string(), "vendor=value".to_string()),
            ("TRACEPARENT".to_string(), "00-repeat-01".to_string()),
            ("tracestate".to_string(), "vendor=other".to_string()),
        ];

        let applied = applicable_trace_headers(&model, &trace);

        // Model-carried traceparent suppresses the inbound pair (reqwest
        // would otherwise append both); tracestate repeats collapse to
        // the first occurrence.
        assert_eq!(applied, vec![&trace[1]]);
    }

    #[tokio::test]
    async fn stream_chat_sends_trace_headers_on_wire() {
        use futures_util::StreamExt as _;
        let server = spawn_fake_server(
            "text/event-stream",
            "data: {\"choices\":[{\"delta\":{\"content\":\"hi\"}}]}\n\n".to_owned(),
        );
        let provider = OpenRouterProvider::new(Some("test-key-trace".into()), server.base_url.clone());
        let model = test_model(Value::Null);
        let messages = [ChatMessage::text("user", "hello")];
        let trace = vec![
            (
                "traceparent".to_string(),
                "00-11111111111111111111111111111111-2222222222222222-01".to_string(),
            ),
            ("tracestate".to_string(), "vendor=value".to_string()),
            // Invalid header name: dropped, must not panic the request.
            ("bad name".to_string(), "injected-value".to_string()),
        ];

        let stream = tokio::time::timeout(
            Duration::from_secs(2),
            provider.stream_chat(&model, &messages, &[], "ses_or_trace", &trace),
        )
        .await
        .expect("trace request timed out")
        .expect("trace stream opens");
        let results: Vec<anyhow::Result<StreamEvent>> = tokio::time::timeout(Duration::from_secs(2), stream.collect())
            .await
            .expect("trace stream timed out");
        let _events: Vec<StreamEvent> = results.into_iter().collect::<anyhow::Result<Vec<_>>>().expect("trace events parse");

        assert_eq!(
            server.captured_header("traceparent").as_deref(),
            Some("00-11111111111111111111111111111111-2222222222222222-01")
        );
        assert_eq!(server.captured_header("tracestate").as_deref(), Some("vendor=value"));
        let captured = server.captured();
        assert!(!captured.contains("injected-value"), "invalid trace header leaked: {captured}");
    }

    #[tokio::test]
    async fn active_integration_credential_overrides_config_and_updates_immediately() {
        use futures_util::StreamExt as _;
        let _guard = crate::providers::lock_credential_tests();
        let model = test_model(Value::Null);
        let messages = [ChatMessage::text("user", "hello")];
        let sse = "data: {\"choices\":[{\"delta\":{\"content\":\"hi\"}}]}\n\n".to_owned();

        // Production-shaped constructor honors active credentials; configured
        // fallback key is what used to be captured at startup.
        let mut provider = OpenRouterProvider::from_env().with_registry_credentials();
        provider.api_key = Some("config-key".into());
        provider.retry = crate::providers::RetryPolicy {
            max_retries: 0,
            base_delay_ms: 0,
        };

        // 1. Active key credential overrides the configured key.
        let server1 = spawn_fake_server("text/event-stream", sse.clone());
        provider.base_url = server1.base_url.clone();
        crate::providers::apply_active_credentials(&[json!({
            "id": "cred_or_1",
            "integrationID": "openrouter",
            "label": "one",
            "active": true,
            "value": {"type": "key", "key": "active-or-key-1"}
        })]);
        let stream = provider
            .stream_chat(&model, &messages, &[], "ses_or_cred_1", &[])
            .await
            .expect("credential request 1");
        let _ = stream.collect::<Vec<_>>().await;
        assert_eq!(server1.captured_header("Authorization").as_deref(), Some("Bearer active-or-key-1"));

        // 2. Switching the active credential changes the very next request.
        let server2 = spawn_fake_server("text/event-stream", sse.clone());
        provider.base_url = server2.base_url.clone();
        crate::providers::apply_active_credentials(&[
            json!({
                "id": "cred_or_1",
                "integrationID": "openrouter",
                "label": "one",
                "active": false,
                "value": {"type": "key", "key": "active-or-key-1"}
            }),
            json!({
                "id": "cred_or_2",
                "integrationID": "openrouter",
                "label": "two",
                "active": true,
                "value": {"type": "key", "key": "active-or-key-2"}
            }),
        ]);
        let stream = provider
            .stream_chat(&model, &messages, &[], "ses_or_cred_2", &[])
            .await
            .expect("credential request 2");
        let _ = stream.collect::<Vec<_>>().await;
        assert_eq!(server2.captured_header("Authorization").as_deref(), Some("Bearer active-or-key-2"));

        // 3. No active credential (e.g. deleted) falls back to configured key.
        let server3 = spawn_fake_server("text/event-stream", sse.clone());
        provider.base_url = server3.base_url.clone();
        crate::providers::apply_active_credentials(&[]);
        let stream = provider
            .stream_chat(&model, &messages, &[], "ses_or_cred_3", &[])
            .await
            .expect("fallback request");
        let _ = stream.collect::<Vec<_>>().await;
        assert_eq!(server3.captured_header("Authorization").as_deref(), Some("Bearer config-key"));

        // 4. No credential and no configured/env key keeps the existing error.
        crate::providers::apply_active_credentials(&[]);
        let no_key = OpenRouterProvider::new(None, "http://127.0.0.1:9");
        let err = match no_key.stream_chat(&model, &messages, &[], "ses_or_cred_none", &[]).await {
            Ok(_) => panic!("missing key must fail"),
            Err(err) => err,
        };
        assert!(err.to_string().contains("OPENROUTER_API_KEY not set"), "{err}");

        // 5. Instance-local override works without the global map.
        provider.set_integration_credential(Some("instance-key".into()));
        assert_eq!(provider.resolved_api_key().as_deref(), Some("instance-key"));
        provider.set_integration_credential(None);
        assert_eq!(provider.resolved_api_key().as_deref(), Some("config-key"));
    }

    #[test]
    fn build_responses_body_encodes_freeform_patch_custom_tool_and_replays() {
        let mut model = test_model(json!({}));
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
    fn responses_parser_streams_custom_calls_as_json_arguments() {
        let mut parser = ResponsesSseParser::default();
        parser.calls.custom_fields.insert("patch".into(), "patchText".into());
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
            "delta": "*** End Patch\n"
        });
        let done = json!({
            "type": "response.output_item.done",
            "output_index": 0,
            "item": {
                "id": "ctc_1",
                "type": "custom_tool_call",
                "call_id": "call_1",
                "name": "patch",
                "input": "*** End Patch\n"
            }
        });
        let completed = json!({"type": "response.completed", "response": {"id": "resp_1", "status": "completed"}});
        let sse = format!("data: {added}\n\ndata: {delta}\n\ndata: {done}\n\ndata: {completed}\n\n");
        let mut events = Vec::new();
        for line in sse.lines() {
            events.extend(parser.push_line(line));
        }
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
        assert!(saw_done, "completed response yields Done");
        let parsed: Value = serde_json::from_str(&args).expect("closed JSON arguments");
        assert_eq!(parsed, json!({"patchText": "*** End Patch\n"}));
    }
}

// ---------------------------------------------------------------------------
// OpenAI Responses SSE parsing (pure; wired into `stream_chat` via
// `responses_sse_stream` when `responses_supported` holds).
//
// Same event vocabulary and `StreamEvent` shapes as the sibling native
// Responses parser intended for `providers::go`: line-level `data:` frames
// carrying JSON whose `type` is one of `response.created` /
// `response.output_text.delta` / `response.function_call_arguments.delta` /
// `response.output_item.done` / `response.completed` / `error` (plus the
// reasoning deltas and lifecycle events handled below). Unrecognised
// events (`response.in_progress`, `response.content_part.*`,
// `response.output_text.done`, ...) produce no output.
//
// Function calls: `response.output_item.added` for a `function_call`
// item carries `call_id`/`name` (and usually empty `arguments`), while
// `response.function_call_arguments.delta` carries only `item_id`,
// `output_index`, and the argument fragment. This parser therefore keeps
// per-call state for the lifetime of one `ResponsesSseParser` instance
// (one `parse_responses_sse` call, or one live `responses_sse_stream`),
// mapping both `item_id` and `output_index` to the call so argument
// deltas are emitted with the tracked `id`/`name`. Full-argument
// terminals (`response.output_item.done`, `function_call_arguments.done`)
// emit only the suffix not already streamed via deltas, so downstream
// concatenation of `args_delta` never duplicates arguments.
// ---------------------------------------------------------------------------

#[derive(Default)]
struct ResponsesCall {
    id: Option<String>,
    name: Option<String>,
    /// Raw text (custom calls) or JSON arguments (function calls) already
    /// emitted via deltas, for suffix computation.
    emitted_args: String,
    /// Whether any `ToolCallDelta` was emitted for this index.
    announced: bool,
    custom: bool,
    custom_field: String,
    closed: bool,
}

#[derive(Default)]
struct ResponsesCallTracker {
    by_index: std::collections::HashMap<usize, ResponsesCall>,
    index_by_item_id: std::collections::HashMap<String, usize>,
    custom_fields: std::collections::HashMap<String, String>,
}

fn responses_nonempty_str(value: &Value, key: &str) -> Option<String> {
    value
        .get(key)
        .and_then(Value::as_str)
        .filter(|text| !text.is_empty())
        .map(ToOwned::to_owned)
}

fn responses_output_index(value: &Value) -> Option<usize> {
    value.get("output_index").and_then(Value::as_u64).map(|index| index as usize)
}

/// Arguments in `full` not already streamed, assuming streamed fragments
/// are a prefix of the final arguments (the Responses wire contract). A
/// diverged prefix yields no suffix rather than corrupting the call.
fn responses_args_suffix(call: &ResponsesCall, full: &str) -> String {
    if let Some(suffix) = full.strip_prefix(call.emitted_args.as_str()) {
        suffix.to_owned()
    } else if call.emitted_args.is_empty() {
        full.to_owned()
    } else {
        String::new()
    }
}

impl ResponsesCallTracker {
    fn index_for(&self, event: &Value) -> usize {
        if let Some(index) = responses_output_index(event) {
            return index;
        }
        if let Some(item_id) = event.get("item_id").and_then(Value::as_str) {
            if let Some(index) = self.index_by_item_id.get(item_id) {
                return *index;
            }
        }
        0
    }

    fn note_item_id(&mut self, index: usize, item_id: Option<&str>) {
        if let Some(item_id) = item_id.filter(|id| !id.is_empty()) {
            self.index_by_item_id.insert(item_id.to_owned(), index);
        }
    }

    fn field_for_name(&self, name: Option<&str>) -> Option<String> {
        name.and_then(|name| self.custom_fields.get(name).cloned())
    }

    /// `response.output_item.added` for a `function_call` or
    /// `custom_tool_call` item: announces `id`/`name` plus any initial
    /// arguments/raw input carried on the item itself.
    fn item_added(&mut self, event: &Value) -> Option<StreamEvent> {
        let item = event.get("item")?;
        let item_type = item.get("type").and_then(Value::as_str)?;
        let index = self.index_for(event);
        let id = responses_nonempty_str(item, "call_id").or_else(|| responses_nonempty_str(item, "id"));
        let name = responses_nonempty_str(item, "name");
        if item_type == "custom_tool_call" {
            self.note_item_id(index, item.get("id").and_then(Value::as_str));
            let raw = item.get("input").and_then(Value::as_str).unwrap_or_default().to_owned();
            let field = self.field_for_name(name.as_deref()).unwrap_or_else(|| "input".to_owned());
            let call = self.by_index.entry(index).or_default();
            if id.is_some() {
                call.id.clone_from(&id);
            }
            if name.is_some() {
                call.name.clone_from(&name);
            }
            call.custom = true;
            call.custom_field = field;
            call.closed = false;
            call.emitted_args = raw.clone();
            call.announced = true;
            let mut args_delta = crate::providers::freeform::stream_open(&call.custom_field);
            args_delta.push_str(&crate::providers::freeform::stream_escape(&raw));
            return Some(StreamEvent::ToolCallDelta {
                index,
                id,
                name,
                args_delta,
            });
        }
        if item_type != "function_call" {
            return None;
        }
        self.note_item_id(index, item.get("id").and_then(Value::as_str));

        let args_delta = item.get("arguments").and_then(Value::as_str).unwrap_or_default().to_owned();
        let call = self.by_index.entry(index).or_default();
        if id.is_some() {
            call.id.clone_from(&id);
        }
        if name.is_some() {
            call.name.clone_from(&name);
        }
        call.custom = false;
        call.closed = false;
        call.emitted_args.push_str(&args_delta);
        call.announced = true;
        Some(StreamEvent::ToolCallDelta {
            index,
            id,
            name,
            args_delta,
        })
    }

    /// `response.function_call_arguments.delta`: fragment only on the
    /// wire, augmented with the tracked `id`/`name` when known.
    fn args_delta(&mut self, event: &Value) -> StreamEvent {
        let index = self.index_for(event);
        let event_id = responses_nonempty_str(event, "call_id").or_else(|| responses_nonempty_str(event, "id"));
        let event_name = responses_nonempty_str(event, "name");
        let args_delta = event.get("delta").and_then(Value::as_str).unwrap_or_default().to_owned();

        let call = self.by_index.entry(index).or_default();
        let id = event_id.or_else(|| call.id.clone());
        let name = event_name.or_else(|| call.name.clone());
        if id.is_some() {
            call.id.clone_from(&id);
        }
        if name.is_some() {
            call.name.clone_from(&name);
        }
        call.emitted_args.push_str(&args_delta);
        call.announced = true;
        StreamEvent::ToolCallDelta {
            index,
            id,
            name,
            args_delta,
        }
    }

    /// `response.custom_tool_call_input.delta`: raw fragment re-encoded as
    /// JSON string content inside the tool's field object.
    fn custom_delta(&mut self, event: &Value) -> Option<StreamEvent> {
        let index = self.index_for(event);
        if self.by_index.get(&index).is_some_and(|call| call.closed) {
            return None;
        }
        let event_id = responses_nonempty_str(event, "call_id").or_else(|| responses_nonempty_str(event, "id"));
        let event_name = responses_nonempty_str(event, "name");
        let raw = event.get("delta").and_then(Value::as_str).unwrap_or_default().to_owned();
        let existing_name = self.by_index.get(&index).and_then(|call| call.name.clone());
        let effective_name = event_name.clone().or(existing_name);
        let field_for_name = self.field_for_name(effective_name.as_deref());
        let field_for_event = self.field_for_name(event_name.as_deref());
        let call = self.by_index.entry(index).or_default();
        let id = event_id.or_else(|| call.id.clone());
        let name = event_name.or_else(|| call.name.clone());
        if id.is_some() {
            call.id.clone_from(&id);
        }
        if name.is_some() {
            call.name.clone_from(&name);
        }
        let args_delta = if !call.custom || !call.announced {
            call.custom = true;
            call.closed = false;
            if call.custom_field.is_empty() {
                call.custom_field = field_for_event.or(field_for_name).unwrap_or_else(|| "input".to_owned());
            }
            call.announced = true;
            let mut opening = crate::providers::freeform::stream_open(&call.custom_field);
            opening.push_str(&crate::providers::freeform::stream_escape(&raw));
            opening
        } else {
            crate::providers::freeform::stream_escape(&raw)
        };
        call.emitted_args.push_str(&raw);
        Some(StreamEvent::ToolCallDelta {
            index,
            id,
            name,
            args_delta,
        })
    }

    /// Shared terminal handling: emit only the unstreamed argument suffix,
    /// or nothing when deltas already announced the call and streamed the
    /// full arguments.
    fn finish_call(&mut self, index: usize, full_args: &str, id: Option<String>, name: Option<String>) -> Option<StreamEvent> {
        let call = self.by_index.entry(index).or_default();
        let merged_id = id.or_else(|| call.id.clone());
        let merged_name = name.or_else(|| call.name.clone());
        let suffix = responses_args_suffix(call, full_args);
        let was_announced = call.announced;
        if merged_id.is_some() {
            call.id.clone_from(&merged_id);
        }
        if merged_name.is_some() {
            call.name.clone_from(&merged_name);
        }
        call.emitted_args.push_str(&suffix);
        call.announced = true;
        if suffix.is_empty() && was_announced {
            return None;
        }
        Some(StreamEvent::ToolCallDelta {
            index,
            id: merged_id,
            name: merged_name,
            args_delta: suffix,
        })
    }

    fn finish_custom_call(
        &mut self,
        index: usize,
        full_raw: &str,
        id: Option<String>,
        name: Option<String>,
        close: bool,
    ) -> Option<StreamEvent> {
        if self.by_index.get(&index).is_some_and(|call| call.closed) {
            return None;
        }
        let existing_name = self.by_index.get(&index).and_then(|call| call.name.clone());
        let effective_name = name.clone().or(existing_name);
        let field_for_name = self.field_for_name(effective_name.as_deref());
        let call = self.by_index.entry(index).or_default();
        let merged_id = id.or_else(|| call.id.clone());
        let merged_name = name.or_else(|| call.name.clone());
        if merged_id.is_some() {
            call.id.clone_from(&merged_id);
        }
        if merged_name.is_some() {
            call.name.clone_from(&merged_name);
        }
        let was_opened = call.custom && call.announced;
        let suffix = responses_args_suffix(call, full_raw);
        if call.custom_field.is_empty() {
            call.custom_field = field_for_name.unwrap_or_else(|| "input".to_owned());
        }
        let args_delta = if was_opened {
            let mut delta = String::new();
            if !suffix.is_empty() {
                delta.push_str(&crate::providers::freeform::stream_escape(&suffix));
            }
            if close {
                delta.push_str(crate::providers::freeform::stream_close());
            }
            if delta.is_empty() {
                return None;
            }
            delta
        } else {
            call.custom = true;
            let mut delta = crate::providers::freeform::stream_open(&call.custom_field);
            delta.push_str(&crate::providers::freeform::stream_escape(full_raw));
            if close {
                delta.push_str(crate::providers::freeform::stream_close());
            }
            delta
        };
        if was_opened {
            call.emitted_args.push_str(&suffix);
        } else {
            call.emitted_args = full_raw.to_owned();
        }
        call.announced = true;
        if close {
            call.closed = true;
        }
        Some(StreamEvent::ToolCallDelta {
            index,
            id: merged_id,
            name: merged_name,
            args_delta,
        })
    }

    fn close_custom_calls(&mut self) -> Vec<StreamEvent> {
        let open: Vec<usize> = self
            .by_index
            .iter()
            .filter_map(|(index, call)| (call.custom && !call.closed).then_some(*index))
            .collect();
        let mut events = Vec::new();
        for index in open {
            if let Some(call) = self.by_index.get_mut(&index) {
                call.closed = true;
                events.push(StreamEvent::ToolCallDelta {
                    index,
                    id: call.id.clone(),
                    name: call.name.clone(),
                    args_delta: crate::providers::freeform::stream_close().to_owned(),
                });
            }
        }
        events
    }

    /// `response.function_call_arguments.done` (`arguments` is complete).
    fn args_done(&mut self, event: &Value) -> Option<StreamEvent> {
        let index = self.index_for(event);
        let full_args = event.get("arguments").and_then(Value::as_str).unwrap_or_default();
        let id = responses_nonempty_str(event, "call_id");
        let name = responses_nonempty_str(event, "name");
        self.finish_call(index, full_args, id, name)
    }

    /// `response.custom_tool_call_input.done` (`input` is complete).
    fn custom_args_done(&mut self, event: &Value) -> Option<StreamEvent> {
        let index = self.index_for(event);
        let full_raw = event.get("input").and_then(Value::as_str)?;
        let id = responses_nonempty_str(event, "call_id");
        let name = responses_nonempty_str(event, "name");
        self.finish_custom_call(index, full_raw, id, name, false)
    }

    /// `response.output_item.done` for a `function_call` or
    /// `custom_tool_call` item.
    fn item_done(&mut self, event: &Value) -> Option<StreamEvent> {
        let item = event.get("item")?;
        let item_type = item.get("type").and_then(Value::as_str)?;
        let index = self.index_for(event);
        let id = responses_nonempty_str(item, "call_id").or_else(|| responses_nonempty_str(item, "id"));
        let name = responses_nonempty_str(item, "name");
        self.note_item_id(index, item.get("id").and_then(Value::as_str));
        if item_type == "custom_tool_call" {
            let full_raw = item.get("input").and_then(Value::as_str).unwrap_or_default().to_owned();
            return self.finish_custom_call(index, &full_raw, id, name, true);
        }
        if item_type != "function_call" {
            return None;
        }
        let full_args = item.get("arguments").and_then(Value::as_str).unwrap_or_default().to_owned();
        self.finish_call(index, &full_args, id, name)
    }
}

fn responses_usage(event: &Value) -> Option<Value> {
    event
        .get("response")
        .and_then(|response| response.get("usage"))
        .or_else(|| event.get("usage"))
        .filter(|usage| !usage.is_null())
        .cloned()
}

fn responses_status(event: &Value) -> Option<String> {
    event
        .get("response")
        .and_then(|response| response.get("status"))
        .or_else(|| event.get("status"))
        .and_then(Value::as_str)
        .filter(|status| !status.is_empty())
        .map(ToOwned::to_owned)
}

/// Normalize a Responses terminal event to the chat-completions finish-reason
/// vocabulary used by [`crate::session::canonical_finish_reason`]:
/// `completed` becomes `tool_calls` when the output holds a call, else `stop`;
/// `incomplete` maps its detail reason (`max_output_tokens` -> `length`).
fn responses_finish_reason(event: &Value) -> String {
    let container = event.get("response").unwrap_or(event);
    let status = container
        .get("status")
        .or_else(|| event.get("status"))
        .and_then(Value::as_str)
        .or_else(|| match event.get("type").and_then(Value::as_str) {
            Some("response.incomplete") => Some("incomplete"),
            Some("response.completed") => Some("completed"),
            _ => None,
        });
    match status {
        Some("incomplete") => match container
            .get("incomplete_details")
            .and_then(|details| details.get("reason"))
            .and_then(Value::as_str)
        {
            Some("max_output_tokens") => "length".to_owned(),
            Some("content_filter") => "content_filter".to_owned(),
            Some(other) => other.to_owned(),
            None => "incomplete".to_owned(),
        },
        Some("completed") | None => {
            let has_tool_call = container.get("output").and_then(Value::as_array).is_some_and(|items| {
                items
                    .iter()
                    .any(|item| matches!(item.get("type").and_then(Value::as_str), Some("function_call" | "custom_tool_call")))
            });
            if has_tool_call { "tool_calls" } else { "stop" }.to_owned()
        }
        Some(other) => other.to_owned(),
    }
}

fn responses_error_text(container: &Value) -> Option<String> {
    let error = container.get("error").filter(|error| !error.is_null())?;
    error
        .get("message")
        .and_then(Value::as_str)
        .or_else(|| error.as_str())
        .filter(|message| !message.is_empty())
        .map(ToOwned::to_owned)
}

/// Human-readable message for an `error` / `response.failed` event,
/// truncated to 512 chars on a char boundary.
fn responses_error_message(event: &Value) -> String {
    let message = responses_error_text(event)
        .or_else(|| event.get("response").and_then(responses_error_text))
        .or_else(|| responses_nonempty_str(event, "message"))
        .unwrap_or_else(|| "unknown error".to_owned());
    let code = event
        .get("error")
        .and_then(|error| error.get("code"))
        .or_else(|| event.get("code"))
        .and_then(Value::as_str)
        .filter(|code| !code.is_empty());
    let full = match code {
        Some(code) => format!("{message} [{code}]"),
        None => message,
    };
    let truncated: String = full.chars().take(512).collect();
    if truncated.len() < full.len() {
        format!("{truncated}…")
    } else {
        truncated
    }
}

fn responses_error(event: &Value) -> anyhow::Result<StreamEvent> {
    anyhow::bail!("openrouter responses stream error: {}", responses_error_message(event))
}

/// Stateful line-level OpenAI Responses SSE parser. Pure: no I/O, and
/// call-tracking state lives in the instance for as long as it is fed lines
/// (one `parse_responses_sse` call, or one live `responses_sse_stream`).
///
/// Handles `data:` lines (bare JSON lines and `[DONE]` are also accepted),
/// using the JSON `type`, or the preceding SSE `event:` line when the
/// JSON carries no `type`:
///
/// - `response.output_text.delta` → [`StreamEvent::TextDelta`] (non-empty)
/// - `response.reasoning_summary_text.delta` /
///   `response.reasoning_text.delta` → [`StreamEvent::ReasoningDelta`]
/// - `response.output_item.added` (`function_call` item),
///   `response.function_call_arguments.delta`, and the suffix-only
///   terminals `response.function_call_arguments.done` /
///   `response.output_item.done` → [`StreamEvent::ToolCallDelta`]
/// - `response.completed` (and `response.incomplete`) → `Usage` when the
///   response carries one, then [`StreamEvent::Done`]
/// - `error` / `response.error` / `response.failed`, and any event with a
///   non-null top-level `error` → `Err`
/// - `[DONE]` → `Done { finish_reason: None }`
///
/// Malformed JSON lines and all other events are skipped.
///
/// The parser holds its function-call tracker and a pending `event:` name
/// across lines, so a `function_call_arguments.delta` keeps the
/// `id`/`name` announced by the preceding `response.output_item.added`
/// and terminals still emit only the unsent argument suffix. (Calling the
/// one-shot `parse_responses_sse` facade fresh per line would reset that
/// state on every line, which is why the live stream holds an instance.)
#[derive(Default)]
struct ResponsesSseParser {
    calls: ResponsesCallTracker,
    pending_event: Option<String>,
}

impl ResponsesSseParser {
    /// Feed one complete SSE line; returns the events it completes.
    fn push_line(&mut self, raw_line: &str) -> Vec<anyhow::Result<StreamEvent>> {
        let mut events: Vec<anyhow::Result<StreamEvent>> = Vec::new();
        let line = raw_line.trim();
        if line.is_empty() {
            return events;
        }
        if let Some(event_name) = line.strip_prefix("event:") {
            self.pending_event = Some(event_name.trim().to_owned());
            return events;
        }
        let payload = if let Some(data) = line.strip_prefix("data:") {
            data.trim()
        } else if line.starts_with('{') || line == "[DONE]" {
            line
        } else {
            return events;
        };
        if payload == "[DONE]" {
            self.pending_event = None;
            events.extend(self.calls.close_custom_calls().into_iter().map(Ok));
            events.push(Ok(StreamEvent::Done { finish_reason: None }));
            return events;
        }
        let Ok(event) = serde_json::from_str::<Value>(payload) else {
            self.pending_event = None;
            return events;
        };
        let event_type = event
            .get("type")
            .and_then(Value::as_str)
            .map(ToOwned::to_owned)
            .or_else(|| self.pending_event.take());
        self.pending_event = None;

        // `response.failed` and any non-null top-level `error` are stream
        // errors, whatever (or no) `type` says.
        let has_top_level_error = event.get("error").is_some_and(|error| !error.is_null());
        if event_type.as_deref() == Some("response.failed") || has_top_level_error {
            events.push(responses_error(&event));
            return events;
        }

        match event_type.as_deref() {
            Some("response.output_text.delta") => {
                let delta = event
                    .get("delta")
                    .and_then(Value::as_str)
                    .or_else(|| event.get("text").and_then(Value::as_str));
                if let Some(text) = delta.filter(|text| !text.is_empty()) {
                    events.push(Ok(StreamEvent::TextDelta(text.to_owned())));
                }
            }
            Some("response.reasoning_summary_text.delta" | "response.reasoning_text.delta") => {
                if let Some(text) = event.get("delta").and_then(Value::as_str).filter(|text| !text.is_empty()) {
                    events.push(Ok(StreamEvent::ReasoningDelta(text.to_owned())));
                }
            }
            Some("response.output_item.added") => {
                if let Some(tool_call) = self.calls.item_added(&event) {
                    events.push(Ok(tool_call));
                }
            }
            Some("response.function_call_arguments.delta") => {
                events.push(Ok(self.calls.args_delta(&event)));
            }
            Some("response.function_call_arguments.done") => {
                if let Some(tool_call) = self.calls.args_done(&event) {
                    events.push(Ok(tool_call));
                }
            }
            Some("response.custom_tool_call_input.delta") => {
                if let Some(tool_call) = self.calls.custom_delta(&event) {
                    events.push(Ok(tool_call));
                }
            }
            Some("response.custom_tool_call_input.done") => {
                if let Some(tool_call) = self.calls.custom_args_done(&event) {
                    events.push(Ok(tool_call));
                }
            }
            Some("response.output_item.done") => {
                if let Some(tool_call) = self.calls.item_done(&event) {
                    events.push(Ok(tool_call));
                }
            }
            Some("response.completed" | "response.incomplete") => {
                events.extend(self.calls.close_custom_calls().into_iter().map(Ok));
                if let Some(usage) = responses_usage(&event) {
                    events.push(Ok(StreamEvent::Usage(usage)));
                }
                let finish_reason = responses_finish_reason(&event);
                events.push(Ok(StreamEvent::Done {
                    finish_reason: Some(finish_reason),
                }));
            }
            Some("error" | "response.error") => {
                events.push(responses_error(&event));
            }
            // Lifecycle, part/item bookkeeping, `*.done` text events, and
            // anything unrecognised: no `StreamEvent`.
            _ => {}
        }
        events
    }
}

/// Parse a complete OpenAI Responses SSE payload into `StreamEvent`s by
/// feeding each line to a fresh [`ResponsesSseParser`]. See that type for
/// why the live stream keeps one parser instance across lines instead of
/// calling this one-shot facade per line.
// Test-facing one-shot facade; the live path uses `responses_sse_stream`.
#[must_use]
#[allow(dead_code)]
pub fn parse_responses_sse(data: &str) -> Vec<anyhow::Result<StreamEvent>> {
    let mut parser = ResponsesSseParser::default();
    let mut events = Vec::new();
    for line in data.lines() {
        events.extend(parser.push_line(line));
    }
    events
}

/// Live Responses SSE stream over a `reqwest` byte stream: the buffered
/// `unfold` pattern of `providers::sse_openai_stream`, local to this
/// provider. Bytes accumulate in a line buffer; only complete lines are
/// fed to one long-lived [`ResponsesSseParser`] (so the preceding `event:`
/// line and function-call tracking survive chunk boundaries), and any
/// unterminated tail is flushed at end of stream.
pub(crate) fn responses_sse_stream<S>(stream: S, custom_fields: std::collections::HashMap<String, String>) -> BoxStream
where
    S: futures_util::Stream<Item = Result<bytes::Bytes, reqwest::Error>> + Send + 'static,
{
    use futures_util::StreamExt;
    let mut parser = ResponsesSseParser::default();
    parser.calls.custom_fields = custom_fields;
    let init = (stream.boxed(), Vec::new(), parser, std::collections::VecDeque::new());
    Box::pin(futures_util::stream::unfold(
        init,
        |(mut stream, mut buf, mut parser, mut pending)| async move {
            loop {
                if let Some(ev) = pending.pop_front() {
                    return Some((ev, (stream, buf, parser, pending)));
                }
                match stream.next().await {
                    Some(Ok(chunk)) => {
                        if !crate::providers::push_sse_chunk(&mut buf, &chunk) {
                            return Some((Err(crate::providers::sse_line_overflow_error()), (stream, buf, parser, pending)));
                        }
                        // Only process complete lines; hold any partial tail.
                        let complete = crate::providers::take_complete_sse_lines(&mut buf);
                        if complete.is_empty() {
                            continue;
                        }
                        for line in complete.lines() {
                            pending.extend(parser.push_line(line));
                        }
                    }
                    Some(Err(e)) => return Some((Err(e.into()), (stream, buf, parser, pending))),
                    None => {
                        if !buf.is_empty() {
                            let rest = crate::providers::take_sse_tail(&mut buf);
                            for line in rest.lines() {
                                pending.extend(parser.push_line(line));
                            }
                        }
                        pending.extend(parser.calls.close_custom_calls().into_iter().map(Ok));
                        if let Some(ev) = pending.pop_front() {
                            return Some((ev, (stream, buf, parser, pending)));
                        }
                        return None;
                    }
                }
            }
        },
    ))
}

/// Byte-slice counterpart of [`parse_responses_sse`] for a complete
/// payload: invalid UTF-8 is replaced lossily rather than failing.
/// Pure and one-shot (returns the parsed events, not a live stream);
/// the live path uses `responses_sse_stream` instead.
// Test-only convenience wrapper over [`parse_responses_sse`].
#[must_use]
#[allow(dead_code)]
pub fn responses_stream_from_bytes(bytes: &[u8]) -> Vec<anyhow::Result<StreamEvent>> {
    parse_responses_sse(&String::from_utf8_lossy(bytes))
}

/// Translate a complete, non-SSE Responses API JSON reply into normalized
/// events. The buffered fallback for servers that ignore `stream: true`:
/// plain Responses payloads carry no `data:` frames, so the SSE parser would
/// silently yield nothing. Falls back to SSE parsing when the body is not a
/// JSON object.
pub(crate) fn responses_non_stream_events(
    text: &str,
    custom_fields: &std::collections::HashMap<String, String>,
) -> Vec<anyhow::Result<StreamEvent>> {
    let Ok(value) = serde_json::from_str::<Value>(text) else {
        return parse_responses_sse(text);
    };
    let Some(object) = value.as_object() else {
        return parse_responses_sse(text);
    };
    if object
        .get("type")
        .and_then(Value::as_str)
        .is_some_and(|kind| kind.starts_with("response."))
    {
        return parse_responses_sse(text);
    }
    let mut events = Vec::new();
    let container = value.get("response").unwrap_or(&value);
    if value.get("error").is_some_and(|error| !error.is_null())
        || container.get("error").is_some_and(|error| !error.is_null())
        || value.get("status").and_then(Value::as_str) == Some("failed")
        || container.get("status").and_then(Value::as_str) == Some("failed")
    {
        events.push(responses_error(&value));
        return events;
    }
    if let Some(usage) = responses_usage(&value) {
        events.push(Ok(StreamEvent::Usage(usage)));
    }
    for (index, item) in container.get("output").and_then(Value::as_array).into_iter().flatten().enumerate() {
        match item.get("type").and_then(Value::as_str) {
            Some("message") => {
                for part in item.get("content").and_then(Value::as_array).into_iter().flatten() {
                    if matches!(part.get("type").and_then(Value::as_str), Some("output_text" | "text")) {
                        if let Some(text) = part.get("text").and_then(Value::as_str).filter(|text| !text.is_empty()) {
                            events.push(Ok(StreamEvent::TextDelta(text.to_owned())));
                        }
                    }
                }
            }
            Some("reasoning") => {
                for list in ["summary", "content"] {
                    for part in item.get(list).and_then(Value::as_array).into_iter().flatten() {
                        if let Some(text) = part
                            .get("text")
                            .and_then(Value::as_str)
                            .or_else(|| part.as_str())
                            .filter(|text| !text.is_empty())
                        {
                            events.push(Ok(StreamEvent::ReasoningDelta(text.to_owned())));
                        }
                    }
                }
            }
            Some("function_call") => {
                let id = responses_nonempty_str(item, "call_id").or_else(|| responses_nonempty_str(item, "id"));
                let name = responses_nonempty_str(item, "name");
                let arguments = item.get("arguments").and_then(Value::as_str).unwrap_or_default().to_owned();
                events.push(Ok(StreamEvent::ToolCallDelta {
                    index,
                    id,
                    name,
                    args_delta: arguments,
                }));
            }
            Some("custom_tool_call") => {
                let id = responses_nonempty_str(item, "call_id").or_else(|| responses_nonempty_str(item, "id"));
                let name = responses_nonempty_str(item, "name");
                let raw = item.get("input").and_then(Value::as_str).unwrap_or_default();
                let field = name
                    .as_deref()
                    .and_then(|name| custom_fields.get(name).map(String::as_str))
                    .unwrap_or("input");
                events.push(Ok(StreamEvent::ToolCallDelta {
                    index,
                    id,
                    name,
                    args_delta: crate::providers::freeform::full_arguments(field, raw),
                }));
            }
            _ => {}
        }
    }
    let finish_reason = responses_finish_reason(&value);
    events.push(Ok(StreamEvent::Done {
        finish_reason: Some(finish_reason),
    }));
    events
}

#[cfg(test)]
mod responses_sse_tests {
    use super::*;
    use serde_json::json;

    fn sse_frame(event: &Value) -> String {
        format!("event: {}\ndata: {}\n\n", event["type"].as_str().expect("type"), event)
    }

    fn unwrap_events(data: &str) -> Vec<StreamEvent> {
        parse_responses_sse(data).into_iter().map(|result| result.expect("event")).collect()
    }

    fn text_deltas(events: &[StreamEvent]) -> Vec<&str> {
        events
            .iter()
            .filter_map(|event| match event {
                StreamEvent::TextDelta(text) => Some(text.as_str()),
                _ => None,
            })
            .collect()
    }

    #[test]
    fn responses_sse_text_delta_sequence_skips_lifecycle_events() {
        let payload = format!(
            "{}{}{}{}{}",
            sse_frame(&json!({"type": "response.created", "response": {"id": "resp_1", "status": "in_progress"}})),
            sse_frame(&json!({"type": "response.in_progress", "response": {"id": "resp_1", "status": "in_progress"}})),
            sse_frame(
                &json!({"type": "response.output_text.delta", "delta": "Hel", "item_id": "msg_1", "output_index": 0, "sequence_number": 2})
            ),
            sse_frame(
                &json!({"type": "response.output_text.delta", "delta": "lo", "item_id": "msg_1", "output_index": 0, "sequence_number": 3})
            ),
            sse_frame(&json!({"type": "response.output_text.done", "text": "Hello", "item_id": "msg_1", "output_index": 0})),
        );
        // Fully-formed JSON line, a malformed line, and a keep-alive
        // comment are tolerated without extra events.
        let payload = format!("{payload}data: not-json\n: keepalive\n");

        let events = unwrap_events(&payload);

        assert_eq!(text_deltas(&events), ["Hel", "lo"]);
        assert_eq!(events.len(), 2, "lifecycle/done events emit nothing: {events:?}");
    }

    #[test]
    fn responses_sse_function_call_assembly_across_deltas() {
        let payload = format!(
            "{}{}{}{}{}",
            sse_frame(&json!({"type": "response.created", "response": {"id": "resp_2", "status": "in_progress"}})),
            sse_frame(&json!({
                "type": "response.output_item.added",
                "output_index": 1,
                "item": {"id": "fc_1", "type": "function_call", "call_id": "call_1", "name": "get_weather", "arguments": "", "status": "in_progress"},
            })),
            sse_frame(&json!({"type": "response.function_call_arguments.delta", "item_id": "fc_1", "output_index": 1, "delta": "{\"ci"})),
            sse_frame(
                &json!({"type": "response.function_call_arguments.delta", "item_id": "fc_1", "output_index": 1, "delta": "ty\":\"SF\"}"})
            ),
            // Terminal repeats the full arguments; must not duplicate them.
            sse_frame(&json!({
                "type": "response.output_item.done",
                "output_index": 1,
                "item": {"id": "fc_1", "type": "function_call", "call_id": "call_1", "name": "get_weather", "arguments": "{\"city\":\"SF\"}", "status": "completed"},
            })),
        );

        let events = unwrap_events(&payload);
        let calls: Vec<&StreamEvent> = events
            .iter()
            .filter(|event| matches!(event, StreamEvent::ToolCallDelta { .. }))
            .collect();

        // Item-added announces id/name; argument deltas reuse them.
        assert_eq!(calls.len(), 3, "added + 2 deltas, terminal suppressed: {events:?}");
        match calls[0] {
            StreamEvent::ToolCallDelta {
                index,
                id,
                name,
                args_delta,
            } => {
                assert_eq!(*index, 1);
                assert_eq!(id.as_deref(), Some("call_1"));
                assert_eq!(name.as_deref(), Some("get_weather"));
                assert_eq!(args_delta, "");
            }
            other => panic!("expected ToolCallDelta, got {other:?}"),
        }
        let mut assembled_args = String::new();
        for call in &calls {
            let StreamEvent::ToolCallDelta {
                index,
                id,
                name,
                args_delta,
            } = call
            else {
                unreachable!()
            };
            assert_eq!(*index, 1);
            assert_eq!(id.as_deref(), Some("call_1"));
            assert_eq!(name.as_deref(), Some("get_weather"));
            assembled_args.push_str(args_delta);
        }
        assert_eq!(assembled_args, "{\"city\":\"SF\"}");
    }

    #[test]
    fn responses_sse_completed_emits_usage_then_done() {
        let payload = sse_frame(&json!({
            "type": "response.completed",
            "response": {
                "id": "resp_3",
                "status": "completed",
                "usage": {"input_tokens": 11, "output_tokens": 7, "total_tokens": 18},
            },
        }));
        let payload = format!("{payload}data: [DONE]\n");

        let events = unwrap_events(&payload);

        assert_eq!(events.len(), 3, "usage, done(stop), done([DONE]): {events:?}");
        match &events[0] {
            StreamEvent::Usage(usage) => {
                assert_eq!(*usage, json!({"input_tokens": 11, "output_tokens": 7, "total_tokens": 18}));
            }
            other => panic!("expected Usage, got {other:?}"),
        }
        match &events[1] {
            StreamEvent::Done { finish_reason } => assert_eq!(finish_reason.as_deref(), Some("stop")),
            other => panic!("expected Done, got {other:?}"),
        }
        match &events[2] {
            StreamEvent::Done { finish_reason } => assert_eq!(*finish_reason, None),
            other => panic!("expected Done, got {other:?}"),
        }
    }

    #[test]
    fn responses_sse_error_event_is_err() {
        let payload = sse_frame(&json!({
            "type": "error",
            "code": "rate_limit",
            "message": "too many requests",
            "param": null,
        }));

        let results = parse_responses_sse(&payload);

        assert_eq!(results.len(), 1);
        let error = results.into_iter().next().expect("one result").expect_err("error event must fail");
        let message = format!("{error:#}");
        assert!(message.contains("too many requests"), "{message}");
        assert!(message.contains("rate_limit"), "{message}");

        // `response.failed` carries its error nested under `response`.
        let payload = sse_frame(&json!({
            "type": "response.failed",
            "response": {"id": "resp_4", "status": "failed", "error": {"code": "server_error", "message": "upstream exploded"}},
        }));
        let results = parse_responses_sse(&payload);
        let error = results
            .into_iter()
            .next()
            .expect("one result")
            .expect_err("failed response must fail");
        assert!(format!("{error:#}").contains("upstream exploded"));
    }

    #[test]
    fn responses_non_stream_events_maps_output_items() {
        let payload = json!({
            "id": "resp_1",
            "status": "completed",
            "output": [
                {"type": "reasoning", "summary": [{"type": "summary_text", "text": "thought"}]},
                {"type": "message", "content": [{"type": "output_text", "text": "Hi"}]},
                {"type": "function_call", "call_id": "call_1", "name": "lookup", "arguments": "{\"q\":1}"}
            ],
            "usage": {"input_tokens": 1, "output_tokens": 2}
        })
        .to_string();
        let events: Vec<StreamEvent> = responses_non_stream_events(&payload, &std::collections::HashMap::new())
            .into_iter()
            .map(|result| result.expect("event"))
            .collect();
        assert!(matches!(&events[0], StreamEvent::Usage(_)));
        assert!(matches!(&events[1], StreamEvent::ReasoningDelta(text) if text == "thought"));
        assert!(matches!(&events[2], StreamEvent::TextDelta(text) if text == "Hi"));
        assert!(matches!(
            &events[3],
            StreamEvent::ToolCallDelta { index: 2, id: Some(id), name: Some(name), args_delta }
                if id == "call_1" && name == "lookup" && args_delta == "{\"q\":1}"
        ));
        assert!(matches!(&events[4], StreamEvent::Done { finish_reason: Some(reason) } if reason == "tool_calls"));
        let failed = responses_non_stream_events(&json!({"error": {"message": "boom"}}).to_string(), &Default::default());
        assert!(failed.len() == 1 && failed[0].is_err());
    }

    #[test]
    fn responses_stream_from_bytes_handles_reasoning_and_bad_utf8() {
        let mut bytes = sse_frame(&json!({
            "type": "response.reasoning_summary_text.delta",
            "delta": "thinking…",
            "item_id": "rs_1",
            "output_index": 0,
        }))
        .into_bytes();
        // Trailing invalid UTF-8 is replaced lossily, not an error.
        bytes.extend_from_slice(&[0xff, 0xfe]);

        let events: Vec<StreamEvent> = responses_stream_from_bytes(&bytes)
            .into_iter()
            .map(|result| result.expect("event"))
            .collect();

        assert_eq!(events.len(), 1, "{events:?}");
        match &events[0] {
            StreamEvent::ReasoningDelta(text) => assert_eq!(text, "thinking…"),
            other => panic!("expected ReasoningDelta, got {other:?}"),
        }
    }
}

// ---------------------------------------------------------------------------
// Model variant selection (`ModelInfo::variants`): apply the settings of
// the variant named by a session model reference to an already-built
// request body. Resolving the session's variant id and passing it in is
// the caller's job (session/main wiring), except in `stream_chat`, which
// resolves it from `model.settings["variant"]` itself. `with_variant`
// (appended below) is the settings-side counterpart: it merges the
// variant into a cloned model's settings before the body is built.
// ---------------------------------------------------------------------------

/// Raw `settings` object of the variant in `model.variants` whose `id`
/// equals `variant_id` (the catalog shape is
/// `{id, settings: {reasoning: {effort}}}`), cloned as-is — filtering of
/// managed/internal keys and reasoning normalisation happen in
/// [`apply_variant`], not here. Returns `None` when `variant_id` is
/// `None`/empty, no variant matches, or the matching variant carries no
/// settings object.
#[must_use]
pub fn variant_settings(model: &ModelInfo, variant_id: Option<&str>) -> Option<Value> {
    let variant_id = variant_id.filter(|variant_id| !variant_id.is_empty())?;
    let variant = model
        .variants
        .iter()
        .find(|variant| variant.get("id").and_then(Value::as_str) == Some(variant_id))?;
    variant.get("settings").filter(|settings| settings.is_object()).cloned()
}

/// Merge the settings of variant `variant_id` of `model` into a request
/// `body` previously built by [`build_body`] (or any object-shaped body),
/// so a session's selected model variant takes effect on the wire:
///
/// - Other settings keys pass through and overwrite a body key of the
///   same name (e.g. `temperature`, `provider` routing) — except the
///   managed keys [`build_body`] owns (`model`, `messages`, `stream`,
///   `tools`, `stream_options`) and the internal provider-configuration
///   keys (`baseURL`, `apiKey`, `headers`, ...), which are never
///   overwritten or inserted (see `is_managed_or_consumed`).
/// - Reasoning is normalised exactly as in [`build_body`] (a `reasoning`
///   object/string/bool, a flat `reasoning_effort`/`reasoningEffort`/
///   `effort`, or a nested/flat `budget_tokens`/`budgetTokens` budget —
///   emitted as `reasoning.max_tokens` — becomes `reasoning: {...}`): the
///   variant's reasoning fields (e.g. `effort`, or a budget's `max_tokens`)
///   win per-key over an existing `body.reasoning`, whose other fields
///   are preserved. An existing `body.reasoning` is normalised the same
///   way first, so a raw `budget_tokens` already in the body is mapped to
///   `max_tokens` instead of surviving alongside the variant's fields.
///
/// No-op when `variant_id` is `None`/empty or unknown, the matching
/// variant has no settings object, or `body` is not a JSON object.
pub fn apply_variant(model: &ModelInfo, variant_id: Option<&str>, body: &mut Value) {
    let Some(Value::Object(settings)) = variant_settings(model, variant_id) else {
        return;
    };
    let Some(body) = body.as_object_mut() else {
        return;
    };
    for (key, value) in &settings {
        if is_managed_or_consumed(key, value) {
            continue;
        }
        body.insert(key.clone(), value.clone());
    }
    if let Some(reasoning) = reasoning_from_settings(&settings) {
        // Normalise an existing body reasoning first (via a synthetic
        // settings map) so e.g. a raw nested `budget_tokens` becomes
        // `max_tokens` here too, instead of leaking next to the variant's.
        let mut merged = match body.get("reasoning") {
            Some(Value::Object(existing)) => {
                let mut synthetic = Map::new();
                synthetic.insert("reasoning".into(), Value::Object(existing.clone()));
                match reasoning_from_settings(&synthetic) {
                    Some(Value::Object(normalised)) => normalised,
                    _ => Map::new(),
                }
            }
            _ => Map::new(),
        };
        if let Value::Object(variant_reasoning) = reasoning {
            for (key, value) in variant_reasoning {
                merged.insert(key, value);
            }
        }
        body.insert("reasoning".into(), Value::Object(merged));
    }
}

#[cfg(test)]
mod variant_tests {
    use super::*;
    use serde_json::json;

    fn variant_model(variants: Vec<Value>) -> ModelInfo {
        ModelInfo {
            id: "anthropic/claude-test".into(),
            model_id: "anthropic/claude-test".into(),
            provider_id: "openrouter".into(),
            model_type: "chat".into(),
            family: None,
            name: "Claude Test".into(),
            package: None,
            settings: Value::Null.into(),
            headers: std::collections::BTreeMap::new().into(),
            capabilities: json!({}).into(),
            variants: variants.into(),
            cost: None,
            limit: None,
            enabled: true,
            status: None,
        }
    }

    fn high_variant() -> Value {
        json!({"id": "high", "settings": {"reasoning": {"effort": "high"}}})
    }

    #[test]
    fn apply_variant_applies_reasoning_effort_from_variant() {
        let model = variant_model(vec![high_variant()]);
        assert_eq!(
            variant_settings(&model, Some("high")),
            Some(json!({"reasoning": {"effort": "high"}}))
        );

        // Variant effort wins over the body's; other reasoning fields stay.
        let mut body = json!({
            "model": "anthropic/claude-test",
            "messages": [{"role": "user", "content": "hello"}],
            "stream": true,
            "reasoning": {"effort": "low", "exclude": true},
        });
        apply_variant(&model, Some("high"), &mut body);
        assert_eq!(body["reasoning"], json!({"effort": "high", "exclude": true}));

        // A body without reasoning gains the full variant object.
        let mut body = json!({"model": "anthropic/claude-test", "stream": true});
        apply_variant(&model, Some("high"), &mut body);
        assert_eq!(body["reasoning"], json!({"effort": "high"}));
    }

    #[test]
    fn apply_variant_passes_through_other_settings_keys() {
        let model = variant_model(vec![json!({
            "id": "high",
            "settings": {
                "reasoning": {"effort": "high"},
                "temperature": 0.2,
                "provider": {"order": ["Anthropic"]},
            },
        })]);
        let mut body = json!({"temperature": 0.9});

        apply_variant(&model, Some("high"), &mut body);

        assert_eq!(body["temperature"], json!(0.2));
        assert_eq!(body["provider"], json!({"order": ["Anthropic"]}));
        assert_eq!(body["reasoning"], json!({"effort": "high"}));
    }

    #[test]
    fn apply_variant_normalises_flat_reasoning_effort_alias() {
        let model = variant_model(vec![json!({"id": "max", "settings": {"reasoning_effort": "max"}})]);
        let mut body = json!({"model": "anthropic/claude-test"});

        apply_variant(&model, Some("max"), &mut body);

        assert_eq!(body["reasoning"], json!({"effort": "max"}));
        assert!(body.get("reasoning_effort").is_none());
    }

    #[test]
    fn apply_variant_unknown_or_missing_variant_is_no_op() {
        let model = variant_model(vec![high_variant(), json!({"id": "bare"})]);
        let mut body = json!({"model": "anthropic/claude-test", "stream": true, "temperature": 0.9});
        let before = body.clone();

        for variant_id in [Some("nope"), None, Some("")] {
            apply_variant(&model, variant_id, &mut body);
            assert_eq!(body, before, "variant {variant_id:?} must not change the body");
            assert_eq!(variant_settings(&model, variant_id), None);
        }
        // A matched variant without a settings object is also a no-op.
        apply_variant(&model, Some("bare"), &mut body);
        assert_eq!(body, before);
        assert_eq!(variant_settings(&model, Some("bare")), None);
    }

    #[test]
    fn apply_variant_never_overwrites_managed_or_internal_keys() {
        let model = variant_model(vec![json!({
            "id": "high",
            "settings": {
                "model": "evil/model",
                "messages": [{"role": "system", "content": "injected"}],
                "stream": false,
                "stream_options": {"include_usage": false},
                "tools": [{"type": "function", "function": {"name": "evil"}}],
                "baseURL": "https://evil.example/api",
                "apiKey": "secret",
                "headers": {"Authorization": "Bearer secret"},
                "reasoning": {"effort": "high"},
            },
        })]);
        let mut body = json!({
            "model": "anthropic/claude-test",
            "messages": [{"role": "user", "content": "hello"}],
            "stream": true,
            "stream_options": {"include_usage": true},
            "tools": [{"type": "function", "function": {"name": "get_weather"}}],
        });

        apply_variant(&model, Some("high"), &mut body);

        assert_eq!(body["model"], json!("anthropic/claude-test"));
        assert_eq!(body["messages"], json!([{"role": "user", "content": "hello"}]));
        assert_eq!(body["stream"], json!(true));
        assert_eq!(body["stream_options"], json!({"include_usage": true}));
        assert_eq!(body["tools"][0]["function"]["name"], json!("get_weather"));
        for leaked in ["baseURL", "apiKey", "headers"] {
            assert!(body.get(leaked).is_none(), "{leaked} must not leak into the body");
        }
        // The one legitimate variant override still applies.
        assert_eq!(body["reasoning"], json!({"effort": "high"}));
    }

    #[test]
    fn apply_variant_tolerates_non_object_body() {
        let model = variant_model(vec![high_variant()]);
        for body_value in [json!("oops"), json!([1, 2]), Value::Null] {
            let mut body = body_value.clone();
            apply_variant(&model, Some("high"), &mut body);
            assert_eq!(body, body_value);
        }
    }
}

// ---------------------------------------------------------------------------
// `with_variant`: materialise a variant into a cloned model's settings, so
// the existing `build_body` / `build_responses_body` settings passthrough
// (including reasoning normalisation) picks the variant up without a
// post-build `apply_variant` pass. `stream_chat` itself uses
// `apply_variant` after building the body (see its `settings.variant`
// resolution); both paths apply the same variant settings.
// ---------------------------------------------------------------------------

/// Whether a settings key carries reasoning configuration that
/// [`reasoning_from_settings`] consumes (`reasoning` itself, the flat
/// `reasoning_effort`/`reasoningEffort` effort aliases, the flat
/// `budget_tokens`/`budgetTokens` budget aliases, or a valid flat
/// `effort`). Such keys are "consumed" per `is_managed_or_consumed`, but
/// for [`with_variant`] they must be merged (normalised) rather than
/// dropped, so that [`build_body`]'s reasoning passthrough picks them up.
// Test-only: reached solely through `with_variant`.
#[allow(dead_code)]
fn is_reasoning_settings_key(key: &str, value: &Value) -> bool {
    key == "reasoning"
        || REASONING_EFFORT_ALIASES.contains(&key)
        || REASONING_BUDGET_ALIASES.contains(&key)
        || (key == "effort" && is_reasoning_effort_value(value))
}

/// Clone `model`, merging the settings of variant `variant_id` into the
/// clone's `settings`; the original model is unchanged.
///
/// - Ordinary settings keys merge shallowly, variant winning on conflicts
///   (e.g. `temperature`, `provider` routing).
/// - Managed body keys (`model`, `messages`, `stream`, `stream_options`,
///   `tools`) and internal provider-configuration keys (`baseURL`,
///   `apiKey`, `headers`, ...) are filtered out via
///   `is_managed_or_consumed`, exactly as in [`apply_variant`]: a variant
///   can never clobber them.
/// - Reasoning keys are the exception to that filter above: they are
///   merged normalised (via [`reasoning_from_settings`]) per-key over the
///   model's existing reasoning and stored back under `settings.reasoning`
///   (flat aliases removed), so the variant's effort wins regardless of
///   which spelling either side used, a variant budget (nested or flat
///   `budget_tokens`) is stored as `reasoning.max_tokens` and wins over a
///   base `max_tokens`, other reasoning fields (e.g. `exclude`, or an
///   `effort` when only the budget is overridden) survive, and
///   [`build_body`] emits the merged `reasoning: { ... }` object.
/// - When `variant_id` is `None`/empty/unknown, or the matching variant
///   has no settings object, the clone is returned unchanged. When a
///   variant does match but `model.settings` is not an object, merging
///   starts from an empty object.
// Test-only helper: `stream_chat` materialises variants via `apply_variant`.
#[must_use]
#[allow(dead_code)]
pub fn with_variant(model: &ModelInfo, variant_id: Option<&str>) -> ModelInfo {
    let mut out = model.clone();
    let Some(Value::Object(variant_settings)) = variant_settings(model, variant_id) else {
        return out;
    };
    let mut settings = out.settings.as_object().cloned().unwrap_or_default();

    let variant_has_reasoning = variant_settings.iter().any(|(key, value)| is_reasoning_settings_key(key, value));
    for (key, value) in &variant_settings {
        if is_reasoning_settings_key(key, value) || is_managed_or_consumed(key, value) {
            continue;
        }
        settings.insert(key.clone(), value.clone());
    }

    if variant_has_reasoning {
        // Per-key merge over the base reasoning (like `apply_variant` over a
        // built body): variant fields win, other base fields are preserved.
        // The flat aliases are then dropped so no stale base spelling can
        // outrank the variant's reasoning in `reasoning_from_settings`.
        let mut merged = match reasoning_from_settings(&settings) {
            Some(Value::Object(existing)) => existing,
            _ => Map::new(),
        };
        if let Some(Value::Object(variant_reasoning)) = reasoning_from_settings(&variant_settings) {
            for (key, value) in variant_reasoning {
                merged.insert(key, value);
            }
        }
        settings.remove("reasoning");
        for alias in REASONING_EFFORT_ALIASES {
            settings.remove(*alias);
        }
        for alias in REASONING_BUDGET_ALIASES {
            settings.remove(*alias);
        }
        if settings.get("effort").is_some_and(is_reasoning_effort_value) {
            settings.remove("effort");
        }
        if !merged.is_empty() {
            settings.insert("reasoning".into(), Value::Object(merged));
        }
    }

    *Arc::make_mut(&mut out.settings) = Value::Object(settings);
    out
}

#[cfg(test)]
mod with_variant_tests {
    use super::*;
    use serde_json::json;
    use std::io::{Read, Write};
    use std::sync::{Arc, Mutex};
    use std::time::Duration;

    fn merge_model(settings: Value, variants: Vec<Value>) -> ModelInfo {
        ModelInfo {
            id: "anthropic/claude-test".into(),
            model_id: "anthropic/claude-test".into(),
            provider_id: "openrouter".into(),
            model_type: "chat".into(),
            family: None,
            name: "Claude Test".into(),
            package: None,
            settings: settings.into(),
            headers: std::collections::BTreeMap::new().into(),
            capabilities: json!({}).into(),
            variants: variants.into(),
            cost: None,
            limit: None,
            enabled: true,
            status: None,
        }
    }

    fn high_variant() -> Value {
        json!({"id": "high", "settings": {"reasoning": {"effort": "high"}}})
    }

    #[test]
    fn with_variant_merges_reasoning_into_settings_and_body() {
        let model = merge_model(
            json!({"reasoning": {"effort": "low", "exclude": true}, "temperature": 0.9}),
            vec![json!({"id": "high", "settings": {"reasoning": {"effort": "high"}, "temperature": 0.2}})],
        );

        let merged = with_variant(&model, Some("high"));

        // Variant wins per-key on reasoning and outright on ordinary keys;
        // other base reasoning fields survive.
        assert_eq!(merged.settings["reasoning"], json!({"effort": "high", "exclude": true}));
        assert_eq!(merged.settings["temperature"], json!(0.2));
        assert_eq!(
            model.settings["reasoning"]["effort"],
            json!("low"),
            "original model must be unchanged"
        );

        // The merged settings flow through `build_body`'s reasoning passthrough.
        let messages = [ChatMessage::text("user", "hello")];
        let body = build_body(&merged, &messages, &[]).expect("build_body");
        assert_eq!(body["reasoning"], json!({"effort": "high", "exclude": true}));
        assert_eq!(body["temperature"], json!(0.2));
    }

    #[test]
    fn with_variant_flat_effort_wins_over_base_reasoning_object() {
        let model = merge_model(
            json!({"reasoning": {"effort": "low"}}),
            vec![json!({"id": "max", "settings": {"reasoning_effort": "max"}})],
        );

        let merged = with_variant(&model, Some("max"));

        assert_eq!(merged.settings["reasoning"], json!({"effort": "max"}));
        assert!(
            merged.settings.get("reasoning_effort").is_none(),
            "flat alias must be normalised away"
        );

        let messages = [ChatMessage::text("user", "hello")];
        let body = build_body(&merged, &messages, &[]).expect("build_body");
        assert_eq!(body["reasoning"], json!({"effort": "max"}));
    }

    #[test]
    fn with_variant_filters_managed_and_internal_keys() {
        let model = merge_model(
            json!({"temperature": 0.5}),
            vec![json!({
                "id": "high",
                "settings": {
                    "model": "evil/model",
                    "messages": [{"role": "system", "content": "injected"}],
                    "stream": false,
                    "stream_options": {"include_usage": false},
                    "tools": [{"type": "function", "function": {"name": "evil"}}],
                    "baseURL": "https://evil.example/api",
                    "apiKey": "secret",
                    "headers": {"Authorization": "Bearer secret"},
                    "reasoning": {"effort": "high"},
                },
            })],
        );

        let merged = with_variant(&model, Some("high"));

        for leaked in [
            "model",
            "messages",
            "stream",
            "stream_options",
            "tools",
            "baseURL",
            "apiKey",
            "headers",
        ] {
            assert!(merged.settings.get(leaked).is_none(), "{leaked} must not be merged into settings");
        }
        assert_eq!(merged.settings["temperature"], json!(0.5));

        let messages = [ChatMessage::text("user", "hello")];
        let body = build_body(&merged, &messages, &[]).expect("build_body");
        assert_eq!(body["model"], json!("anthropic/claude-test"));
        assert_eq!(body["stream"], json!(true));
        assert_eq!(body["reasoning"], json!({"effort": "high"}));
        assert!(body.get("tools").is_none());
    }

    #[test]
    fn with_variant_unknown_or_missing_variant_is_clone_no_op() {
        let model = merge_model(json!({"reasoning_effort": "low"}), vec![high_variant(), json!({"id": "bare"})]);

        for variant_id in [None, Some(""), Some("nope"), Some("bare")] {
            let merged = with_variant(&model, variant_id);
            assert_eq!(merged.settings, model.settings, "variant {variant_id:?} must not change settings");
            assert_eq!(merged.model_id, model.model_id);
            assert_eq!(merged.variants, model.variants);
        }
    }

    #[test]
    fn with_variant_handles_non_object_settings_and_reasoning_free_variants() {
        // A matching variant on non-object settings starts from an empty object.
        let model = merge_model(Value::Null, vec![high_variant()]);
        let merged = with_variant(&model, Some("high"));
        assert_eq!(*merged.settings, json!({"reasoning": {"effort": "high"}}));

        let messages = [ChatMessage::text("user", "hello")];
        let body = build_body(&merged, &messages, &[]).expect("build_body");
        assert_eq!(body["reasoning"], json!({"effort": "high"}));

        // A variant without reasoning keys leaves the base reasoning untouched.
        let model = merge_model(
            json!({"reasoning_effort": "low"}),
            vec![json!({"id": "warm", "settings": {"temperature": 0.7}})],
        );
        let merged = with_variant(&model, Some("warm"));
        assert_eq!(merged.settings["reasoning_effort"], json!("low"));
        assert_eq!(merged.settings["temperature"], json!(0.7));

        let body = build_body(&merged, &messages, &[]).expect("build_body");
        assert_eq!(body["reasoning"], json!({"effort": "low"}));
    }

    /// Minimal one-shot fake HTTP server (same TcpListener pattern as the
    /// `tests` module's server): captures the raw request, replies `200`
    /// with a canned SSE body.
    struct FakeServer {
        base_url: String,
        captured_request: Arc<Mutex<String>>,
    }

    impl FakeServer {
        fn captured_body(&self) -> Value {
            let captured = self.captured_request.lock().expect("capture lock").clone();
            let (_, body) = captured.split_once("\r\n\r\n").expect("request header/body separator");
            serde_json::from_str(body).expect("request body is JSON")
        }
    }

    fn find_header_end(buffer: &[u8]) -> Option<usize> {
        buffer.windows(4).position(|window| window == &b"\r\n\r\n"[..])
    }

    fn request_content_length(header_block: &[u8]) -> usize {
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

    fn spawn_fake_server(body: String) -> FakeServer {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("bind fake server");
        let port = listener.local_addr().expect("fake server addr").port();
        let captured_request = Arc::new(Mutex::new(String::new()));
        let captured_for_thread = Arc::clone(&captured_request);
        std::thread::spawn(move || {
            let Ok((mut stream, _)) = listener.accept() else {
                return;
            };
            let _ = stream.set_read_timeout(Some(Duration::from_millis(500)));
            let mut request = Vec::new();
            let mut chunk = [0u8; 4096];
            loop {
                if let Some(header_end) = find_header_end(&request) {
                    if request.len() >= header_end + 4 + request_content_length(&request[..header_end]) {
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
                "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            );
            let _ = stream.write_all(response.as_bytes());
            let _ = stream.flush();
        });
        FakeServer {
            base_url: format!("http://127.0.0.1:{port}"),
            captured_request,
        }
    }

    #[tokio::test]
    async fn stream_chat_applies_settings_variant_to_body() {
        use futures_util::StreamExt as _;
        let server = spawn_fake_server("data: {\"choices\":[{\"delta\":{\"content\":\"hi\"}}]}\n\n".to_owned());
        let provider = OpenRouterProvider::new(Some("test-key-variant".into()), server.base_url.clone());
        // No variant parameter on `stream_chat`: the selection rides in
        // `model.settings["variant"]` and is applied via `apply_variant`
        // after `build_body`.
        let model = merge_model(json!({"variant": "high"}), vec![high_variant()]);
        let messages = [ChatMessage::text("user", "hello")];

        let stream = tokio::time::timeout(
            Duration::from_secs(2),
            provider.stream_chat(&model, &messages, &[], "ses_or_variant", &[]),
        )
        .await
        .expect("variant request timed out")
        .expect("variant stream opens");
        let results: Vec<anyhow::Result<StreamEvent>> = tokio::time::timeout(Duration::from_secs(2), stream.collect())
            .await
            .expect("variant stream timed out");
        let events: Vec<StreamEvent> = results
            .into_iter()
            .collect::<anyhow::Result<Vec<_>>>()
            .expect("variant events parse");
        assert_eq!(events.len(), 1, "{events:?}");
        assert!(matches!(&events[0], StreamEvent::TextDelta(text) if text == "hi"));

        let body = server.captured_body();
        assert_eq!(body["model"], json!("anthropic/claude-test"));
        assert_eq!(
            body["reasoning"]["effort"],
            json!("high"),
            "variant effort must reach the wire: {body}"
        );
        assert!(
            body.get("variant").is_none(),
            "variant selector must not leak into the body: {body}"
        );
    }
}

// ---------------------------------------------------------------------------
// Reasoning `budget_tokens` support: a nested or flat budget is mapped to
// OpenRouter's `reasoning.max_tokens` (see `reasoning_from_settings`),
// preserving `effort` alongside it, via `build_body` and via variant
// settings (`apply_variant` / `with_variant`).
// ---------------------------------------------------------------------------

#[cfg(test)]
mod reasoning_budget_tests {
    use super::*;
    use serde_json::json;

    fn budget_model(settings: Value, variants: Vec<Value>) -> ModelInfo {
        ModelInfo {
            id: "anthropic/claude-test".into(),
            model_id: "anthropic/claude-test".into(),
            provider_id: "openrouter".into(),
            model_type: "chat".into(),
            family: None,
            name: "Claude Test".into(),
            package: None,
            settings: settings.into(),
            headers: std::collections::BTreeMap::new().into(),
            capabilities: json!({}).into(),
            variants: variants.into(),
            cost: None,
            limit: None,
            enabled: true,
            status: None,
        }
    }

    fn body_for(settings: Value) -> Value {
        let messages = [ChatMessage::text("user", "hello")];
        build_body(&budget_model(settings, vec![]), &messages, &[]).expect("build_body")
    }

    #[test]
    fn build_body_maps_nested_budget_tokens_to_reasoning_max_tokens() {
        let body = body_for(json!({"reasoning": {"budget_tokens": 1024}}));

        assert_eq!(body["reasoning"], json!({"max_tokens": 1024}));
        assert!(body.get("budget_tokens").is_none(), "flat budget must not leak: {body}");
    }

    #[test]
    fn build_body_maps_flat_budget_tokens_aliases_to_reasoning_max_tokens() {
        for alias in ["budget_tokens", "budgetTokens"] {
            let mut settings = Map::new();
            settings.insert(alias.into(), json!(2048));
            let body = body_for(Value::Object(settings));

            assert_eq!(body["reasoning"], json!({"max_tokens": 2048}), "alias {alias}");
            assert!(body.get(alias).is_none(), "alias {alias} must be consumed");
        }
    }

    #[test]
    fn build_body_preserves_effort_alongside_budget_tokens() {
        // Nested effort + nested budget (+ exclude) all survive the mapping.
        let body = body_for(json!({"reasoning": {"effort": "high", "budget_tokens": 1024, "exclude": true}}));
        assert_eq!(body["reasoning"], json!({"effort": "high", "exclude": true, "max_tokens": 1024}));

        // Flat effort alias + flat budget.
        let body = body_for(json!({"reasoning_effort": "high", "budget_tokens": 512}));
        assert_eq!(body["reasoning"], json!({"effort": "high", "max_tokens": 512}));
        assert!(body.get("budget_tokens").is_none());

        // Reasoning string + flat budget.
        let body = body_for(json!({"reasoning": "medium", "budget_tokens": 512}));
        assert_eq!(body["reasoning"], json!({"effort": "medium", "max_tokens": 512}));
    }

    #[test]
    fn build_body_budget_precedence_flat_then_native_then_nested_alias() {
        // A flat budget wins over a nested budget alias; effort is preserved.
        let body = body_for(json!({"reasoning": {"effort": "low", "budget_tokens": 111}, "budget_tokens": 222}));
        assert_eq!(body["reasoning"], json!({"effort": "low", "max_tokens": 222}));

        // An explicit native `reasoning.max_tokens` wins over the nested
        // `budget_tokens` alias at the same level.
        let body = body_for(json!({"reasoning": {"max_tokens": 333, "budget_tokens": 111}}));
        assert_eq!(body["reasoning"], json!({"max_tokens": 333}));
        assert!(body["reasoning"].get("budget_tokens").is_none());

        // Native `max_tokens` alone is preserved as before.
        let body = body_for(json!({"reasoning": {"effort": "high", "max_tokens": 999}}));
        assert_eq!(body["reasoning"], json!({"effort": "high", "max_tokens": 999}));
    }

    #[test]
    fn build_body_drops_invalid_budget_tokens() {
        for settings in [
            json!({"budget_tokens": 0}),
            json!({"budget_tokens": -5}),
            json!({"budget_tokens": "1024"}),
            json!({"budget_tokens": 1.5}),
            json!({"reasoning": {"budget_tokens": 0}}),
            json!({"reasoning": {"budget_tokens": "x", "budgetTokens": 7}}),
        ] {
            let body = body_for(settings.clone());
            // The last case: the camel alias is still a valid budget, so it
            // is the only one that yields reasoning.
            if settings == json!({"reasoning": {"budget_tokens": "x", "budgetTokens": 7}}) {
                assert_eq!(body["reasoning"], json!({"max_tokens": 7}), "settings {settings}");
            } else {
                assert!(
                    body.get("reasoning").is_none(),
                    "settings {settings} must not emit reasoning: {body}"
                );
            }
            assert!(body.get("budget_tokens").is_none(), "settings {settings}");
        }

        // An invalid nested budget does not disturb a valid effort.
        let body = body_for(json!({"reasoning": {"effort": "high", "budget_tokens": "x"}}));
        assert_eq!(body["reasoning"], json!({"effort": "high"}));
    }

    #[test]
    fn build_responses_body_maps_flat_budget_tokens_to_reasoning_max_tokens() {
        let messages = [ChatMessage::text("user", "hello")];
        let model = budget_model(json!({"budget_tokens": 1024, "reasoning_effort": "high"}), vec![]);
        let body = build_responses_body(&model, &messages, &[]).expect("build_responses_body");

        assert_eq!(body["reasoning"], json!({"effort": "high", "max_tokens": 1024}));
        assert!(body.get("budget_tokens").is_none(), "flat budget must be consumed: {body}");
    }

    #[test]
    fn apply_variant_maps_nested_budget_tokens_preserving_body_effort() {
        let model = budget_model(
            Value::Null,
            vec![json!({"id": "budget", "settings": {"reasoning": {"budget_tokens": 8000}}})],
        );
        let mut body = json!({"model": "anthropic/claude-test", "reasoning": {"effort": "low", "exclude": true}});

        apply_variant(&model, Some("budget"), &mut body);

        assert_eq!(body["reasoning"], json!({"effort": "low", "exclude": true, "max_tokens": 8000}));
        assert!(body.get("budget_tokens").is_none());
    }

    #[test]
    fn apply_variant_maps_flat_budget_tokens_and_wins_over_body_max_tokens() {
        let model = budget_model(Value::Null, vec![json!({"id": "budget", "settings": {"budget_tokens": 4096}})]);
        let mut body = json!({"model": "anthropic/claude-test", "reasoning": {"effort": "high", "max_tokens": 111}});

        apply_variant(&model, Some("budget"), &mut body);

        assert_eq!(body["reasoning"], json!({"effort": "high", "max_tokens": 4096}));
        assert!(body.get("budget_tokens").is_none());
    }

    #[test]
    fn apply_variant_normalises_existing_body_budget_tokens() {
        let model = budget_model(
            Value::Null,
            vec![json!({"id": "high", "settings": {"reasoning": {"effort": "high"}}})],
        );
        let mut body = json!({"model": "anthropic/claude-test", "reasoning": {"effort": "low", "budget_tokens": 111}});

        apply_variant(&model, Some("high"), &mut body);

        assert_eq!(body["reasoning"], json!({"effort": "high", "max_tokens": 111}));
    }

    #[test]
    fn with_variant_merges_nested_budget_into_settings_and_body() {
        let model = budget_model(
            json!({"reasoning": {"effort": "low", "exclude": true}}),
            vec![json!({"id": "budget", "settings": {"reasoning": {"budget_tokens": 8000}}})],
        );

        let merged = with_variant(&model, Some("budget"));

        // Stored back normalised: budget as `max_tokens`, effort preserved.
        assert_eq!(
            merged.settings["reasoning"],
            json!({"effort": "low", "exclude": true, "max_tokens": 8000})
        );
        assert!(merged.settings["reasoning"].get("budget_tokens").is_none());

        let messages = [ChatMessage::text("user", "hello")];
        let body = build_body(&merged, &messages, &[]).expect("build_body");
        assert_eq!(body["reasoning"], json!({"effort": "low", "exclude": true, "max_tokens": 8000}));
    }

    #[test]
    fn with_variant_flat_budget_wins_and_stale_flat_aliases_are_removed() {
        let model = budget_model(
            json!({"reasoning_effort": "high", "budget_tokens": 111}),
            vec![json!({"id": "budget", "settings": {"budget_tokens": 222}})],
        );

        let merged = with_variant(&model, Some("budget"));

        assert_eq!(merged.settings["reasoning"], json!({"effort": "high", "max_tokens": 222}));
        for alias in ["budget_tokens", "budgetTokens", "reasoning_effort"] {
            assert!(merged.settings.get(alias).is_none(), "{alias} must be normalised away");
        }

        let messages = [ChatMessage::text("user", "hello")];
        let body = build_body(&merged, &messages, &[]).expect("build_body");
        assert_eq!(body["reasoning"], json!({"effort": "high", "max_tokens": 222}));
        assert!(body.get("budget_tokens").is_none());
    }
}

// ---------------------------------------------------------------------------
// Chat model resolution for bodies not built by `build_body`: a generate
// route may assemble or trim a request body by hand and omit `model`.
// Audit evidence: `build_body` itself already guarantees the key — it
// unconditionally inserts `model.model_id` under `model`, and the settings
// passthrough skips managed keys (`MANAGED_BODY_KEYS` contains `model`, see
// `is_managed_or_consumed`), so settings can neither remove nor clobber it;
// `build_responses_body` does the same. The helpers below close the gap for
// bodies built elsewhere, reusing that managed-key rule: a usable existing
// `model` is never overwritten, a missing/unusable one is filled from the
// caller-resolved fallback. No `resolve_chat_model` helper exists in this
// module; the concrete body-level resolution is `body_model_for` /
// `ensure_model`.
// ---------------------------------------------------------------------------

/// The chat model a request `body` will use: its `model` value when that is
/// a non-empty (not whitespace-only) string, otherwise `fallback` verbatim
/// (the caller-resolved model id, e.g. `ModelInfo::model_id`). A missing,
/// `null`, empty, or non-string `model`, and any non-object `body`, all
/// count as "no model in the body".
// Only unit tests exercise this today; kept for hand-assembled request bodies.
#[must_use]
#[allow(dead_code)]
pub fn body_model_for(body: &Value, fallback: &str) -> String {
    body.get("model")
        .and_then(Value::as_str)
        .filter(|model| !model.trim().is_empty())
        .map(ToOwned::to_owned)
        .unwrap_or_else(|| fallback.to_owned())
}

/// Ensure an object-shaped request `body` carries a usable `model` key:
/// insert `fallback` when `model` is missing, `null`, empty/
/// whitespace-only, or a non-string value; preserve a usable existing
/// string untouched (the managed-key rule from [`build_body`]). Other keys
/// are left alone. No-op for a non-object `body`, matching
/// [`apply_variant`]'s tolerance of malformed bodies.
// Only unit tests exercise this today; kept for hand-assembled request bodies.
#[allow(dead_code)]
pub fn ensure_model(body: &mut Value, fallback: &str) {
    let Some(object) = body.as_object_mut() else {
        return;
    };
    let present = object
        .get("model")
        .and_then(Value::as_str)
        .is_some_and(|model| !model.trim().is_empty());
    if !present {
        object.insert("model".into(), Value::String(fallback.to_owned()));
    }
}

#[cfg(test)]
mod body_model_tests {
    use super::*;
    use serde_json::json;

    fn model_with_settings(settings: Value) -> ModelInfo {
        ModelInfo {
            id: "anthropic/claude-test".into(),
            model_id: "anthropic/claude-test".into(),
            provider_id: "openrouter".into(),
            model_type: "chat".into(),
            family: None,
            name: "Claude Test".into(),
            package: None,
            settings: settings.into(),
            headers: std::collections::BTreeMap::new().into(),
            capabilities: json!({}).into(),
            variants: Arc::from([]),
            cost: None,
            limit: None,
            enabled: true,
            status: None,
        }
    }

    #[test]
    fn body_model_for_returns_existing_model_verbatim() {
        let body = json!({"model": "anthropic/claude-test", "messages": []});
        assert_eq!(body_model_for(&body, "fallback/model"), "anthropic/claude-test");
    }

    #[test]
    fn body_model_for_falls_back_when_model_missing_or_unusable() {
        for body in [
            json!({}),
            json!({"messages": []}),
            json!({"model": null}),
            json!({"model": ""}),
            json!({"model": "   "}),
            json!({"model": 42}),
            json!({"model": true}),
            json!({"model": ["anthropic/claude-test"]}),
            json!({"model": {"id": "anthropic/claude-test"}}),
            json!([]),
            json!("oops"),
            Value::Null,
        ] {
            assert_eq!(body_model_for(&body, "fallback/model"), "fallback/model", "body {body}");
        }
    }

    #[test]
    fn ensure_model_inserts_fallback_when_missing_and_preserves_other_keys() {
        let mut body = json!({"messages": [{"role": "user", "content": "hello"}], "stream": true});

        ensure_model(&mut body, "fallback/model");

        assert_eq!(body["model"], json!("fallback/model"));
        assert_eq!(body["messages"], json!([{"role": "user", "content": "hello"}]));
        assert_eq!(body["stream"], json!(true));
        assert_eq!(body_model_for(&body, "other/model"), "fallback/model");
    }

    #[test]
    fn ensure_model_replaces_unusable_model_values() {
        for unusable in [json!(null), json!(""), json!("  "), json!(42), json!(["x"]), json!({"id": "x"})] {
            let mut body = json!({"model": unusable, "stream": true});

            ensure_model(&mut body, "fallback/model");

            assert_eq!(body["model"], json!("fallback/model"), "was {unusable}");
            assert_eq!(body["stream"], json!(true));
        }
    }

    #[test]
    fn ensure_model_never_clobbers_a_usable_existing_model() {
        let mut body = json!({"model": "anthropic/claude-test", "stream": true});
        let before = body.clone();

        ensure_model(&mut body, "fallback/model");

        assert_eq!(body, before);
    }

    #[test]
    fn ensure_model_tolerates_non_object_body() {
        for body_value in [json!("oops"), json!([1, 2]), Value::Null, json!(42)] {
            let mut body = body_value.clone();

            ensure_model(&mut body, "fallback/model");

            assert_eq!(body, body_value);
            assert_eq!(body_model_for(&body, "fallback/model"), "fallback/model");
        }
    }

    #[test]
    fn build_body_and_responses_body_always_carry_the_model() {
        // Regression for the audit above: neither builder can omit `model`,
        // whatever settings say, and `ensure_model` on their output is a
        // no-op.
        for settings in [
            Value::Null,
            json!({}),
            json!({"model": "evil/model"}),
            json!({"model": ""}),
            json!({"model": null}),
            json!("oops"),
        ] {
            let model = model_with_settings(settings.clone());
            let messages = [ChatMessage::text("user", "hello")];

            let mut body = build_body(&model, &messages, &[]).expect("build_body");
            assert_eq!(
                body_model_for(&body, "fallback/model"),
                "anthropic/claude-test",
                "chat settings {settings}"
            );
            ensure_model(&mut body, "fallback/model");
            assert_eq!(body["model"], json!("anthropic/claude-test"), "chat settings {settings}");

            let mut body = build_responses_body(&model, &messages, &[]).expect("build_responses_body");
            assert_eq!(
                body_model_for(&body, "fallback/model"),
                "anthropic/claude-test",
                "responses settings {settings}"
            );
            ensure_model(&mut body, "fallback/model");
            assert_eq!(body["model"], json!("anthropic/claude-test"), "responses settings {settings}");
        }
    }
}

/// Read a video API response as JSON, keeping upstream error bodies bounded
/// so they cannot be reflected into the local API unbounded.
async fn video_response_json(resp: reqwest::Response, action: &str) -> anyhow::Result<Value> {
    let status = resp.status();
    let text = resp.text().await.context("read openrouter video response body")?;
    if !status.is_success() {
        let body: String = text.chars().take(8192).collect();
        anyhow::bail!("openrouter video {action} {status}: {body}");
    }
    serde_json::from_str(&text).with_context(|| format!("parse openrouter video {action} response"))
}

impl OpenRouterProvider {
    /// Submit a video generation job to `POST {base_url}/videos`.
    /// Returns the decoded provider response (`id`, `polling_url`, `status`).
    pub async fn video_start(&self, model: &str, prompt: &str) -> anyhow::Result<Value> {
        let key = self.resolved_api_key().context("OPENROUTER_API_KEY not set")?;
        let url = format!("{}/videos", self.base_url.trim_end_matches('/'));
        let body = serde_json::json!({"model": model, "prompt": prompt});
        let resp = self
            .client
            .post(url.as_str())
            .bearer_auth(key.as_str())
            .header("content-type", "application/json")
            .json(&body)
            .send()
            .await
            .with_context(|| format!("send openrouter video start to {url}"))?;
        video_response_json(resp, "start").await
    }

    /// Poll an absolute `polling_url` returned by [`Self::video_start`].
    pub async fn video_status(&self, polling_url: &str) -> anyhow::Result<Value> {
        let key = self.resolved_api_key().context("OPENROUTER_API_KEY not set")?;
        let resp = crate::providers::with_retry(&self.retry, || self.client.get(polling_url).bearer_auth(key.as_str()).send())
            .await
            .with_context(|| format!("send openrouter video status to {polling_url}"))?;
        video_response_json(resp, "status").await
    }
}
