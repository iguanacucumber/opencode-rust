use crate::types::{BoxStream, ChatMessage, ModelInfo, Provider, StreamEvent, ToolDef};
use anyhow::Context;
use serde_json::{Map, Value, json};
use std::future::Future;
use std::pin::Pin;

/// OpenCode Go: <https://opencode.ai/inference/go>
/// Wire: `OpenAI`-compatible chat completions (translated by the Go console)
/// at `{base}/chat/completions`, where the default base is
/// `https://opencode.ai/inference/go/openai/v1`. Requests require
/// `Authorization: Bearer $OPENCODE_API_KEY`, a custom `User-Agent`,
/// `x-opencode-session`, and optionally `x-opencode-org-id`.
///
/// Individual models also have native Go endpoints (Anthropic Messages,
/// OpenAI Responses, ...). [`native_path`] maps a model's
/// `nativeApi`/`api`/`package` hint to that intended native path for
/// future use; the live chat path stays the translated
/// `chat/completions` endpoint for every model (see [`chat_path_for`]),
/// because the native request/response shapes are not translated yet.
const DEFAULT_BASE_URL: &str = "https://opencode.ai/inference/go/openai/v1";
const OPENAI_V1_SUFFIX: &str = "/openai/v1";

/// `anthropic-version` header value a future native Anthropic Messages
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
/// carries.
///
/// This is deliberate: the Go console translates the OpenAI chat
/// shape at `{base}/chat/completions` for every text model, while
/// the native Anthropic Messages / OpenAI Responses shapes need
/// request/response translation that is out of scope. Use
/// [`native_path`] for the intended native endpoint.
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
/// For future native use only — not wired into `stream_chat`, which
/// sends the translated chat shape everywhere. A future native
/// caller must not reuse [`build_body`] verbatim (Messages/Responses
/// bodies differ), must keep the `Authorization: Bearer` Go key
/// (never `x-api-key`), and for Anthropic must add the
/// `anthropic-version` header ([`ANTHROPIC_VERSION`]; see
/// `GoProvider::build_native_headers`).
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
pub fn build_body(model: &ModelInfo, messages: &[ChatMessage], tools: &[ToolDef]) -> anyhow::Result<Value> {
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
    body.insert("messages".to_owned(), serde_json::to_value(messages)?);
    body.insert("stream".to_owned(), Value::Bool(true));
    body.insert("stream_options".to_owned(), json!({ "include_usage": true }));
    if tools.is_empty() {
        body.remove("tools");
    } else {
        let tools = tools
            .iter()
            .map(|tool| {
                json!({
                    "type": "function",
                    "function": {
                        "name": tool.name,
                        "description": tool.description,
                        "parameters": tool.parameters,
                    },
                })
            })
            .collect();
        body.insert("tools".to_owned(), Value::Array(tools));
    }
    Ok(Value::Object(body))
}

/// Pure: headers that need no provider credentials — `User-Agent`,
/// `x-opencode-session`, plus any `model.headers`.
/// `model.headers` entries for `Authorization` and
/// `x-opencode-session` are skipped so per-model config cannot
/// spoof the credentials or session; a `User-Agent` entry replaces
/// the default one.
#[must_use]
pub fn build_headers(model: &ModelInfo, session_id: &str) -> Vec<(String, String)> {
    let mut headers = Vec::new();
    push_header(&mut headers, "User-Agent", &user_agent());
    push_header(&mut headers, "x-opencode-session", session_id);
    for (name, value) in &model.headers {
        if name.eq_ignore_ascii_case("authorization") || name.eq_ignore_ascii_case("x-opencode-session") {
            continue;
        }
        push_header(&mut headers, name, value);
    }
    headers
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

pub struct GoProvider {
    pub client: reqwest::Client,
    pub api_key: Option<String>,
    pub base_url: String,
    pub org_id: Option<String>,
}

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
        }
    }

    pub fn new(api_key: Option<String>, base_url: impl Into<String>) -> Self {
        Self {
            client: crate::http_client(),
            api_key,
            base_url: base_url.into(),
            org_id: None,
        }
    }

    /// Headers for a chat request: `Authorization` (when a key is
    /// configured), the module-level `build_headers` result for
    /// `model`/`session_id`, and `x-opencode-org-id` (when
    /// configured, winning over any per-model value). Pure in
    /// `self`/`model`/`session_id`.
    #[must_use]
    pub fn build_headers(&self, model: &ModelInfo, session_id: &str) -> Vec<(String, String)> {
        let mut headers = Vec::new();
        if let Some(key) = self.api_key.as_deref().filter(|key| !key.is_empty()) {
            push_header(&mut headers, "Authorization", &format!("Bearer {key}"));
        }
        for (name, value) in crate::providers::go::build_headers(model, session_id) {
            push_header(&mut headers, &name, &value);
        }
        if let Some(org_id) = self.org_id.as_deref().filter(|org| !org.is_empty()) {
            push_header(&mut headers, "x-opencode-org-id", org_id);
        }
        headers
    }

    /// Headers for a *future* native-endpoint request (see
    /// [`native_path`]): [`GoProvider::build_headers`] — keeping the
    /// `Authorization: Bearer` Go key, never `x-api-key` — plus
    /// `anthropic-version: 2023-06-01` for Anthropic-shaped models.
    /// Not used by the live translated chat path today.
    #[must_use]
    pub fn build_native_headers(&self, model: &ModelInfo, session_id: &str) -> Vec<(String, String)> {
        let mut headers = self.build_headers(model, session_id);
        if native_api_for(model) == NativeApi::Anthropic {
            push_header(&mut headers, "anthropic-version", ANTHROPIC_VERSION);
        }
        headers
    }

    /// Credential headers shared by the non-chat GET requests.
    fn request_headers(&self) -> Vec<(String, String)> {
        let mut headers = Vec::new();
        if let Some(key) = self.api_key.as_deref().filter(|key| !key.is_empty()) {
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
        if self.api_key.as_deref().filter(|key| !key.is_empty()).is_none() {
            anyhow::bail!("OPENCODE_API_KEY not set");
        }
        let url = format!("{}/v1/{segment}", inference_root(&self.base_url));
        let response = apply_headers(self.client.get(&url), &self.request_headers())
            .send()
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
}

impl Provider for GoProvider {
    fn id(&self) -> &str {
        "opencode-go"
    }

    fn stream_chat<'a>(
        &'a self,
        model: &'a ModelInfo,
        messages: &'a [ChatMessage],
        tools: &'a [ToolDef],
        session_id: &'a str,
    ) -> Pin<Box<dyn Future<Output = anyhow::Result<BoxStream>> + Send + 'a>> {
        Box::pin(async move {
            // Only the env-var *name* appears in errors, never the key.
            if self.api_key.as_deref().filter(|key| !key.is_empty()).is_none() {
                anyhow::bail!("OPENCODE_API_KEY not set");
            }
            let body = build_body(model, messages, tools)?;
            let headers = self.build_headers(model, session_id);
            // Always the translated chat endpoint today; see `chat_path_for`.
            let base = self.base_url.trim_end_matches('/');
            let path = chat_path_for(model);
            let url = format!("{base}{path}");
            let response = apply_headers(self.client.post(&url), &headers)
                .json(&body)
                .send()
                .await
                .context("opencode-go request failed")?;
            let status = response.status();
            if !status.is_success() {
                let text = truncate_body(&response.text().await.unwrap_or_default(), 512);
                if text.is_empty() {
                    anyhow::bail!("opencode-go chat request failed with status {status}");
                }
                anyhow::bail!("opencode-go chat request failed with status {status}: {text}");
            }
            Ok(crate::providers::sse_openai_stream(response.bytes_stream()))
        })
    }
}

// --- Native Anthropic Messages / OpenAI Responses SSE parsers ---
//
// Pure, stateless line translators from native SSE payloads to
// [`StreamEvent`]s for the native Go endpoints (see [`native_path`]).
// They are not wired into the live chat path, which stays on the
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
        other => other.to_owned(),
    }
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
    sse_data_payloads(line)
        .iter()
        .flat_map(|payload| parse_anthropic_payload(payload))
        .collect()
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
    let event_type = event.get("type").and_then(Value::as_str);
    if event_type == Some("error") || event_type == Some("response.failed") {
        return vec![Err(anyhow::anyhow!(
            "openai responses stream error: {}",
            responses_error_message(&event)
        ))];
    }
    if event_type == Some("response.completed") {
        let response = event.get("response");
        if response
            .and_then(|response| response.get("error"))
            .is_some_and(|error| !error.is_null())
        {
            return vec![Err(anyhow::anyhow!(
                "openai responses stream error: {}",
                responses_error_message(&event)
            ))];
        }
        let mut events = Vec::new();
        if let Some(usage) = response.and_then(|response| response.get("usage")).filter(|usage| !usage.is_null()) {
            events.push(Ok(StreamEvent::Usage(usage.clone())));
        }
        events.push(Ok(StreamEvent::Done {
            finish_reason: Some(responses_finish_reason(response.unwrap_or(&event))),
        }));
        return events;
    }
    if event.get("error").is_some_and(|error| !error.is_null()) {
        return vec![Err(anyhow::anyhow!(
            "openai responses stream error: {}",
            responses_error_message(&event)
        ))];
    }
    match event_type {
        Some("response.output_text.delta") => native_delta_text(&event)
            .filter(|text| !text.is_empty())
            .map_or_else(Vec::new, |text| vec![Ok(StreamEvent::TextDelta(text))]),
        Some("response.reasoning_text.delta" | "response.reasoning_summary_text.delta") => native_delta_text(&event)
            .filter(|text| !text.is_empty())
            .map_or_else(Vec::new, |text| vec![Ok(StreamEvent::ReasoningDelta(text))]),
        Some("response.function_call_arguments.delta") => {
            native_delta_text(&event)
                .filter(|text| !text.is_empty())
                .map_or_else(Vec::new, |text| {
                    vec![Ok(StreamEvent::ToolCallDelta {
                        index: native_index(&event),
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
                        index: native_index(&event),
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

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use std::collections::BTreeMap;
    use std::io::{Read, Write};
    use std::sync::{Arc, Mutex};
    use std::time::Duration;

    fn model_with(settings: Value, headers: BTreeMap<String, String>) -> ModelInfo {
        ModelInfo {
            id: "muse-ember-1.1-free".into(),
            model_id: "muse-ember-1.1-free".into(),
            provider_id: "opencode-go".into(),
            model_type: "chat".into(),
            family: None,
            name: "Muse Ember 1.1 Free".into(),
            package: None,
            settings,
            headers,
            capabilities: Value::Null,
            variants: Vec::new(),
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
        // The free helper has no key and refuses model-supplied spoofs.
        assert_eq!(header_value(&headers, "Authorization"), None);
    }

    #[tokio::test]
    async fn build_headers_method_adds_auth_and_org() {
        let model = model_with(Value::Null, BTreeMap::new());

        let headers = provider(Some("test-key"), Some("org_1")).build_headers(&model, "ses_1");

        assert_eq!(header_value(&headers, "Authorization"), Some("Bearer test-key"));
        assert_eq!(header_value(&headers, "x-opencode-org-id"), Some("org_1"));
        assert_eq!(header_value(&headers, "x-opencode-session"), Some("ses_1"));
    }

    #[tokio::test]
    async fn build_headers_method_omits_auth_and_org_when_absent() {
        let model = model_with(Value::Null, BTreeMap::new());

        let headers = provider(None, None).build_headers(&model, "ses_1");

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
        // Live behavior must not change with a native hint: the Go
        // console translates chat/completions for every text model.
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
                model.settings,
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
                model.settings,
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
                model.settings,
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
                model.settings,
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
                model.settings,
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

        let headers = provider.build_native_headers(&anthropic, "ses_1");
        // Go key stays Bearer; never Anthropic's x-api-key.
        assert_eq!(header_value(&headers, "Authorization"), Some("Bearer test-key"));
        assert_eq!(header_value(&headers, "x-api-key"), None);
        assert_eq!(header_value(&headers, "anthropic-version"), Some("2023-06-01"));

        for model in [&responses, &chat] {
            let headers = provider.build_native_headers(model, "ses_1");
            assert_eq!(header_value(&headers, "Authorization"), Some("Bearer test-key"));
            assert_eq!(header_value(&headers, "anthropic-version"), None);
        }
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
        let provider = GoProvider::new(Some("test-key-chat-429".into()), server.base_url.clone());
        let model = model_with(Value::Null, BTreeMap::new());
        let messages = [ChatMessage::text("user", "hi")];

        let err = match tokio::time::timeout(Duration::from_secs(2), provider.stream_chat(&model, &messages, &[], "ses_chat_429"))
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
}
