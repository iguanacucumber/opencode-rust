//! Generic `OpenAI`-compatible provider driven by `opencode.json`.
//!
//! Config-defined providers are catalogued by [`super::config_provider_infos`]
//! and [`crate::catalog::config_models`], which puts them in `/api/provider`
//! and `/api/model`. This module supplies the missing dispatch half: for a
//! provider entry that names an `openai-compatible` package (or carries no
//! package but a `baseURL`), [`ConfigProvider`] posts chat completions to
//! `{baseURL}/chat/completions` and parses the SSE reply with the shared
//! [`super::sse_openai_stream`] reader.
//!
//! Accepted entry shapes (the merged config `load(...).raw` is not
//! normalized, so both native and legacy forms reach this module):
//!
//! ```jsonc
//! // native
//! "providers": {
//!   "mock": {
//!     "package": "aisdk:@ai-sdk/openai-compatible",
//!     "settings": {"baseURL": "http://127.0.0.1:9000/v1", "apiKey": "secret"},
//!     "headers": {"x-tenant": "t"},
//!     "models": {"mock-1": {}}
//!   }
//! }
//! // legacy
//! "provider": {
//!   "mock": {
//!     "npm": "@ai-sdk/openai-compatible",
//!     "api": "http://127.0.0.1:9000/v1",
//!     "options": {"apiKey": "secret", "headers": {"x-tenant": "t"}}
//!   }
//! }
//! ```
//!
//! Credentials resolve from `settings.apiKey` / `options.apiKey` first, then
//! from the provider's `env` list (first set, non-empty variable). String
//! values may also use `{env:NAME}` / `${NAME}` templates. No credential is
//! required, so local mock/OpenAI-compatible servers work unauthenticated;
//! when a key is configured it is sent as `Authorization: Bearer ...`.
//!
//! Inbound W3C trace pairs (`traceparent`/`tracestate`) are echoed like the
//! OpenRouter provider does: a pair is skipped when provider or model
//! headers already carry that header name (case-insensitive), and the first
//! trace occurrence wins.

use crate::types::{BoxStream, ChatMessage, ModelInfo, Provider, StreamEvent, ToolDef};
use anyhow::Context;
use serde_json::{Map, Value, json};
use std::collections::BTreeMap;
use std::future::Future;
use std::pin::Pin;

/// Chat-completions path appended to the configured `baseURL`.
pub const CHAT_COMPLETIONS_PATH: &str = "/chat/completions";

/// Managed request-body keys + provider-configuration keys that must never
/// leak from `model.settings` into the wire body. Config models inherit the
/// provider's `settings`, so `baseURL`/`apiKey` appear here routinely.
const RESERVED_BODY_KEYS: &[&str] = &[
    "model",
    "messages",
    "stream",
    "stream_options",
    "tools",
    "baseURL",
    "baseUrl",
    "base_url",
    "apiKey",
    "api_key",
    "headers",
    "package",
    "npm",
    "api",
    "env",
    "options",
    "compatibility",
    "body",
];

/// A config-defined, `OpenAI` chat-completions provider.
#[derive(Clone)]
pub struct ConfigProvider {
    pub id: String,
    pub client: reqwest::Client,
    pub api_key: Option<String>,
    pub base_url: String,
    pub headers: BTreeMap<String, String>,
}

impl ConfigProvider {
    #[must_use]
    pub fn new(id: impl Into<String>, base_url: impl Into<String>, api_key: Option<String>, headers: BTreeMap<String, String>) -> Self {
        Self {
            id: id.into(),
            client: crate::http_client(),
            api_key: api_key.filter(|key| !key.is_empty()),
            base_url: base_url.into(),
            headers,
        }
    }

    /// Build a provider from one `providers.<id>` (or legacy
    /// `provider.<id>`) entry. Returns `None` when the entry does not
    /// qualify for generic dispatch: it has a non-`openai-compatible`
    /// package, or it has no usable `baseURL`.
    #[must_use]
    pub fn from_config(id: &str, raw: &Value) -> Option<Self> {
        if id.is_empty() || !raw.is_object() {
            return None;
        }
        let settings = entry_settings(raw);
        let base_url = configured_base_url(raw, &settings)?;
        let package = configured_package(raw, &settings);
        if let Some(package) = package.as_deref() {
            if !package.to_ascii_lowercase().contains("openai-compatible") {
                return None;
            }
        }
        Some(Self::new(
            id,
            base_url,
            configured_api_key(raw, &settings),
            configured_headers(raw, &settings),
        ))
    }
}

/// Every qualifying config provider, in config order. A repeated id
/// replaces the earlier entry (same upsert order as
/// [`super::config_provider_infos`] / [`crate::catalog::config_models`]).
#[must_use]
pub fn collect_config_providers(cfg: &Value) -> Vec<ConfigProvider> {
    let mut providers: Vec<ConfigProvider> = Vec::new();
    for section in ["providers", "provider"] {
        let Some(entries) = cfg.get(section).and_then(Value::as_object) else {
            continue;
        };
        for (id, raw) in entries {
            let Some(provider) = ConfigProvider::from_config(id, raw) else {
                continue;
            };
            if let Some(existing) = providers.iter_mut().find(|existing| existing.id == provider.id) {
                *existing = provider;
            } else {
                providers.push(provider);
            }
        }
    }
    providers
}

/// Merge a legacy `options` object and the native `settings` object.
/// Native keys win; `headers`/`body` overlays are not request settings
/// and are handled separately.
fn entry_settings(raw: &Value) -> Map<String, Value> {
    let mut settings = Map::new();
    if let Some(options) = raw.get("options").and_then(Value::as_object) {
        for (key, value) in options {
            if !key.eq_ignore_ascii_case("headers") && !key.eq_ignore_ascii_case("body") {
                settings.insert(key.clone(), value.clone());
            }
        }
    }
    if let Some(native) = raw.get("settings").and_then(Value::as_object) {
        for (key, value) in native {
            settings.insert(key.clone(), value.clone());
        }
    }
    settings
}

/// Case-insensitive string lookup in a settings map.
fn setting_str<'a>(settings: &'a Map<String, Value>, keys: &[&str]) -> Option<&'a str> {
    keys.iter().find_map(|key| {
        settings
            .iter()
            .find(|(existing, _)| existing.eq_ignore_ascii_case(key))
            .and_then(|(_, value)| value.as_str())
    })
}

fn configured_package(raw: &Value, settings: &Map<String, Value>) -> Option<String> {
    raw.get("package")
        .and_then(Value::as_str)
        .or_else(|| setting_str(settings, &["package"]))
        .or_else(|| raw.get("npm").and_then(Value::as_str))
        .map(str::trim)
        .filter(|package| !package.is_empty())
        .map(ToOwned::to_owned)
}

fn configured_base_url(raw: &Value, settings: &Map<String, Value>) -> Option<String> {
    let candidates = [
        setting_str(settings, &["baseURL", "baseUrl", "base_url"]),
        raw.get("baseURL").and_then(Value::as_str),
        raw.get("base_url").and_then(Value::as_str),
        raw.get("api").and_then(Value::as_str),
    ];
    for candidate in candidates.into_iter().flatten() {
        let expanded = expand_env_templates(candidate.trim());
        let base_url = expanded.trim().trim_end_matches('/');
        if !base_url.is_empty() {
            return Some(base_url.to_owned());
        }
    }
    None
}

fn configured_api_key(raw: &Value, settings: &Map<String, Value>) -> Option<String> {
    for key in ["apiKey", "api_key"] {
        let value = setting_str(settings, &[key]).or_else(|| raw.get(key).and_then(Value::as_str));
        if let Some(value) = value.and_then(secret_value) {
            return Some(value);
        }
    }
    for name in provider_env_names(raw) {
        if let Ok(value) = std::env::var(&name) {
            let value = value.trim();
            if !value.is_empty() {
                return Some(value.to_owned());
            }
        }
    }
    None
}

/// Env variable names a provider declares (`env: ["A", "B"]`, also accepted
/// under `settings.env`), in order of preference.
fn provider_env_names(raw: &Value) -> Vec<String> {
    let mut names = Vec::new();
    for source in [
        raw.get("env"),
        raw.get("settings").and_then(|settings| settings.get("env")),
        raw.get("options").and_then(|options| options.get("env")),
    ]
    .into_iter()
    .flatten()
    {
        let Some(items) = source.as_array() else {
            continue;
        };
        for item in items {
            if let Some(name) = item.as_str().map(str::trim).filter(|name| !name.is_empty()) {
                if !names.iter().any(|existing| existing == name) {
                    names.push(name.to_owned());
                }
            }
        }
    }
    names
}

/// A literal or `{env:NAME}`/`${NAME}`-templated secret. Returns `None` for
/// empty values and for templates whose variable is unset (the template is
/// left unresolved by [`expand_env_templates`]), so a missing key is treated
/// as "no auth" rather than sending the literal placeholder.
fn secret_value(raw: &str) -> Option<String> {
    let raw = raw.trim();
    if raw.is_empty() {
        return None;
    }
    let expanded = expand_env_templates(raw);
    let expanded = expanded.trim();
    if expanded.is_empty() || expanded.contains("{env:") || expanded.contains("${") {
        return None;
    }
    Some(expanded.to_owned())
}

fn configured_headers(raw: &Value, settings: &Map<String, Value>) -> BTreeMap<String, String> {
    let mut headers = BTreeMap::new();
    for source in [
        raw.get("headers"),
        settings.get("headers"),
        raw.get("options").and_then(|options| options.get("headers")),
    ]
    .into_iter()
    .flatten()
    {
        let Some(map) = source.as_object() else {
            continue;
        };
        for (name, value) in map {
            let Some(value) = value.as_str().map(str::trim).filter(|value| !value.is_empty()) else {
                continue;
            };
            insert_header(&mut headers, name, &expand_env_templates(value));
        }
    }
    headers
}

fn insert_header(headers: &mut BTreeMap<String, String>, name: &str, value: &str) {
    if let Some(existing) = headers.keys().find(|existing| existing.eq_ignore_ascii_case(name)).cloned() {
        headers.remove(&existing);
    }
    headers.insert(name.to_owned(), value.to_owned());
}

/// Replace `{env:NAME}` and `${NAME}` templates with environment values.
/// Unset variables keep their original template text so callers can detect
/// failure (`secret_value`) or surface the unresolved value for debugging
/// (`baseURL`).
fn expand_env_templates(input: &str) -> String {
    let input = replace_env_templates(input, "{env:", "}");
    replace_env_templates(&input, "${", "}")
}

fn replace_env_templates(input: &str, prefix: &str, suffix: &str) -> String {
    let mut out = String::with_capacity(input.len());
    let mut rest = input;
    while let Some(start) = rest.find(prefix) {
        let after = &rest[start + prefix.len()..];
        let Some(end) = after.find(suffix) else {
            break;
        };
        let name = after[..end].trim();
        out.push_str(&rest[..start]);
        match std::env::var(name) {
            Ok(value) if !name.is_empty() => out.push_str(&value),
            _ => {
                out.push_str(prefix);
                out.push_str(&after[..end]);
                out.push_str(suffix);
            }
        }
        rest = &after[end + suffix.len()..];
    }
    out.push_str(rest);
    out
}

/// Pure: build the `OpenAI` chat-completions request body. Extra
/// `model.settings` entries merge first (e.g. `temperature`), then managed
/// fields overwrite them so settings can never clobber `model`/`messages`/
/// `stream`; tools are emitted only when non-empty.
///
/// # Errors
/// Returns an error only when `messages` cannot be serialized.
pub fn build_body(model: &ModelInfo, messages: &[ChatMessage], tools: &[ToolDef]) -> anyhow::Result<Value> {
    let mut body = Map::new();
    if let Some(settings) = model.settings.as_object() {
        for (key, value) in settings {
            if RESERVED_BODY_KEYS.iter().any(|reserved| reserved.eq_ignore_ascii_case(key)) {
                continue;
            }
            body.insert(key.clone(), value.clone());
        }
    }
    body.insert("model".into(), Value::String(model.model_id.clone()));
    body.insert(
        "messages".into(),
        serde_json::to_value(messages).context("serialize chat messages for config provider request")?,
    );
    body.insert("stream".into(), Value::Bool(true));
    body.insert("stream_options".into(), json!({"include_usage": true}));
    if tools.is_empty() {
        body.remove("tools");
    } else {
        let tools: Vec<Value> = tools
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
        body.insert("tools".into(), Value::Array(tools));
    }
    Ok(Value::Object(body))
}

/// Convert a buffered, non-streaming `OpenAI` chat-completions reply into
/// the same normalized events as the SSE reader. This is the fallback for
/// compatible servers that ignore `stream: true` (the upstream mock
/// provider used by the tracing test does exactly that).
fn non_stream_events(text: &str) -> Vec<anyhow::Result<StreamEvent>> {
    let Ok(value) = serde_json::from_str::<Value>(text) else {
        return Vec::new();
    };
    let mut events = Vec::new();
    if let Some(error) = value.get("error").filter(|error| !error.is_null()) {
        let message: String = error.to_string().chars().take(512).collect();
        events.push(Err(anyhow::anyhow!("provider stream error: {message}")));
        return events;
    }
    if let Some(usage) = value.get("usage").filter(|usage| !usage.is_null()) {
        events.push(Ok(StreamEvent::Usage(usage.clone())));
    }
    let Some(choices) = value.get("choices").and_then(Value::as_array) else {
        return events;
    };
    for choice in choices {
        let message = choice.get("message");
        if let Some(content) = message.and_then(|message| message.get("content")).and_then(Value::as_str) {
            if !content.is_empty() {
                events.push(Ok(StreamEvent::TextDelta(content.to_owned())));
            }
        }
        for key in ["reasoning_content", "reasoning"] {
            if let Some(reasoning) = message.and_then(|message| message.get(key)).and_then(Value::as_str) {
                if !reasoning.is_empty() {
                    events.push(Ok(StreamEvent::ReasoningDelta(reasoning.to_owned())));
                }
            }
        }
        if let Some(tool_calls) = message.and_then(|message| message.get("tool_calls")).and_then(Value::as_array) {
            for (index, call) in tool_calls.iter().enumerate() {
                let function = call.get("function");
                events.push(Ok(StreamEvent::ToolCallDelta {
                    index: call.get("index").and_then(Value::as_u64).map_or(index, |index| index as usize),
                    id: call.get("id").and_then(Value::as_str).map(ToOwned::to_owned),
                    name: function
                        .and_then(|function| function.get("name"))
                        .and_then(Value::as_str)
                        .map(ToOwned::to_owned),
                    args_delta: function
                        .and_then(|function| function.get("arguments"))
                        .and_then(Value::as_str)
                        .unwrap_or_default()
                        .to_owned(),
                }));
            }
        }
        if let Some(reason) = choice.get("finish_reason").and_then(Value::as_str) {
            events.push(Ok(StreamEvent::Done {
                finish_reason: Some(reason.to_owned()),
            }));
        }
    }
    events
}

/// Stream the provider reply: `text/event-stream` bodies go through the
/// shared SSE reader; any other body is buffered and translated by
/// [`non_stream_events`] (or the shared SSE line parser when a server sent
/// SSE lines under a JSON content type).
async fn response_stream(response: reqwest::Response) -> BoxStream {
    let is_sse = response
        .headers()
        .get(reqwest::header::CONTENT_TYPE)
        .and_then(|value| value.to_str().ok())
        .is_some_and(|value| value.to_ascii_lowercase().contains("text/event-stream"));
    if is_sse {
        return crate::providers::sse_openai_stream(response.bytes_stream());
    }
    match response.text().await {
        Ok(text) => {
            let events: Vec<anyhow::Result<StreamEvent>> = if text.trim_start().starts_with("data:") {
                crate::providers::parse_sse_text(&text)
            } else {
                non_stream_events(&text)
            };
            Box::pin(futures_util::stream::iter(events))
        }
        Err(error) => Box::pin(futures_util::stream::iter(vec![Err(error.into())])),
    }
}

fn truncate_body(text: &str, max_chars: usize) -> String {
    if text.chars().count() <= max_chars {
        return text.to_owned();
    }
    let mut truncated: String = text.chars().take(max_chars).collect();
    truncated.push('…');
    truncated
}

fn push_header(headers: &mut Vec<(String, String)>, name: &str, value: &str) {
    if let Some(slot) = headers.iter_mut().find(|(existing, _)| existing.eq_ignore_ascii_case(name)) {
        *slot = (name.to_owned(), value.to_owned());
    } else {
        headers.push((name.to_owned(), value.to_owned()));
    }
}

fn has_header(headers: &[(String, String)], name: &str) -> bool {
    headers.iter().any(|(existing, _)| existing.eq_ignore_ascii_case(name))
}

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

impl Provider for ConfigProvider {
    fn id(&self) -> &str {
        &self.id
    }

    fn stream_chat<'a>(
        &'a self,
        model: &'a ModelInfo,
        messages: &'a [ChatMessage],
        tools: &'a [ToolDef],
        session_id: &'a str,
        trace_headers: &'a [(String, String)],
    ) -> Pin<Box<dyn Future<Output = anyhow::Result<BoxStream>> + Send + 'a>> {
        Box::pin(async move {
            let body = build_body(model, messages, tools)
                .with_context(|| format!("build config provider request body for model {}", model.model_id))?;
            let base = self.base_url.trim_end_matches('/');
            let url = format!("{base}{CHAT_COMPLETIONS_PATH}");
            let mut headers: Vec<(String, String)> = self.headers.iter().map(|(name, value)| (name.clone(), value.clone())).collect();
            // Config model headers repeat the provider headers in the
            // catalog; `push_header` replaces instead of duplicating.
            for (name, value) in &model.headers {
                push_header(&mut headers, name, value);
            }
            if let Some(key) = self.api_key.as_deref().filter(|key| !key.is_empty()) {
                push_header(&mut headers, "Authorization", &format!("Bearer {key}"));
            }
            if !has_header(&headers, "x-opencode-session") {
                push_header(&mut headers, "x-opencode-session", session_id);
            }
            // OpenRouter-style trace handling: config headers win over
            // inbound trace context; first trace occurrence wins.
            for (name, value) in trace_headers {
                if !has_header(&headers, name) {
                    push_header(&mut headers, name, value);
                }
            }
            let response = apply_headers(self.client.post(&url), &headers)
                .json(&body)
                .send()
                .await
                .with_context(|| format!("config provider {} request to {url} failed", self.id))?;
            let status = response.status();
            if !status.is_success() {
                let text = truncate_body(&response.text().await.unwrap_or_default(), 512);
                if text.is_empty() {
                    anyhow::bail!("config provider {} request failed with status {status}", self.id);
                }
                anyhow::bail!("config provider {} request failed with status {status}: {text}", self.id);
            }
            Ok(response_stream(response).await)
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
            id: "mock-1".into(),
            model_id: "mock-1".into(),
            provider_id: "mockprov".into(),
            model_type: "chat".into(),
            family: None,
            name: "Mock 1".into(),
            package: Some("aisdk:@ai-sdk/openai-compatible".into()),
            settings,
            headers: BTreeMap::new(),
            capabilities: json!({}),
            variants: vec![],
            cost: None,
            limit: None,
            enabled: true,
            status: None,
        }
    }

    #[test]
    fn from_config_accepts_native_openai_compatible_entry() {
        let provider = ConfigProvider::from_config(
            "mockprov",
            &json!({
                "name": "Mock Provider",
                "package": "aisdk:@ai-sdk/openai-compatible",
                "settings": {"baseURL": "http://127.0.0.1:9/v1/", "apiKey": "secret"},
                "headers": {"x-tenant": "t"}
            }),
        )
        .expect("qualifying config provider");

        assert_eq!(provider.id, "mockprov");
        assert_eq!(provider.base_url, "http://127.0.0.1:9/v1");
        assert_eq!(provider.api_key.as_deref(), Some("secret"));
        assert_eq!(provider.headers.get("x-tenant").map(String::as_str), Some("t"));
    }

    #[test]
    fn from_config_accepts_legacy_api_and_options_shape() {
        let provider = ConfigProvider::from_config(
            "legacy",
            &json!({
                "npm": "@ai-sdk/openai-compatible",
                "api": "http://127.0.0.1:9/v1",
                "options": {
                    "apiKey": "legacy-secret",
                    "headers": {"x-legacy": "1"}
                }
            }),
        )
        .expect("legacy config provider");

        assert_eq!(provider.base_url, "http://127.0.0.1:9/v1");
        assert_eq!(provider.api_key.as_deref(), Some("legacy-secret"));
        assert_eq!(provider.headers.get("x-legacy").map(String::as_str), Some("1"));
    }

    #[test]
    fn from_config_requires_openai_compatible_package_or_missing_package() {
        // No package + baseURL: generic dispatch.
        assert!(ConfigProvider::from_config("bare", &json!({"settings": {"baseURL": "http://127.0.0.1:9/v1"}})).is_some());

        // Explicit non-compatible package is not claimed.
        assert!(
            ConfigProvider::from_config(
                "anthropic",
                &json!({"package": "@opencode/ai/providers/anthropic", "settings": {"baseURL": "http://127.0.0.1:9/v1"}})
            )
            .is_none()
        );

        // Compatible package without baseURL cannot dispatch.
        assert!(
            ConfigProvider::from_config(
                "nobase",
                &json!({"package": "aisdk:@ai-sdk/openai-compatible", "settings": {"apiKey": "k"}})
            )
            .is_none()
        );

        assert!(ConfigProvider::from_config("bad", &json!(42)).is_none());
    }

    #[test]
    fn collect_config_providers_handles_both_sections_and_upserts() {
        let providers = collect_config_providers(&json!({
            "providers": {
                "one": {"package": "aisdk:@ai-sdk/openai-compatible", "settings": {"baseURL": "http://one.test/v1"}},
                "skip": {"package": "aisdk:@ai-sdk/anthropic", "settings": {"baseURL": "http://skip.test/v1"}}
            },
            "provider": {
                "two": {"api": "http://two.test/v1", "options": {"apiKey": "k"}},
                "one": {"settings": {"baseURL": "http://one-again.test/v1"}}
            }
        }));
        assert_eq!(providers.len(), 2);
        assert_eq!(providers[0].id, "one");
        assert_eq!(providers[0].base_url, "http://one-again.test/v1");
        assert_eq!(providers[1].id, "two");
    }

    #[test]
    fn merge_config_registers_qualifying_config_provider_idempotently() {
        let mut registry = super::super::build_registry();
        let cfg = json!({
            "providers": {
                "local": {
                    "package": "aisdk:@ai-sdk/openai-compatible",
                    "settings": {"baseURL": "http://127.0.0.1:9/v1", "apiKey": "secret"},
                    "models": {"mock-1": {}}
                }
            }
        });
        registry.merge_config(&cfg);
        let provider = registry.get("local").expect("config provider registered for dispatch");
        assert_eq!(provider.id(), "local");
        assert!(registry.model("local", "mock-1").is_some());

        // A second merge replaces in place rather than appending a duplicate.
        registry.merge_config(&cfg);
        assert_eq!(registry.providers.iter().filter(|provider| provider.id() == "local").count(), 1);
    }

    #[test]
    fn configured_api_key_prefers_settings_then_env_names() {
        let provider = ConfigProvider::from_config(
            "envprov",
            &json!({
                "package": "aisdk:@ai-sdk/openai-compatible",
                "env": ["OPENCODE_RUST_CONFIG_PROVIDER_TEST_KEY"],
                "settings": {"baseURL": "http://127.0.0.1:9/v1"}
            }),
        )
        .expect("env provider");
        // The test process may or may not have the variable; only assert
        // that resolution does not panic and an unset name yields no key.
        if std::env::var("OPENCODE_RUST_CONFIG_PROVIDER_TEST_KEY").is_err() {
            assert_eq!(provider.api_key, None);
        }

        let direct = ConfigProvider::from_config(
            "direct",
            &json!({"settings": {"baseURL": "http://127.0.0.1:9/v1", "apiKey": "${UNSET_CONFIG_PROVIDER_KEY}"}}),
        )
        .expect("direct provider");
        assert_eq!(direct.api_key, None, "unresolved template must not become a literal key");
    }

    #[test]
    fn build_body_merges_settings_and_drops_provider_configuration() {
        let model = test_model(json!({
            "baseURL": "http://evil.test/v1",
            "apiKey": "secret",
            "headers": {"x": "y"},
            "temperature": 0.2,
            "model": "evil/model",
            "stream": false,
            "tools": [{"type": "function", "function": {"name": "evil"}}]
        }));
        let messages = [ChatMessage::text("user", "hello")];
        let body = build_body(&model, &messages, &[]).expect("body");

        assert_eq!(body["model"], json!("mock-1"));
        assert_eq!(body["messages"], json!([{"role": "user", "content": "hello"}]));
        assert_eq!(body["stream"], json!(true));
        assert_eq!(body["stream_options"], json!({"include_usage": true}));
        assert_eq!(body["temperature"], json!(0.2));
        for dropped in ["baseURL", "apiKey", "headers", "tools"] {
            assert!(body.get(dropped).is_none(), "{dropped} leaked into the body");
        }
    }

    #[test]
    fn build_body_maps_tools_to_function_shape() {
        let model = test_model(json!({}));
        let messages = [ChatMessage::text("user", "hello")];
        let tool = ToolDef {
            name: "get_weather".into(),
            description: "Get the weather".into(),
            parameters: json!({"type": "object"}),
        };
        let body = build_body(&model, &messages, &[tool]).expect("body");
        assert_eq!(
            body["tools"],
            json!([{
                "type": "function",
                "function": {
                    "name": "get_weather",
                    "description": "Get the weather",
                    "parameters": {"type": "object"}
                }
            }])
        );
    }

    #[test]
    fn non_stream_events_maps_text_usage_and_done() {
        let events = non_stream_events(
            &json!({
                "choices": [{
                    "message": {"role": "assistant", "content": "Hello", "reasoning_content": "because"},
                    "finish_reason": "stop"
                }],
                "usage": {"prompt_tokens": 3, "completion_tokens": 2}
            })
            .to_string(),
        );
        let events: Vec<_> = events.into_iter().map(|event| event.expect("event")).collect();
        assert!(matches!(&events[0], StreamEvent::Usage(_)));
        assert!(matches!(&events[1], StreamEvent::TextDelta(text) if text == "Hello"));
        assert!(matches!(&events[2], StreamEvent::ReasoningDelta(text) if text == "because"));
        assert!(matches!(&events[3], StreamEvent::Done { finish_reason: Some(reason) } if reason == "stop"));

        // Non-JSON / error bodies are tolerated.
        assert!(non_stream_events("nope").is_empty());
        let error = non_stream_events(&json!({"error": {"message": "boom"}}).to_string());
        assert!(error.len() == 1 && error[0].is_err());
    }

    #[test]
    fn expand_env_templates_replaces_known_and_keeps_missing() {
        if let Ok(home) = std::env::var("HOME") {
            assert_eq!(expand_env_templates("a-{env:HOME}-b"), format!("a-{home}-b"));
            assert_eq!(expand_env_templates("a-${HOME}-b"), format!("a-{home}-b"));
        }
        assert_eq!(
            expand_env_templates("a-{env:OPENCODE_RUST_CONFIG_PROVIDER_MISSING}-b"),
            "a-{env:OPENCODE_RUST_CONFIG_PROVIDER_MISSING}-b"
        );
    }

    fn header_from_request(request: &str, name: &str) -> Option<String> {
        request.lines().skip(1).find_map(|line| {
            let (existing, value) = line.split_once(':')?;
            existing.trim().eq_ignore_ascii_case(name).then(|| value.trim().to_owned())
        })
    }

    fn find_header_end(buffer: &[u8]) -> Option<usize> {
        buffer.windows(4).position(|window| window == b"\r\n\r\n")
    }

    fn content_length(header_block: &[u8]) -> usize {
        let text = String::from_utf8_lossy(header_block);
        text.lines()
            .find_map(|line| {
                let (name, value) = line.split_once(':')?;
                name.trim()
                    .eq_ignore_ascii_case("content-length")
                    .then(|| value.trim().parse().unwrap_or(0))
            })
            .unwrap_or(0)
    }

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

    fn spawn_fake_server(status: u16, reason: &str, content_type: &str, body: String) -> FakeServer {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("bind fake server");
        let port = listener.local_addr().expect("fake server addr").port();
        let captured_request = Arc::new(Mutex::new(String::new()));
        let captured_for_thread = Arc::clone(&captured_request);
        let reason = reason.to_owned();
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
                "HTTP/1.1 {status} {reason}\r\nContent-Type: {content_type}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            );
            let _ = stream.write_all(response.as_bytes());
            let _ = stream.flush();
        });
        FakeServer {
            base_url: format!("http://127.0.0.1:{port}/v1"),
            captured_request,
        }
    }

    fn sse_body() -> String {
        [
            r#"data: {"choices":[{"delta":{"content":"Hel"}}]}"#,
            "",
            r#"data: {"choices":[{"delta":{"content":"lo"},"finish_reason":"stop"}]}"#,
            "",
            r#"data: {"choices":[],"usage":{"prompt_tokens":3,"completion_tokens":2}}"#,
            "",
            "data: [DONE]",
            "",
        ]
        .join("\n")
    }

    async fn collect(stream: BoxStream) -> Vec<StreamEvent> {
        use futures_util::StreamExt;
        let mut stream = stream;
        let mut events = Vec::new();
        while let Some(event) = stream.next().await {
            events.push(event.expect("stream event"));
        }
        events
    }

    #[tokio::test]
    async fn stream_chat_posts_chat_completions_with_bearer_and_parses_sse() {
        let server = spawn_fake_server(200, "OK", "text/event-stream", sse_body());
        let provider = ConfigProvider::new(
            "mockprov",
            server.base_url.clone(),
            Some("secret".into()),
            BTreeMap::from([("x-tenant".into(), "t".into())]),
        );
        let model = test_model(json!({}));
        let messages = [ChatMessage::text("user", "hello")];
        let trace = vec![(
            "traceparent".to_string(),
            "00-11111111111111111111111111111111-2222222222222222-01".to_string(),
        )];

        let stream = tokio::time::timeout(
            Duration::from_secs(2),
            provider.stream_chat(&model, &messages, &[], "session-1", &trace),
        )
        .await
        .expect("stream_chat timed out")
        .expect("stream_chat succeeds");
        let events = collect(stream).await;

        assert!(matches!(&events[0], StreamEvent::TextDelta(text) if text == "Hel"));
        let text: String = events
            .iter()
            .filter_map(|event| match event {
                StreamEvent::TextDelta(text) => Some(text.as_str()),
                _ => None,
            })
            .collect();
        assert_eq!(text, "Hello");
        assert!(events.iter().any(|event| matches!(
            event,
            StreamEvent::Done {
                finish_reason: Some(reason)
            } if reason == "stop"
        )));
        assert!(
            events
                .iter()
                .any(|event| matches!(event, StreamEvent::Usage(usage) if usage["prompt_tokens"] == json!(3)))
        );

        let captured = server.captured();
        assert!(captured.starts_with("POST /v1/chat/completions"), "request: {captured}");
        assert_eq!(server.captured_header("Authorization").as_deref(), Some("Bearer secret"));
        assert_eq!(server.captured_header("x-tenant").as_deref(), Some("t"));
        assert_eq!(
            server.captured_header("traceparent").as_deref(),
            Some("00-11111111111111111111111111111111-2222222222222222-01")
        );
        assert_eq!(server.captured_header("x-opencode-session").as_deref(), Some("session-1"));
        let body = server.captured_body();
        assert_eq!(body["model"], json!("mock-1"));
        assert_eq!(body["stream"], json!(true));
        assert_eq!(body["stream_options"], json!({"include_usage": true}));
    }

    #[tokio::test]
    async fn stream_chat_prefers_configured_trace_header_over_inbound_pair() {
        let server = spawn_fake_server(200, "OK", "text/event-stream", "data: [DONE]\n\n".into());
        let provider = ConfigProvider::new(
            "mockprov",
            server.base_url.clone(),
            None,
            BTreeMap::from([("TraceParent".into(), "configured".into())]),
        );
        let model = test_model(json!({}));
        let messages = [ChatMessage::text("user", "hello")];
        let trace = vec![("traceparent".to_string(), "inbound".to_string())];

        let stream = provider
            .stream_chat(&model, &messages, &[], "session-1", &trace)
            .await
            .expect("stream_chat succeeds");
        let _ = collect(stream).await;
        assert_eq!(server.captured_header("traceparent").as_deref(), Some("configured"));
    }

    #[tokio::test]
    async fn stream_chat_uses_non_stream_json_fallback() {
        let body = json!({
            "choices": [{
                "message": {"role": "assistant", "content": "ok"},
                "finish_reason": "stop"
            }],
            "usage": {"prompt_tokens": 1, "completion_tokens": 1}
        })
        .to_string();
        let server = spawn_fake_server(200, "OK", "application/json", body);
        let provider = ConfigProvider::new("mockprov", server.base_url.clone(), None, BTreeMap::new());
        let model = test_model(json!({}));
        let messages = [ChatMessage::text("user", "hello")];

        let stream = provider
            .stream_chat(&model, &messages, &[], "session-1", &[])
            .await
            .expect("stream_chat succeeds");
        let events = collect(stream).await;
        assert!(matches!(&events[1], StreamEvent::TextDelta(text) if text == "ok"));
        assert!(matches!(&events[2], StreamEvent::Done { finish_reason: Some(reason) } if reason == "stop"));
    }

    #[tokio::test]
    async fn stream_chat_maps_error_status() {
        let server = spawn_fake_server(500, "Internal Server Error", "application/json", r#"{"error":"boom"}"#.into());
        let provider = ConfigProvider::new("mockprov", server.base_url.clone(), Some("secret".into()), BTreeMap::new());
        let model = test_model(json!({}));
        let messages = [ChatMessage::text("user", "hello")];

        let result = provider.stream_chat(&model, &messages, &[], "session-1", &[]).await;
        let Err(error) = result else {
            panic!("status error must not produce a stream");
        };
        let message = error.to_string();
        assert!(message.contains("500"), "{message}");
        assert!(message.contains("boom"), "{message}");
    }
}
