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
//! A package containing `anthropic` (for example `@ai-sdk/anthropic` or
//! `@opencode/ai/providers/anthropic`) selects [`Transport::AnthropicMessages`]
//! instead: the request goes to `{baseURL}/v1/messages` (or
//! `{baseURL}/messages` when `baseURL` already ends in `/v1`) with
//! `x-api-key` + `anthropic-version` headers and a
//! `{model, max_tokens, system, messages, stream}` body, and the reply is
//! parsed from the native `message_start` / `content_block_delta` /
//! `message_delta` / `message_stop` SSE events.
//!
//! A non-Vertex `google` package (for example `@ai-sdk/google` or
//! `@opencode/ai/providers/google`) selects
//! [`Transport::GoogleGenerateContent`]: the request goes to
//! `{baseURL}/models/{model}:streamGenerateContent?alt=sse` (baseURL
//! defaults to [`GOOGLE_DEFAULT_BASE_URL`]) with `x-goog-api-key`, a
//! `{contents, systemInstruction?, tools?, generationConfig?}` body, and the
//! reply is parsed from Gemini `candidates[].content.parts[]` /
//! `usageMetadata` SSE events. `google-vertex` is not claimed (it needs
//! Vertex publisher paths and Google service-account auth).
//!
//! An `azure` package selects [`Transport::AzureChatCompletions`]: chat
//! completions under `{baseURL}/v1/chat/completions` (the `/v1` is not
//! repeated when the base already ends in it), with the configured key in
//! `api-key` and an `api-version` query parameter (`settings.apiVersion`,
//! default [`AZURE_DEFAULT_API_VERSION`]). A `baseURL` query string is
//! preserved, so Azure-style `…?api-version=…` URLs work. Deployment-based
//! Azure URLs (`useDeploymentBasedUrls`) are not implemented; configure the
//! `/openai/v1` resource base instead.
//!
//! Every other qualifying package keeps chat completions. AWS Bedrock
//! (`amazon-bedrock`) is not claimed: its `SigV4` signing and binary event
//! stream need transports this module does not implement.
//!
//! Request settings are honoured on top of the provider entry:
//!
//! * `settings.headers` (and legacy `options.headers`) merge into every
//!   request; model headers and then trace headers layer on top.
//! * `settings.timeout` is milliseconds (`false` disables); an object uses
//!   its `total` (or `headers`) member. A model may override it. When the
//!   deadline elapses the request is aborted and dispatch fails with a
//!   provider error naming the timeout.
//! * Other `model.settings` entries flow into the body, so a model can set
//!   `temperature` / `max_tokens` (or Gemini `generationConfig` fields)
//!   without changing the provider entry. Provider-configuration keys are
//!   never copied into the body.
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
//! when a key is configured it is sent as `Authorization: Bearer ...` for
//! chat completions and as `x-api-key` for Anthropic Messages.
//!
//! Providers with a usable `settings.baseURL` also discover their models via
//! `GET {baseURL}/models` at startup and on catalog refresh, unless
//! `settings.fetchModels` is `false`. See [`discover_config_models`].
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
use std::sync::Arc;
use std::time::Duration;

/// Chat-completions path appended to the configured `baseURL`.
pub const CHAT_COMPLETIONS_PATH: &str = "/chat/completions";

/// Models path appended to the configured `baseURL` for discovery.
pub const MODELS_PATH: &str = "/models";

/// Per-provider discovery bound; a slow or unreachable provider never stalls
/// startup or the catalog refresh for longer than this.
const DISCOVERY_TIMEOUT: Duration = Duration::from_secs(5);

/// Anthropic Messages path appended to a `baseURL` that does not already
/// end in `/v1`.
pub const ANTHROPIC_MESSAGES_PATH: &str = "/v1/messages";

/// `anthropic-version` header value for Anthropic Messages requests.
pub const ANTHROPIC_VERSION: &str = "2023-06-01";

/// Google Generative Language API base used when a Google package has no
/// explicit `baseURL`.
pub const GOOGLE_DEFAULT_BASE_URL: &str = "https://generativelanguage.googleapis.com/v1beta";

/// Query value for Azure `api-version` when the provider entry does not set
/// `settings.apiVersion` (matches the upstream Azure provider default).
pub const AZURE_DEFAULT_API_VERSION: &str = "v1";

/// Wire format a config provider speaks.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum Transport {
    /// `OpenAI` chat completions (`POST {baseURL}/chat/completions`).
    #[default]
    ChatCompletions,
    /// Anthropic Messages (`POST {baseURL}/v1/messages`).
    AnthropicMessages,
    /// Google Gemini `generateContent` streaming (`POST
    /// {baseURL}/models/{model}:streamGenerateContent?alt=sse`).
    GoogleGenerateContent,
    /// Azure `OpenAI` chat completions (`api-key` + `api-version`).
    AzureChatCompletions,
}

impl Transport {
    /// Pick the transport from a provider package id. Missing packages keep
    /// the chat-completions default; an unrecognised package means the entry
    /// is not claimed by this module. `google-vertex` is deliberately not
    /// claimed: it needs Vertex publisher paths and service-account auth.
    fn from_package(package: Option<&str>) -> Option<Self> {
        let Some(package) = package else {
            return Some(Self::ChatCompletions);
        };
        let package = package.to_ascii_lowercase();
        if package.contains("anthropic") {
            Some(Self::AnthropicMessages)
        } else if package.contains("google") && !package.contains("vertex") {
            Some(Self::GoogleGenerateContent)
        } else if package.contains("azure") {
            Some(Self::AzureChatCompletions)
        } else if package.contains("openai-compatible") {
            Some(Self::ChatCompletions)
        } else {
            None
        }
    }

    fn default_base_url(self) -> Option<&'static str> {
        match self {
            Self::GoogleGenerateContent => Some(GOOGLE_DEFAULT_BASE_URL),
            _ => None,
        }
    }
}

/// Parsed `settings.timeout`: absent means the client/provider default,
/// `Disabled` means the entry opted out, and `After` is a millisecond
/// deadline.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum TimeoutSetting {
    Disabled,
    After(Duration),
}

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
    "timeout",
    "apiVersion",
    "api_version",
    "fetchModels",
    "fetch_models",
    "generationConfig",
    "systemInstruction",
    "contents",
];

/// Body keys owned by [`build_anthropic_body`]; values for these in
/// `model.settings` never override the constructed request.
const ANTHROPIC_MANAGED_BODY_KEYS: &[&str] = &[
    "model",
    "messages",
    "stream",
    "stream_options",
    "tools",
    "system",
    "max_tokens",
    "max_output_tokens",
    "max_completion_tokens",
];

/// Provider-configuration keys that may live in `model.settings` but are
/// not Anthropic request parameters.
const PROVIDER_SETTING_KEYS: &[&str] = &[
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
    "timeout",
    "apiVersion",
    "api_version",
    "fetchModels",
    "fetch_models",
    "generationConfig",
    "systemInstruction",
    "contents",
];

/// A config-defined provider speaking chat completions, Anthropic Messages,
/// Google Gemini, or Azure chat completions.
#[derive(Clone)]
pub struct ConfigProvider {
    pub id: String,
    pub client: reqwest::Client,
    pub api_key: Option<String>,
    pub base_url: String,
    pub headers: BTreeMap<String, String>,
    pub transport: Transport,
    /// `settings.timeout`, in milliseconds (see [`TimeoutSetting`]).
    pub timeout: Option<Duration>,
    /// Azure `api-version` query value; unused by other transports.
    pub api_version: Option<String>,
    pub retry: crate::providers::RetryPolicy,
}

impl ConfigProvider {
    /// Build a chat-completions provider; use [`Self::with_transport`] for
    /// Anthropic Messages.
    #[must_use]
    pub fn new(id: impl Into<String>, base_url: impl Into<String>, api_key: Option<String>, headers: BTreeMap<String, String>) -> Self {
        Self {
            id: id.into(),
            client: crate::http_client(),
            api_key: api_key.filter(|key| !key.is_empty()),
            base_url: base_url.into(),
            headers,
            transport: Transport::ChatCompletions,
            timeout: None,
            api_version: None,
            retry: crate::providers::RetryPolicy::from_env(),
        }
    }

    /// Select the wire format for this provider (builder form).
    #[must_use]
    pub fn with_transport(mut self, transport: Transport) -> Self {
        self.transport = transport;
        self
    }

    /// Replace the provider's retry budget (builder form; used by tests to
    /// keep retries immediate).
    #[must_use]
    #[allow(dead_code)]
    pub fn with_retry_policy(mut self, retry: crate::providers::RetryPolicy) -> Self {
        self.retry = retry;
        self
    }

    /// Build a provider from one `providers.<id>` (or legacy
    /// `provider.<id>`) entry. Returns `None` when the entry does not
    /// qualify for generic dispatch: it has an unsupported package (Bedrock
    /// and Google Vertex among them), or it has no usable `baseURL` and no
    /// transport default (Google). Packages containing `anthropic` select
    /// [`Transport::AnthropicMessages`], non-Vertex `google` selects
    /// [`Transport::GoogleGenerateContent`], `azure` selects
    /// [`Transport::AzureChatCompletions`], and `openai-compatible` (or no
    /// package) keeps chat completions.
    #[must_use]
    pub fn from_config(id: &str, raw: &Value) -> Option<Self> {
        if id.is_empty() || !raw.is_object() {
            return None;
        }
        let settings = entry_settings(raw);
        let package = configured_package(raw, &settings);
        let mut transport = Transport::from_package(package.as_deref())?;
        let base_url = configured_base_url(raw, &settings).or_else(|| transport.default_base_url().map(ToOwned::to_owned))?;
        // Legacy Azure entries migrated to `@ai-sdk/openai-compatible` keep
        // their `azure` id and resource URL; infer the Azure wire shape from
        // the id, the Azure host, or a pre-existing `api-version` query.
        if transport == Transport::ChatCompletions
            && (id.eq_ignore_ascii_case("azure")
                || base_url.to_ascii_lowercase().contains(".openai.azure.com")
                || base_url.to_ascii_lowercase().contains(".services.ai.azure.com")
                || base_url.to_ascii_lowercase().contains("api-version=")
                || setting_json(&settings, &["apiVersion", "api_version"]).is_some())
        {
            transport = Transport::AzureChatCompletions;
        }
        let timeout = configured_timeout(&settings);
        let api_version = (transport == Transport::AzureChatCompletions).then(|| configured_api_version(raw, &settings));
        let mut provider =
            Self::new(id, base_url, configured_api_key(raw, &settings), configured_headers(raw, &settings)).with_transport(transport);
        provider.timeout = timeout;
        provider.api_version = api_version;
        Some(provider)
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

/// One config provider eligible for `GET {baseURL}/models` discovery.
struct DiscoveryTarget {
    id: String,
    base_url: String,
    api_key: Option<String>,
    headers: BTreeMap<String, String>,
    package: Option<String>,
}

/// Discover models for every config provider that has a usable `baseURL`
/// and does not disable discovery with `settings.fetchModels: false`
/// (`fetch_models` is accepted too; absent means enabled). Both the native
/// `providers` and legacy `provider` sections are read; when neither exists,
/// `providers` may itself be the provider map. Requests run concurrently and
/// are bounded by [`DISCOVERY_TIMEOUT`]; failures are logged at debug level
/// and simply yield no models for that provider.
pub async fn discover_config_models(providers: &Value, client: &reqwest::Client) -> Vec<ModelInfo> {
    let targets = discovery_targets(providers);
    let futures = targets.iter().map(|target| discover_provider_models(client, target));
    let mut models: Vec<ModelInfo> = futures_util::future::join_all(futures).await.into_iter().flatten().collect();
    crate::catalog::intern_models(&mut models);
    models
}

/// Discover config-provider models and merge them into `registry` so
/// `/api/model` lists them. Explicit `providers.<id>.models` entries win:
/// they are never replaced by discovered duplicates. Returns the models
/// that were merged (empty when discovery is disabled or nothing answers).
pub async fn refresh_config_models(registry: &super::Registry, config: &Value) -> Vec<ModelInfo> {
    let client = crate::http_client();
    let mut discovered = discover_config_models(config, &client).await;
    if discovered.is_empty() {
        return discovered;
    }
    let explicit = crate::catalog::config_models(config);
    discovered.retain(|model| {
        !explicit
            .iter()
            .any(|explicit| explicit.provider_id == model.provider_id && (explicit.id == model.id || explicit.model_id == model.model_id))
    });
    if discovered.is_empty() {
        return discovered;
    }
    let merged = crate::catalog::merge_models(registry.models_snapshot(), discovered.clone());
    registry.replace_models(merged);
    discovered
}

fn discovery_targets(config: &Value) -> Vec<DiscoveryTarget> {
    let mut targets: Vec<DiscoveryTarget> = Vec::new();
    let mut sections: Vec<&Map<String, Value>> = Vec::new();
    for section in ["providers", "provider"] {
        if let Some(entries) = config.get(section).and_then(Value::as_object) {
            sections.push(entries);
        }
    }
    // Callers may pass the `providers` object itself rather than the whole
    // merged config; support both shapes.
    if sections.is_empty() {
        if let Some(entries) = config.as_object() {
            sections.push(entries);
        }
    }
    for entries in sections {
        for (id, raw) in entries {
            let Some(target) = discovery_target(id, raw) else {
                continue;
            };
            if let Some(existing) = targets.iter_mut().find(|existing| existing.id == target.id) {
                *existing = target;
            } else {
                targets.push(target);
            }
        }
    }
    targets
}

fn discovery_target(id: &str, raw: &Value) -> Option<DiscoveryTarget> {
    if id.is_empty() || !raw.is_object() {
        return None;
    }
    let settings = entry_settings(raw);
    if !fetch_models_enabled(raw, &settings) {
        return None;
    }
    let package = configured_package(raw, &settings);
    let base_url = configured_base_url(raw, &settings).or_else(|| {
        Transport::from_package(package.as_deref())
            .and_then(Transport::default_base_url)
            .map(ToOwned::to_owned)
    })?;
    Some(DiscoveryTarget {
        id: id.to_owned(),
        base_url,
        api_key: configured_api_key(raw, &settings).filter(|key| !key.is_empty()),
        headers: configured_headers(raw, &settings),
        package,
    })
}

/// `settings.fetchModels` (or `fetch_models`) opts out with `false`;
/// absent/`true` enables discovery. `raw` fallbacks cover the legacy shape
/// where discovery settings sit beside `options` instead of inside it.
fn fetch_models_enabled(raw: &Value, settings: &Map<String, Value>) -> bool {
    setting_bool(settings, &["fetchModels", "fetch_models"])
        .or_else(|| raw.get("fetchModels").and_then(Value::as_bool))
        .or_else(|| raw.get("fetch_models").and_then(Value::as_bool))
        .unwrap_or(true)
}

fn setting_bool(settings: &Map<String, Value>, keys: &[&str]) -> Option<bool> {
    keys.iter().find_map(|key| {
        settings
            .iter()
            .find(|(existing, _)| existing.eq_ignore_ascii_case(key))
            .and_then(|(_, value)| value.as_bool())
    })
}

fn setting_json<'a>(settings: &'a Map<String, Value>, keys: &[&str]) -> Option<&'a Value> {
    keys.iter().find_map(|key| {
        settings
            .iter()
            .find(|(existing, _)| existing.eq_ignore_ascii_case(key))
            .map(|(_, value)| value)
    })
}

/// `settings.timeout`: a positive millisecond number, `false` to disable, or
/// an object whose `total` (then `headers`) member carries the deadline.
/// Strings are accepted for config values that arrive JSON-encoded.
fn timeout_after_millis(millis: u64) -> Option<TimeoutSetting> {
    (millis > 0).then(|| TimeoutSetting::After(Duration::from_millis(millis)))
}

fn parse_timeout_setting(value: &Value) -> Option<TimeoutSetting> {
    match value {
        Value::Bool(false) | Value::Null => Some(TimeoutSetting::Disabled),
        Value::Number(number) => number.as_u64().and_then(timeout_after_millis),
        Value::String(text) => {
            let text = text.trim();
            if text.eq_ignore_ascii_case("false") {
                return Some(TimeoutSetting::Disabled);
            }
            text.parse::<u64>().ok().and_then(timeout_after_millis)
        }
        Value::Object(map) => ["total", "headers"]
            .iter()
            .find_map(|key| map.get(*key))
            .and_then(parse_timeout_setting),
        _ => None,
    }
}

fn configured_timeout(settings: &Map<String, Value>) -> Option<Duration> {
    match setting_json(settings, &["timeout"]).and_then(parse_timeout_setting) {
        Some(TimeoutSetting::After(timeout)) => Some(timeout),
        Some(TimeoutSetting::Disabled) | None => None,
    }
}

/// Per-model `settings.timeout` wins over the provider deadline; an explicit
/// `false` on the model removes the provider deadline.
fn timeout_for(model: &ModelInfo, provider_timeout: Option<Duration>) -> Option<Duration> {
    match setting_value(model, "timeout").and_then(parse_timeout_setting) {
        Some(TimeoutSetting::After(timeout)) => Some(timeout),
        Some(TimeoutSetting::Disabled) => None,
        None => provider_timeout,
    }
}

fn configured_api_version(raw: &Value, settings: &Map<String, Value>) -> String {
    setting_str(settings, &["apiVersion", "api_version"])
        .or_else(|| raw.get("apiVersion").and_then(Value::as_str))
        .or_else(|| raw.get("api_version").and_then(Value::as_str))
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map_or_else(|| AZURE_DEFAULT_API_VERSION.to_owned(), ToOwned::to_owned)
}

async fn discover_provider_models(client: &reqwest::Client, target: &DiscoveryTarget) -> Vec<ModelInfo> {
    let url = join_base_path(&target.base_url, MODELS_PATH);
    let mut headers: Vec<(String, String)> = target.headers.iter().map(|(name, value)| (name.clone(), value.clone())).collect();
    if let Some(key) = target.api_key.as_deref().filter(|key| !key.is_empty()) {
        if target.package.as_deref().is_some_and(is_google_package) {
            push_header(&mut headers, "x-goog-api-key", key);
        } else if target.package.as_deref().is_some_and(is_azure_package) {
            push_header(&mut headers, "api-key", key);
        } else {
            push_header(&mut headers, "Authorization", &format!("Bearer {key}"));
        }
    }
    let request = apply_headers(client.get(&url).header(reqwest::header::ACCEPT, "application/json"), &headers);
    let result = tokio::time::timeout(DISCOVERY_TIMEOUT, async {
        let response = request.send().await?.error_for_status()?;
        let value = response.json::<Value>().await?;
        Ok::<Value, reqwest::Error>(value)
    })
    .await;
    match result {
        Ok(Ok(value)) => parse_discovered_models(&target.id, target.package.as_deref(), &value),
        Ok(Err(error)) => {
            tracing::debug!(provider = %target.id, error = %error, "config provider model discovery failed");
            Vec::new()
        }
        Err(_) => {
            tracing::debug!(provider = %target.id, "config provider model discovery timed out");
            Vec::new()
        }
    }
}

fn is_google_package(package: &str) -> bool {
    let package = package.to_ascii_lowercase();
    package.contains("google") && !package.contains("vertex")
}

fn is_azure_package(package: &str) -> bool {
    package.to_ascii_lowercase().contains("azure")
}

fn discovered_model(provider_id: &str, package: Option<&str>, id: String, name: Option<String>) -> ModelInfo {
    ModelInfo {
        model_id: id.clone(),
        name: name.unwrap_or_else(|| id.clone()),
        id,
        provider_id: provider_id.to_owned(),
        model_type: "chat".into(),
        family: None,
        package: package.map(ToOwned::to_owned),
        settings: json!({}).into(),
        headers: BTreeMap::new().into(),
        capabilities: json!({"tools": true, "input": ["text"], "output": ["text"]}).into(),
        variants: Arc::from([]),
        cost: None,
        limit: None,
        enabled: true,
        status: Some("active".into()),
    }
}

/// Parse an OpenAI-style model list (`{"data":[{"id":"..."}]}`; a bare
/// array is also accepted) or a Gemini `{"models":[{"name":"models/..."}]}`
/// list into minimal chat [`ModelInfo`] entries. Entries without an id are
/// skipped; `name` falls back to the id.
fn parse_discovered_models(provider_id: &str, package: Option<&str>, value: &Value) -> Vec<ModelInfo> {
    let mut models: Vec<ModelInfo> = Vec::new();
    if let Some(items) = value.get("models").and_then(Value::as_array) {
        for item in items {
            if !item.is_object() {
                continue;
            }
            let Some(id) = item
                .get("id")
                .or_else(|| item.get("name"))
                .and_then(Value::as_str)
                .map(|id| id.trim_start_matches("models/"))
                .filter(|id| !id.is_empty())
                .map(ToOwned::to_owned)
            else {
                continue;
            };
            if models.iter().any(|model| model.id == id) {
                continue;
            }
            let name = item
                .get("displayName")
                .and_then(Value::as_str)
                .filter(|name| !name.is_empty())
                .map(ToOwned::to_owned);
            models.push(discovered_model(provider_id, package, id, name));
        }
        return models;
    }
    let items = value
        .get("data")
        .and_then(Value::as_array)
        .or_else(|| value.as_array())
        .map(Vec::as_slice)
        .unwrap_or_default();
    for item in items {
        if !item.is_object() {
            continue;
        }
        let Some(id) = item
            .get("id")
            .and_then(Value::as_str)
            .filter(|id| !id.is_empty())
            .map(ToOwned::to_owned)
        else {
            continue;
        };
        if models.iter().any(|model| model.id == id) {
            continue;
        }
        let name = item
            .get("name")
            .and_then(Value::as_str)
            .filter(|name| !name.is_empty())
            .map(ToOwned::to_owned);
        models.push(discovered_model(provider_id, package, id, name));
    }
    models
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

/// Plain-text rendering of a [`ChatMessage`] `content` value for the
/// Anthropic translation: a string as-is, an array of parts joined with
/// `\n` keeping string parts and each part's `text` field (images are
/// dropped — this helper is text-only), `null`/missing as empty, and any
/// other value as compact JSON.
fn content_text(content: Option<&Value>) -> String {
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

fn anthropic_text_block(text: &str) -> Value {
    json!({ "type": "text", "text": text })
}

/// Normalise a `tool_calls` value: an array as-is, a single object wrapped,
/// `null` as empty.
fn tool_call_values(tool_calls: &Value) -> anyhow::Result<Vec<Value>> {
    match tool_calls {
        Value::Array(calls) => Ok(calls.clone()),
        Value::Object(_) => Ok(vec![tool_calls.clone()]),
        Value::Null => Ok(Vec::new()),
        _ => anyhow::bail!("config anthropic: tool_calls must be a JSON array or object"),
    }
}

/// Extract `(id, name, input)` from one chat tool-call object. Accepts both
/// the chat-completions shape (`{id, function: {name, arguments}}`) and the
/// flat shape (`{call_id|id, name, arguments}`); string arguments are
/// JSON-parsed into the `input` object.
fn tool_call_parts(call: &Value) -> anyhow::Result<(String, String, Value)> {
    let function = call.get("function");
    let id = call
        .get("call_id")
        .or_else(|| call.get("id"))
        .and_then(Value::as_str)
        .filter(|id| !id.is_empty())
        .ok_or_else(|| anyhow::anyhow!("config anthropic: tool_call missing call_id/id"))?
        .to_owned();
    let name = function
        .and_then(|function| function.get("name"))
        .or_else(|| call.get("name"))
        .and_then(Value::as_str)
        .filter(|name| !name.is_empty())
        .ok_or_else(|| anyhow::anyhow!("config anthropic: tool_call missing function name"))?
        .to_owned();
    let raw = function
        .and_then(|function| function.get("arguments"))
        .or_else(|| call.get("arguments"));
    let input = match raw {
        None | Some(Value::Null) => json!({}),
        Some(Value::String(arguments)) if arguments.is_empty() => json!({}),
        Some(Value::String(arguments)) => {
            serde_json::from_str::<Value>(arguments).context("config anthropic: tool_call arguments are not valid JSON")?
        }
        Some(other) => other.clone(),
    };
    Ok((id, name, if input.is_null() { json!({}) } else { input }))
}

/// Anthropic content blocks for one non-system, non-tool message: text
/// parts from `content`, then one `tool_use` block per `tool_calls` entry.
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
        for call in tool_call_values(tool_calls)? {
            let (id, name, input) = tool_call_parts(&call)?;
            blocks.push(json!({ "type": "tool_use", "id": id, "name": name, "input": input }));
        }
    }
    Ok(blocks)
}

/// `max_tokens` for an Anthropic request: the first non-null token-cap
/// setting, else the model's output limit, else 4096 (the field is
/// required by the Messages API).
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

/// Text parts for one Gemini content entry. Mirrors the Anthropic text-only
/// lowering: string content as-is, array parts keep their `text` values,
/// images are dropped, other values become compact JSON.
fn google_content_parts(message: &ChatMessage) -> anyhow::Result<Vec<Value>> {
    let mut parts = Vec::new();
    match message.content.as_ref() {
        None | Some(Value::Null) => {}
        Some(Value::String(text)) => {
            if !text.is_empty() {
                parts.push(json!({ "text": text }));
            }
        }
        Some(Value::Array(items)) => {
            for item in items {
                let text = match item {
                    Value::String(text) => Some(text.as_str()),
                    other => other.get("text").and_then(Value::as_str),
                };
                if let Some(text) = text.filter(|text| !text.is_empty()) {
                    parts.push(json!({ "text": text }));
                }
            }
        }
        Some(other) => {
            let text = other.to_string();
            if !text.is_empty() {
                parts.push(json!({ "text": text }));
            }
        }
    }
    if let Some(tool_calls) = &message.tool_calls {
        for call in tool_call_values(tool_calls)? {
            let (id, name, input) = tool_call_parts(&call)?;
            parts.push(json!({
                "functionCall": {
                    "id": id,
                    "name": name,
                    "args": input,
                }
            }));
        }
    }
    Ok(parts)
}

/// The function name for a tool result: the message's own `name`, else the
/// name of the matching assistant `tool_calls` entry, else the call id.
fn google_tool_response_name(messages: &[ChatMessage], message: &ChatMessage, call_id: &str) -> String {
    if let Some(name) = message.name.as_deref().filter(|name| !name.is_empty()) {
        return name.to_owned();
    }
    for previous in messages {
        let Some(calls) = previous.tool_calls.as_ref().and_then(Value::as_array) else {
            continue;
        };
        for call in calls {
            if let Ok((id, name, _)) = tool_call_parts(call) {
                if id == call_id {
                    return name;
                }
            }
        }
    }
    call_id.to_owned()
}

/// Map `model.settings` request parameters into Gemini's `generationConfig`.
/// Keys win over a literal `generationConfig` object so a model can override
/// a provider-level default. `max_tokens` falls back to `limit.output`.
fn google_generation_config(model: &ModelInfo) -> Option<Value> {
    let mut config = Map::new();
    if let Some(existing) = setting_value(model, "generationConfig").and_then(Value::as_object) {
        config.extend(existing.clone());
    }
    if let Some(settings) = model.settings.as_object() {
        for (key, value) in settings {
            if value.is_null() || is_provider_setting_key(key) {
                continue;
            }
            let normalized = key.to_ascii_lowercase().replace(['_', '-'], "");
            let target = match normalized.as_str() {
                "temperature" => "temperature",
                "maxtokens" | "maxoutputtokens" | "maxcompletiontokens" => "maxOutputTokens",
                "topp" => "topP",
                "topk" => "topK",
                "stop" | "stopsequences" => "stopSequences",
                "presencepenalty" => "presencePenalty",
                "frequencypenalty" => "frequencyPenalty",
                "seed" => "seed",
                "candidatecount" => "candidateCount",
                "thinkingconfig" => "thinkingConfig",
                _ => continue,
            };
            config.insert(target.to_owned(), value.clone());
        }
    }
    if !config.contains_key("maxOutputTokens") {
        if let Some(output) = model
            .limit
            .as_ref()
            .and_then(|limit| limit.get("output"))
            .filter(|value| !value.is_null())
        {
            config.insert("maxOutputTokens".to_owned(), output.clone());
        }
    }
    (!config.is_empty()).then_some(Value::Object(config))
}

/// Pure: build the Gemini `generateContent` request body used by Google
/// config providers. System turns become `systemInstruction`; tool results
/// become `functionResponse` parts; assistant tool calls become
/// `functionCall` parts. `model.settings` parameters map into
/// `generationConfig`, while provider configuration keys never reach the
/// body.
///
/// # Errors
/// Returns an error for an unsupported `tool_calls` shape or a tool call
/// without id/name/valid JSON arguments.
pub fn build_google_body(model: &ModelInfo, messages: &[ChatMessage], tools: &[ToolDef]) -> anyhow::Result<Value> {
    let mut system_parts: Vec<Value> = Vec::new();
    let mut contents: Vec<Value> = Vec::new();
    for message in messages {
        if message.role.eq_ignore_ascii_case("system") || message.role.eq_ignore_ascii_case("developer") {
            let text = content_text(message.content.as_ref());
            if !text.is_empty() {
                system_parts.push(json!({ "text": text }));
            }
            continue;
        }
        if message.role.eq_ignore_ascii_case("tool") || message.role.eq_ignore_ascii_case("function") {
            let call_id = message.tool_call_id.as_deref().or(message.name.as_deref()).unwrap_or_default();
            let name = google_tool_response_name(messages, message, call_id);
            let text = content_text(message.content.as_ref());
            let mut response = Map::new();
            response.insert("name".into(), Value::String(name.clone()));
            response.insert("content".into(), Value::String(text));
            let mut part = Map::new();
            part.insert("name".into(), Value::String(name));
            part.insert("response".into(), Value::Object(response));
            if !call_id.is_empty() {
                part.insert("id".into(), Value::String(call_id.to_owned()));
            }
            contents.push(json!({ "role": "user", "parts": [{ "functionResponse": part }] }));
            continue;
        }
        let role = if message.role.eq_ignore_ascii_case("assistant") {
            "model"
        } else {
            "user"
        };
        let mut parts = google_content_parts(message)?;
        if parts.is_empty() {
            parts.push(json!({ "text": "" }));
        }
        contents.push(json!({ "role": role, "parts": parts }));
    }

    let mut body = Map::new();
    if let Some(settings) = model.settings.as_object() {
        for (key, value) in settings {
            if value.is_null()
                || is_provider_setting_key(key)
                || RESERVED_BODY_KEYS.iter().any(|reserved| reserved.eq_ignore_ascii_case(key))
            {
                continue;
            }
            let normalized = key.to_ascii_lowercase().replace(['_', '-'], "");
            if !matches!(
                normalized.as_str(),
                "cachedcontent" | "safetysettings" | "servicetier" | "labels" | "toolconfig" | "continuationtoken"
            ) {
                continue;
            }
            body.insert(key.clone(), value.clone());
        }
    }
    if !system_parts.is_empty() {
        body.insert("systemInstruction".into(), json!({ "parts": system_parts }));
    }
    body.insert("contents".into(), Value::Array(contents));
    if let Some(generation_config) = google_generation_config(model) {
        body.insert("generationConfig".into(), generation_config);
    }
    if tools.is_empty() {
        body.remove("tools");
    } else {
        let declarations: Vec<Value> = tools
            .iter()
            .map(|tool| {
                json!({
                    "name": tool.name,
                    "description": tool.description,
                    "parametersJsonSchema": tool.parameters,
                })
            })
            .collect();
        body.insert("tools".into(), json!([{ "functionDeclarations": declarations }]));
    }
    Ok(Value::Object(body))
}

/// Pure: build the Anthropic Messages request body.
///
/// `system`/`developer` messages become the top-level `system` string
/// (joined with `\n\n`); `tool`/`function` messages become `user` messages
/// holding one `tool_result` block; every other message becomes a
/// `user`/`assistant` message of content blocks. Extra `model.settings`
/// merge first, then managed fields overwrite them; tools are emitted only
/// when non-empty. `stream` is always `true`, and `max_tokens` is always
/// present (see [`anthropic_max_tokens`]).
///
/// # Errors
/// Returns an error for a `tool` message without `tool_call_id`, an
/// unsupported `tool_calls` shape, a tool call without id/name, or tool-call
/// arguments that are not valid JSON.
pub fn build_anthropic_body(model: &ModelInfo, messages: &[ChatMessage], tools: &[ToolDef]) -> anyhow::Result<Value> {
    let mut system_parts: Vec<String> = Vec::new();
    let mut translated: Vec<Value> = Vec::new();
    for message in messages {
        if message.role.eq_ignore_ascii_case("system") || message.role.eq_ignore_ascii_case("developer") {
            let text = content_text(message.content.as_ref());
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
                .ok_or_else(|| anyhow::anyhow!("config anthropic: tool message missing tool_call_id"))?;
            translated.push(json!({
                "role": "user",
                "content": [{
                    "type": "tool_result",
                    "tool_use_id": tool_use_id,
                    "content": content_text(message.content.as_ref()),
                }],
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
            blocks.push(anthropic_text_block(&content_text(message.content.as_ref())));
        }
        translated.push(json!({ "role": role, "content": blocks }));
    }

    let mut body = Map::new();
    if let Some(settings) = model.settings.as_object() {
        for (key, value) in settings {
            let managed = ANTHROPIC_MANAGED_BODY_KEYS.iter().any(|managed| managed.eq_ignore_ascii_case(key));
            if !managed && !is_provider_setting_key(key) {
                body.insert(key.clone(), value.clone());
            }
        }
    }
    body.insert("model".into(), Value::String(model.model_id.clone()));
    if !system_parts.is_empty() {
        body.insert("system".into(), Value::String(system_parts.join("\n\n")));
    }
    body.insert("messages".into(), Value::Array(translated));
    body.insert("stream".into(), Value::Bool(true));
    body.insert("max_tokens".into(), anthropic_max_tokens(model));
    if tools.is_empty() {
        body.remove("tools");
    } else {
        let tools: Vec<Value> = tools
            .iter()
            .map(|tool| {
                json!({
                    "name": tool.name,
                    "description": tool.description,
                    "input_schema": tool.parameters,
                })
            })
            .collect();
        body.insert("tools".into(), Value::Array(tools));
    }
    Ok(Value::Object(body))
}

/// Join a path onto `base_url`, preserving any query string the base
/// carries (Azure-style `…?api-version=…`) and merging a path query.
fn join_base_path(base_url: &str, path: &str) -> String {
    let (base, base_query) = base_url
        .trim()
        .split_once('?')
        .map_or((base_url.trim(), None), |(base, query)| (base, Some(query)));
    let (path, path_query) = path.split_once('?').map_or((path, None), |(path, query)| (path, Some(query)));
    let mut url = format!("{}{}", base.trim_end_matches('/'), path);
    let queries: Vec<&str> = [base_query, path_query]
        .into_iter()
        .flatten()
        .map(str::trim)
        .filter(|query| !query.is_empty())
        .collect();
    if !queries.is_empty() {
        url.push('?');
        url.push_str(&queries.join("&"));
    }
    url
}

fn append_query_param(url: String, name: &str, value: &str) -> String {
    let has_param = url.split_once('?').is_some_and(|(_, query)| {
        query
            .split('&')
            .any(|pair| pair.split('=').next().is_some_and(|key| key.eq_ignore_ascii_case(name)))
    });
    if has_param {
        return url;
    }
    let mut url = url;
    url.push(if url.contains('?') { '&' } else { '?' });
    url.push_str(name);
    url.push('=');
    url.push_str(value);
    url
}

/// Anthropic Messages URL for `base_url`: `/v1/messages`, or `/messages`
/// when the configured base already ends in `/v1`.
fn anthropic_messages_url(base_url: &str) -> String {
    let base = base_url.split('?').next().unwrap_or(base_url).trim_end_matches('/');
    if base.to_ascii_lowercase().ends_with("/v1") {
        join_base_path(base_url, "/messages")
    } else {
        join_base_path(base_url, ANTHROPIC_MESSAGES_PATH)
    }
}

/// Gemini streaming URL. The upstream Google provider pins SSE framing in
/// the URL (`:streamGenerateContent?alt=sse`).
fn google_stream_url(base_url: &str, model_id: &str) -> String {
    let model_id = model_id.trim_start_matches("models/");
    join_base_path(base_url, &format!("/models/{model_id}:streamGenerateContent?alt=sse"))
}

/// Azure chat-completions URL: `/v1/chat/completions` under the resource
/// root (not repeated when the base already ends in `/v1`), plus
/// `api-version`. A base query string is retained.
fn azure_chat_url(base_url: &str, api_version: &str) -> String {
    let base = base_url.split('?').next().unwrap_or(base_url).trim_end_matches('/');
    let path = if base.to_ascii_lowercase().ends_with("/v1") {
        CHAT_COMPLETIONS_PATH
    } else {
        "/v1/chat/completions"
    };
    append_query_param(join_base_path(base_url, path), "api-version", api_version)
}

/// Normalise an Anthropic `stop_reason` to the chat-completions
/// finish-reason vocabulary; unrecognised values pass through verbatim.
fn anthropic_finish_reason(stop_reason: &str) -> String {
    match stop_reason {
        "end_turn" | "stop_sequence" => "stop".to_owned(),
        "tool_use" => "tool_calls".to_owned(),
        "max_tokens" => "length".to_owned(),
        "refusal" => "content_filter".to_owned(),
        other => other.to_owned(),
    }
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
                    index: call
                        .get("index")
                        .and_then(Value::as_u64)
                        .and_then(|index| usize::try_from(index).ok())
                        .unwrap_or(index),
                    id: call.get("id").and_then(Value::as_str).map(ToOwned::to_owned),
                    name: function
                        .and_then(|function| function.get("name"))
                        .and_then(Value::as_str)
                        .map(ToOwned::to_owned),
                    args_delta: function.and_then(|function| function.get("arguments")).map_or_else(
                        String::new,
                        |arguments| match arguments {
                            // Compatible servers occasionally send the
                            // non-streaming arguments as a JSON object
                            // instead of the OpenAI string form.
                            Value::String(text) => text.clone(),
                            other => other.to_string(),
                        },
                    ),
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

/// Convert a buffered, non-streaming Anthropic Messages reply into
/// normalized events. Fallback for servers that ignore `stream: true`.
fn anthropic_non_stream_events(text: &str) -> Vec<anyhow::Result<StreamEvent>> {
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
    if let Some(blocks) = value.get("content").and_then(Value::as_array) {
        for (index, block) in blocks.iter().enumerate() {
            match block.get("type").and_then(Value::as_str) {
                Some("text") => {
                    if let Some(text) = block.get("text").and_then(Value::as_str).filter(|text| !text.is_empty()) {
                        events.push(Ok(StreamEvent::TextDelta(text.to_owned())));
                    }
                }
                Some("tool_use") => {
                    events.push(Ok(StreamEvent::ToolCallDelta {
                        index,
                        id: block.get("id").and_then(Value::as_str).map(ToOwned::to_owned),
                        name: block.get("name").and_then(Value::as_str).map(ToOwned::to_owned),
                        args_delta: block.get("input").map_or_else(String::new, Value::to_string),
                    }));
                }
                _ => {}
            }
        }
    }
    if let Some(stop_reason) = value.get("stop_reason").and_then(Value::as_str) {
        events.push(Ok(StreamEvent::Done {
            finish_reason: Some(anthropic_finish_reason(stop_reason)),
        }));
    }
    events
}

/// Map a Gemini `finishReason` to the chat-completions finish vocabulary.
fn google_finish_reason(reason: &str, has_tool_calls: bool) -> String {
    match reason.to_ascii_lowercase().as_str() {
        "stop" if has_tool_calls => "tool_calls".to_owned(),
        "stop" | "other" => "stop".to_owned(),
        "max_tokens" => "length".to_owned(),
        "safety" | "recitation" | "blocklist" | "prohibited_content" | "spii" => "content_filter".to_owned(),
        "malformed_function_call" | "unexpected_tool_call" => "tool_calls".to_owned(),
        other => other.to_owned(),
    }
}

/// Translate one Gemini streaming event (`candidates[].content.parts[]`,
/// `usageMetadata`, `error`) into normalized events. `tool_index` and
/// `has_tool_calls` carry across events of one response.
fn google_events(value: &Value, tool_index: &mut usize, has_tool_calls: &mut bool) -> Vec<anyhow::Result<StreamEvent>> {
    let mut events = Vec::new();
    if let Some(error) = value.get("error").filter(|error| !error.is_null()) {
        let message = error
            .get("message")
            .and_then(Value::as_str)
            .map_or_else(|| error.to_string(), ToOwned::to_owned);
        let message: String = message.chars().take(512).collect();
        events.push(Err(anyhow::anyhow!("provider stream error: {message}")));
        return events;
    }
    if let Some(usage) = value.get("usageMetadata").filter(|usage| !usage.is_null()) {
        events.push(Ok(StreamEvent::Usage(usage.clone())));
    }
    let candidates = value.get("candidates").and_then(Value::as_array);
    let mut saw_finish = false;
    for candidate in candidates.into_iter().flatten() {
        if let Some(parts) = candidate
            .get("content")
            .and_then(|content| content.get("parts"))
            .and_then(Value::as_array)
        {
            for part in parts {
                if let Some(text) = part.get("text").and_then(Value::as_str) {
                    if text.is_empty() {
                        continue;
                    }
                    if part.get("thought").and_then(Value::as_bool).unwrap_or(false) {
                        events.push(Ok(StreamEvent::ReasoningDelta(text.to_owned())));
                    } else {
                        events.push(Ok(StreamEvent::TextDelta(text.to_owned())));
                    }
                    continue;
                }
                let Some(call) = part.get("functionCall") else {
                    continue;
                };
                *has_tool_calls = true;
                let args = call.get("args").cloned().unwrap_or_else(|| json!({}));
                let args_delta = match args {
                    Value::String(text) => text,
                    other => other.to_string(),
                };
                events.push(Ok(StreamEvent::ToolCallDelta {
                    index: *tool_index,
                    id: call.get("id").and_then(Value::as_str).map(ToOwned::to_owned),
                    name: call.get("name").and_then(Value::as_str).map(ToOwned::to_owned),
                    args_delta,
                }));
                *tool_index += 1;
            }
        }
        if let Some(reason) = candidate.get("finishReason").and_then(Value::as_str) {
            saw_finish = true;
            events.push(Ok(StreamEvent::Done {
                finish_reason: Some(google_finish_reason(reason, *has_tool_calls)),
            }));
        }
    }
    if !saw_finish {
        if let Some(block_reason) = value
            .get("promptFeedback")
            .and_then(|feedback| feedback.get("blockReason"))
            .and_then(Value::as_str)
        {
            events.push(Ok(StreamEvent::Done {
                finish_reason: Some(google_finish_reason(block_reason, *has_tool_calls)),
            }));
        }
    }
    events
}

/// Parse Gemini SSE text (`data: {...}` lines; `[DONE]` is tolerated).
fn parse_google_sse_text(text: &str) -> Vec<anyhow::Result<StreamEvent>> {
    let mut events = Vec::new();
    let mut tool_index = 0;
    let mut has_tool_calls = false;
    for line in text.lines() {
        let Some(data) = line.strip_prefix("data:") else {
            continue;
        };
        let data = data.trim();
        if data == "[DONE]" {
            events.push(Ok(StreamEvent::Done { finish_reason: None }));
            continue;
        }
        let Ok(value) = serde_json::from_str::<Value>(data) else {
            continue;
        };
        events.extend(google_events(&value, &mut tool_index, &mut has_tool_calls));
    }
    events
}

/// Convert a buffered, non-streaming Gemini reply into normalized events.
fn google_non_stream_events(text: &str) -> Vec<anyhow::Result<StreamEvent>> {
    let Ok(value) = serde_json::from_str::<Value>(text) else {
        return Vec::new();
    };
    let mut tool_index = 0;
    let mut has_tool_calls = false;
    google_events(&value, &mut tool_index, &mut has_tool_calls)
}

/// Buffered SSE stream for Gemini, using [`parse_google_sse_text`] over
/// complete chunks.
pub(crate) fn sse_google_stream<S>(stream: S) -> BoxStream
where
    S: futures_util::Stream<Item = Result<bytes::Bytes, reqwest::Error>> + Send + 'static,
{
    use futures_util::StreamExt;
    let init = (stream.boxed(), String::new(), std::collections::VecDeque::new());
    Box::pin(futures_util::stream::unfold(
        init,
        |(mut stream, mut buf, mut pending)| async move {
            loop {
                if let Some(event) = pending.pop_front() {
                    return Some((event, (stream, buf, pending)));
                }
                match stream.next().await {
                    Some(Ok(chunk)) => {
                        buf.push_str(&String::from_utf8_lossy(&chunk));
                        let cut = buf.rfind('\n').map(|index| index + 1).unwrap_or(0);
                        if cut == 0 {
                            continue;
                        }
                        let complete: String = buf.drain(..cut).collect();
                        for event in parse_google_sse_text(&complete) {
                            pending.push_back(event);
                        }
                    }
                    Some(Err(error)) => return Some((Err(error.into()), (stream, buf, pending))),
                    None => {
                        if buf.is_empty() {
                            return None;
                        }
                        let rest = std::mem::take(&mut buf);
                        for event in parse_google_sse_text(&rest) {
                            pending.push_back(event);
                        }
                        if let Some(event) = pending.pop_front() {
                            return Some((event, (stream, buf, pending)));
                        }
                        return None;
                    }
                }
            }
        },
    ))
}

/// Buffered SSE stream for Anthropic Messages: the same unfold/buffer
/// pattern as [`super::sse_openai_stream`], but complete chunks are fed
/// through [`super::go::parse_anthropic_sse_line`].
pub(crate) fn sse_anthropic_stream<S>(stream: S) -> BoxStream
where
    S: futures_util::Stream<Item = Result<bytes::Bytes, reqwest::Error>> + Send + 'static,
{
    use futures_util::StreamExt;
    let init = (stream.boxed(), String::new(), std::collections::VecDeque::new());
    Box::pin(futures_util::stream::unfold(
        init,
        |(mut stream, mut buf, mut pending)| async move {
            loop {
                if let Some(event) = pending.pop_front() {
                    return Some((event, (stream, buf, pending)));
                }
                match stream.next().await {
                    Some(Ok(chunk)) => {
                        buf.push_str(&String::from_utf8_lossy(&chunk));
                        let cut = buf.rfind('\n').map(|index| index + 1).unwrap_or(0);
                        if cut == 0 {
                            continue;
                        }
                        let complete: String = buf.drain(..cut).collect();
                        for event in super::go::parse_anthropic_sse_line(&complete) {
                            pending.push_back(event);
                        }
                    }
                    Some(Err(error)) => return Some((Err(error.into()), (stream, buf, pending))),
                    None => {
                        if buf.is_empty() {
                            return None;
                        }
                        let rest = std::mem::take(&mut buf);
                        for event in super::go::parse_anthropic_sse_line(&rest) {
                            pending.push_back(event);
                        }
                        if let Some(event) = pending.pop_front() {
                            return Some((event, (stream, buf, pending)));
                        }
                        return None;
                    }
                }
            }
        },
    ))
}

/// Shadow copy of one in-flight tool call, kept only so its arguments can
/// be validated once the inner stream ends. The fragments themselves are
/// streamed through immediately (see [`assemble_tool_calls`]); the session
/// engine stitches them by index, so the shadow needs no id/name merging
/// (split names included — the session merger appends fragments).
#[derive(Default)]
struct PendingToolCall {
    arguments: String,
}

/// Finish a streamed tool-call sequence from the shadow copies: emit a
/// `"{}"` correction fragment for any call whose fragments carried no
/// argument text (the assembled form emitted before incremental streaming),
/// then a single coalesced `Done`, then one validation `Err` per malformed
/// call. The chat-completions finish reason (`tool_calls`) is preserved;
/// when the server only sent `[DONE]` but did produce calls, `tool_calls`
/// is synthesized.
fn finish_tool_calls(calls: BTreeMap<usize, PendingToolCall>, done: Vec<Option<String>>) -> Vec<anyhow::Result<StreamEvent>> {
    let saw_done = !done.is_empty();
    let has_tool_calls = !calls.is_empty();
    let mut events: Vec<anyhow::Result<StreamEvent>> = Vec::with_capacity(calls.len() + 1);
    let mut errors: Vec<anyhow::Result<StreamEvent>> = Vec::new();
    for (index, call) in calls {
        if call.arguments.trim().is_empty() {
            // The streamed fragments carried only empty argument text; the
            // session accumulator would record `""` (a JSON parse error
            // downstream) where assembling used to emit `"{}"`. Append the
            // correction fragment so the stitched end state is unchanged.
            events.push(Ok(StreamEvent::ToolCallDelta {
                index,
                id: None,
                name: None,
                args_delta: "{}".to_owned(),
            }));
            continue;
        }
        if let Err(error) = serde_json::from_str::<Value>(&call.arguments) {
            // The raw fragments were already streamed, so the session
            // engine settles truncated calls itself (e.g.
            // tool.input-incomplete on a `length` finish). The Err follows
            // Done for consumers that surface it directly.
            errors.push(Err(anyhow::anyhow!(
                "config provider tool call {index} {}: {error}: {}",
                super::MALFORMED_ARGS_MARKER,
                truncate_body(&call.arguments, 512)
            )));
        }
    }
    let finish_reason = done
        .into_iter()
        .flatten()
        .next()
        .or_else(|| has_tool_calls.then(|| "tool_calls".to_owned()));
    if saw_done || finish_reason.is_some() {
        events.push(Ok(StreamEvent::Done { finish_reason }));
    }
    // Malformed-argument errors follow Done so a `length` finish is not lost:
    // consumers break on the first Err, and the session engine needs the
    // finish reason to settle truncated calls as input-incomplete.
    events.extend(errors);
    events
}

/// Stream `ToolCallDelta` fragments through as they arrive, keeping a
/// shadow copy of each call's arguments purely for end-of-stream
/// validation (see [`finish_tool_calls`]). Consumers stitch fragments by
/// index themselves — the session engine's `merge_tool_call_delta` already
/// does, which is also how the Go provider's Anthropic/Responses paths
/// stream — so pending calls are visible to interrupt/transport-error
/// settling instead of being withheld until EOF, and text/tool order
/// follows the wire. `Done` stays held back and coalesced (one `Done` with
/// the first finish reason, emitted at EOF before any validation `Err`),
/// which also repairs same-chunk ordering where the chat-completions
/// reader surfaces the finish reason before that chunk's fragments. An
/// inner `Err` passes through immediately: the fragments already emitted
/// let the session abort path record the partial calls, and the shadow is
/// dropped with the stream when the consumer stops polling.
///
/// This applies to every transport routed here (ChatCompletions/Azure and
/// AnthropicMessages, SSE and buffered fallback alike): the Anthropic
/// parser already emits `content_block_start` as a first fragment
/// (id/name; empty argument text for the usual `{}` initial input, covered
/// by the `"{}"` correction above) and each `input_json_delta` as a
/// following fragment — the same incremental shape the Go Anthropic path
/// feeds the session without assembly — so no transport keeps buffering.
fn assemble_tool_calls(stream: BoxStream) -> BoxStream {
    use futures_util::StreamExt;
    type AssemblyState = (
        BoxStream,
        BTreeMap<usize, PendingToolCall>,
        Vec<Option<String>>,
        std::collections::VecDeque<anyhow::Result<StreamEvent>>,
        bool,
    );
    let init: AssemblyState = (stream, BTreeMap::new(), Vec::new(), std::collections::VecDeque::new(), false);
    Box::pin(futures_util::stream::unfold(
        init,
        |(mut stream, mut calls, mut done, mut pending, mut exhausted)| async move {
            loop {
                if let Some(event) = pending.pop_front() {
                    return Some((event, (stream, calls, done, pending, exhausted)));
                }
                if exhausted {
                    return None;
                }
                match stream.next().await {
                    Some(Ok(StreamEvent::ToolCallDelta {
                        index,
                        id,
                        name,
                        args_delta,
                    })) => {
                        calls.entry(index).or_default().arguments.push_str(&args_delta);
                        let event = Ok(StreamEvent::ToolCallDelta {
                            index,
                            id,
                            name,
                            args_delta,
                        });
                        return Some((event, (stream, calls, done, pending, exhausted)));
                    }
                    Some(Ok(StreamEvent::Done { finish_reason })) => done.push(finish_reason),
                    Some(event) => return Some((event, (stream, calls, done, pending, exhausted))),
                    None => {
                        exhausted = true;
                        pending = finish_tool_calls(std::mem::take(&mut calls), std::mem::take(&mut done)).into();
                    }
                }
            }
        },
    ))
}

/// Stream the provider reply for `transport`: `text/event-stream` bodies go
/// through the matching SSE reader; any other body is buffered and
/// translated (or handed to the SSE line parser when a server sent SSE lines
/// under a JSON content type). Chat-completions and Anthropic events are then
/// run through [`assemble_tool_calls`], which streams tool-call fragments
/// through incrementally and validates the assembled arguments at EOF.
async fn response_stream(response: reqwest::Response, transport: Transport) -> BoxStream {
    let is_sse = response
        .headers()
        .get(reqwest::header::CONTENT_TYPE)
        .and_then(|value| value.to_str().ok())
        .is_some_and(|value| value.to_ascii_lowercase().contains("text/event-stream"));
    if is_sse {
        return match transport {
            Transport::ChatCompletions | Transport::AzureChatCompletions => {
                assemble_tool_calls(crate::providers::sse_openai_stream(response.bytes_stream()))
            }
            Transport::AnthropicMessages => assemble_tool_calls(sse_anthropic_stream(response.bytes_stream())),
            Transport::GoogleGenerateContent => sse_google_stream(response.bytes_stream()),
        };
    }
    match response.text().await {
        Ok(text) => {
            let events: Vec<anyhow::Result<StreamEvent>> = if text.trim_start().starts_with("data:") {
                match transport {
                    Transport::ChatCompletions | Transport::AzureChatCompletions => crate::providers::parse_sse_text(&text),
                    Transport::AnthropicMessages => super::go::parse_anthropic_sse_line(&text),
                    Transport::GoogleGenerateContent => parse_google_sse_text(&text),
                }
            } else {
                match transport {
                    Transport::ChatCompletions | Transport::AzureChatCompletions => non_stream_events(&text),
                    Transport::AnthropicMessages => anthropic_non_stream_events(&text),
                    Transport::GoogleGenerateContent => google_non_stream_events(&text),
                }
            };
            let stream = Box::pin(futures_util::stream::iter(events));
            match transport {
                Transport::ChatCompletions | Transport::AzureChatCompletions | Transport::AnthropicMessages => assemble_tool_calls(stream),
                Transport::GoogleGenerateContent => stream,
            }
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
            let (body, url) = match self.transport {
                Transport::ChatCompletions => (
                    build_body(model, messages, tools)
                        .with_context(|| format!("build config provider request body for model {}", model.model_id))?,
                    join_base_path(&self.base_url, CHAT_COMPLETIONS_PATH),
                ),
                Transport::AnthropicMessages => (
                    build_anthropic_body(model, messages, tools)
                        .with_context(|| format!("build config anthropic request body for model {}", model.model_id))?,
                    anthropic_messages_url(&self.base_url),
                ),
                Transport::GoogleGenerateContent => (
                    build_google_body(model, messages, tools)
                        .with_context(|| format!("build config google request body for model {}", model.model_id))?,
                    google_stream_url(&self.base_url, &model.model_id),
                ),
                Transport::AzureChatCompletions => (
                    build_body(model, messages, tools)
                        .with_context(|| format!("build config azure request body for model {}", model.model_id))?,
                    azure_chat_url(&self.base_url, self.api_version.as_deref().unwrap_or(AZURE_DEFAULT_API_VERSION)),
                ),
            };
            let mut headers: Vec<(String, String)> = self.headers.iter().map(|(name, value)| (name.clone(), value.clone())).collect();
            // Config model headers repeat the provider headers in the
            // catalog; `push_header` replaces instead of duplicating.
            for (name, value) in model.headers.iter() {
                push_header(&mut headers, name, value);
            }
            if let Some(settings) = model.settings.as_object() {
                if let Some(map) = settings
                    .iter()
                    .find(|(key, _)| key.eq_ignore_ascii_case("headers"))
                    .and_then(|(_, value)| value.as_object())
                {
                    for (name, value) in map {
                        if let Some(value) = value.as_str().map(str::trim).filter(|value| !value.is_empty()) {
                            push_header(&mut headers, name, &expand_env_templates(value));
                        }
                    }
                }
            }
            match self.transport {
                Transport::ChatCompletions => {
                    if let Some(key) = self.api_key.as_deref().filter(|key| !key.is_empty()) {
                        push_header(&mut headers, "Authorization", &format!("Bearer {key}"));
                    }
                }
                Transport::AnthropicMessages => {
                    if let Some(key) = self.api_key.as_deref().filter(|key| !key.is_empty()) {
                        push_header(&mut headers, "x-api-key", key);
                    }
                    if !has_header(&headers, "anthropic-version") {
                        push_header(&mut headers, "anthropic-version", ANTHROPIC_VERSION);
                    }
                }
                Transport::GoogleGenerateContent => {
                    if let Some(key) = self.api_key.as_deref().filter(|key| !key.is_empty()) {
                        push_header(&mut headers, "x-goog-api-key", key);
                    }
                }
                Transport::AzureChatCompletions => {
                    if let Some(key) = self.api_key.as_deref().filter(|key| !key.is_empty()) {
                        push_header(&mut headers, "api-key", key);
                    }
                }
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
            let send = crate::providers::with_retry(&self.retry, || apply_headers(self.client.post(&url), &headers).json(&body).send());
            let timeout = timeout_for(model, self.timeout);
            let response = match timeout {
                Some(timeout) => match tokio::time::timeout(timeout, send).await {
                    Ok(result) => result.with_context(|| format!("config provider {} request to {url} failed", self.id))?,
                    Err(_) => anyhow::bail!(
                        "config provider {} request to {url} timed out after {} ms",
                        self.id,
                        timeout.as_millis()
                    ),
                },
                None => send
                    .await
                    .with_context(|| format!("config provider {} request to {url} failed", self.id))?,
            };
            let status = response.status();
            if !status.is_success() {
                let text = truncate_body(&response.text().await.unwrap_or_default(), 512);
                if text.is_empty() {
                    anyhow::bail!("config provider {} request failed with status {status}", self.id);
                }
                anyhow::bail!("config provider {} request failed with status {status}: {text}", self.id);
            }
            Ok(response_stream(response, self.transport).await)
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

    /// Existing single-response tests expect the first failure verbatim.
    fn no_retry() -> crate::providers::RetryPolicy {
        crate::providers::RetryPolicy {
            max_retries: 0,
            base_delay_ms: 0,
        }
    }

    fn test_model(settings: Value) -> ModelInfo {
        ModelInfo {
            id: "mock-1".into(),
            model_id: "mock-1".into(),
            provider_id: "mockprov".into(),
            model_type: "chat".into(),
            family: None,
            name: "Mock 1".into(),
            package: Some("aisdk:@ai-sdk/openai-compatible".into()),
            settings: settings.into(),
            headers: BTreeMap::new().into(),
            capabilities: json!({}).into(),
            variants: Arc::from([]),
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
                "settings": {
                    "baseURL": "http://127.0.0.1:9/v1/",
                    "apiKey": "secret",
                    "headers": {"x-settings": "s"}
                },
                "headers": {"x-tenant": "t"}
            }),
        )
        .expect("qualifying config provider");

        assert_eq!(provider.id, "mockprov");
        assert_eq!(provider.base_url, "http://127.0.0.1:9/v1");
        assert_eq!(provider.api_key.as_deref(), Some("secret"));
        assert_eq!(provider.headers.get("x-tenant").map(String::as_str), Some("t"));
        assert_eq!(provider.headers.get("x-settings").map(String::as_str), Some("s"));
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
    fn from_config_qualifies_compatible_packages_and_anthropic_transport() {
        // No package + baseURL: generic chat-completions dispatch.
        let bare =
            ConfigProvider::from_config("bare", &json!({"settings": {"baseURL": "http://127.0.0.1:9/v1"}})).expect("bare config provider");
        assert_eq!(bare.transport, Transport::ChatCompletions);

        // OpenAI-compatible packages keep chat completions.
        let compatible = ConfigProvider::from_config(
            "compatible",
            &json!({"package": "aisdk:@ai-sdk/openai-compatible", "settings": {"baseURL": "http://127.0.0.1:9/v1"}}),
        )
        .expect("compatible config provider");
        assert_eq!(compatible.transport, Transport::ChatCompletions);

        // Anthropic packages select the Messages transport, native or legacy.
        let anthropic = ConfigProvider::from_config(
            "anthropic",
            &json!({"package": "@opencode/ai/providers/anthropic", "settings": {"baseURL": "http://127.0.0.1:9/v1"}}),
        )
        .expect("anthropic config provider");
        assert_eq!(anthropic.transport, Transport::AnthropicMessages);
        let legacy = ConfigProvider::from_config(
            "legacy-anthropic",
            &json!({"npm": "@ai-sdk/anthropic", "api": "http://127.0.0.1:9/v1"}),
        )
        .expect("legacy anthropic config provider");
        assert_eq!(legacy.transport, Transport::AnthropicMessages);

        // Google generative-ai selects Gemini streaming and defaults its
        // base URL; google-vertex stays unclaimed (publisher paths + ADC).
        let google = ConfigProvider::from_config("google", &json!({"package": "aisdk:@ai-sdk/google", "settings": {"apiKey": "g"}}))
            .expect("google config provider");
        assert_eq!(google.transport, Transport::GoogleGenerateContent);
        assert_eq!(google.base_url, GOOGLE_DEFAULT_BASE_URL);
        assert!(
            ConfigProvider::from_config(
                "vertex",
                &json!({"package": "aisdk:@ai-sdk/google-vertex", "settings": {"baseURL": "http://127.0.0.1:9/v1"}})
            )
            .is_none()
        );

        // Azure keeps chat completions but uses api-key + api-version.
        let azure = ConfigProvider::from_config(
            "azure",
            &json!({"package": "aisdk:@ai-sdk/azure", "settings": {"baseURL": "http://127.0.0.1:9/openai"}}),
        )
        .expect("azure config provider");
        assert_eq!(azure.transport, Transport::AzureChatCompletions);
        assert_eq!(azure.api_version.as_deref(), Some(AZURE_DEFAULT_API_VERSION));
        let legacy_azure = ConfigProvider::from_config(
            "azure",
            &json!({
                "package": "aisdk:@ai-sdk/openai-compatible",
                "settings": {"baseURL": "https://res.openai.azure.com/openai"}
            }),
        )
        .expect("legacy azure config provider");
        assert_eq!(legacy_azure.transport, Transport::AzureChatCompletions);

        // Bedrock needs SigV4 + binary event-stream transport, so it is not
        // claimed.
        assert!(
            ConfigProvider::from_config(
                "bedrock",
                &json!({"package": "aisdk:@ai-sdk/amazon-bedrock", "settings": {"baseURL": "http://127.0.0.1:9/v1"}})
            )
            .is_none()
        );

        // A qualifying package without baseURL cannot dispatch.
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
                "anthropic": {"package": "aisdk:@ai-sdk/anthropic", "settings": {"baseURL": "http://anthropic.test/v1"}}
            },
            "provider": {
                "two": {"api": "http://two.test/v1", "options": {"apiKey": "k"}},
                "one": {"settings": {"baseURL": "http://one-again.test/v1"}}
            }
        }));
        assert_eq!(providers.len(), 3);
        assert_eq!(providers[0].id, "anthropic");
        assert_eq!(providers[1].id, "one");
        assert_eq!(providers[1].base_url, "http://one-again.test/v1");
        assert_eq!(providers[2].id, "two");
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

    #[tokio::test]
    async fn discover_config_models_reads_models_endpoint_with_bearer() {
        let server = spawn_fake_server(
            200,
            "OK",
            "application/json",
            json!({"data": [
                {"id": "alpha", "object": "model"},
                {"id": "beta", "name": "Beta Model"},
                {"name": "no-id"}
            ]})
            .to_string(),
        );
        let cfg = json!({
            "providers": {
                "mockprov": {
                    "package": "aisdk:@ai-sdk/openai-compatible",
                    "settings": {"baseURL": server.base_url.clone(), "apiKey": "secret"}
                }
            }
        });

        let discovered = discover_config_models(&cfg, &reqwest::Client::new()).await;
        let ids: Vec<&str> = discovered.iter().map(|model| model.id.as_str()).collect();
        assert_eq!(ids, ["alpha", "beta"]);

        let beta = &discovered[1];
        assert_eq!(beta.model_id, "beta");
        assert_eq!(beta.provider_id, "mockprov");
        assert_eq!(beta.model_type, "chat");
        assert_eq!(beta.name, "Beta Model");
        assert!(beta.cost.is_none());
        assert_eq!(*beta.capabilities, json!({"tools": true, "input": ["text"], "output": ["text"]}));

        let captured = server.captured();
        assert!(captured.starts_with("GET /v1/models"), "request: {captured}");
        assert_eq!(server.captured_header("Authorization").as_deref(), Some("Bearer secret"));
    }

    #[tokio::test]
    async fn discover_config_models_reads_google_models_with_api_key() {
        let server = spawn_fake_server(
            200,
            "OK",
            "application/json",
            json!({"models": [
                {"name": "models/gemini-2.5-flash", "displayName": "Gemini 2.5 Flash"},
                {"name": "models/gemini-3"}
            ]})
            .to_string(),
        );
        let cfg = json!({
            "providers": {
                "google": {
                    "package": "aisdk:@ai-sdk/google",
                    "settings": {"baseURL": server.base_url.clone(), "apiKey": "google-key"}
                }
            }
        });

        let discovered = discover_config_models(&cfg, &reqwest::Client::new()).await;
        let ids: Vec<&str> = discovered.iter().map(|model| model.id.as_str()).collect();
        assert_eq!(ids, ["gemini-2.5-flash", "gemini-3"]);
        assert_eq!(discovered[0].name, "Gemini 2.5 Flash");
        assert_eq!(discovered[1].name, "gemini-3");

        let captured = server.captured();
        assert!(captured.starts_with("GET /v1/models"), "request: {captured}");
        assert_eq!(server.captured_header("x-goog-api-key").as_deref(), Some("google-key"));
        assert_eq!(server.captured_header("Authorization"), None);
    }

    #[tokio::test]
    async fn refresh_config_models_merges_discovered_models_into_registry() {
        let server = spawn_fake_server(
            200,
            "OK",
            "application/json",
            json!({"data": [{"id": "alpha"}, {"id": "declared"}]}).to_string(),
        );
        let cfg = json!({
            "providers": {
                "mockprov": {
                    "package": "aisdk:@ai-sdk/openai-compatible",
                    "settings": {"baseURL": server.base_url.clone()},
                    "models": {"declared": {"name": "Declared"}}
                }
            }
        });
        let mut registry = super::super::build_registry();
        registry.merge_config(&cfg);

        let discovered = refresh_config_models(&registry, &cfg).await;
        assert_eq!(discovered.len(), 1, "explicit config models win over discovered duplicates");
        assert_eq!(discovered[0].id, "alpha");
        assert!(registry.model("mockprov", "alpha").is_some());
        assert_eq!(
            registry.model("mockprov", "declared").map(|model| model.name).as_deref(),
            Some("Declared")
        );
    }

    #[tokio::test]
    async fn discover_config_models_skips_fetch_models_false_and_missing_base_url() {
        let server = spawn_fake_server(200, "OK", "application/json", json!({"data": [{"id": "nope"}]}).to_string());
        let cfg = json!({
            "providers": {
                "disabled": {
                    "package": "aisdk:@ai-sdk/openai-compatible",
                    "settings": {"baseURL": server.base_url.clone(), "apiKey": "secret", "fetchModels": false}
                },
                "nobase": {
                    "package": "aisdk:@ai-sdk/openai-compatible",
                    "settings": {"apiKey": "secret"}
                }
            }
        });

        let discovered = discover_config_models(&cfg, &reqwest::Client::new()).await;
        assert!(discovered.is_empty());
        assert!(server.captured().is_empty(), "disabled provider must not be queried");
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
            "max_tokens": 64,
            "timeout": 5000,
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
        assert_eq!(body["max_tokens"], json!(64));
        for dropped in ["baseURL", "apiKey", "headers", "tools", "timeout"] {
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
    fn build_google_body_hoists_system_maps_tools_and_generation_config() {
        let model = test_model(json!({
            "baseURL": "http://evil.test/v1",
            "apiKey": "secret",
            "headers": {"x": "y"},
            "timeout": 5000,
            "temperature": 0.4,
            "max_tokens": 256,
            "thinkingConfig": {"thinkingBudget": 128}
        }));
        let assistant = ChatMessage {
            role: "assistant".into(),
            content: Some(json!(null)),
            tool_calls: Some(json!([{
                "id": "call_1",
                "type": "function",
                "function": {"name": "lookup", "arguments": "{\"q\":\"x\"}"}
            }])),
            tool_call_id: None,
            name: None,
        };
        let tool_result = ChatMessage {
            role: "tool".into(),
            content: Some(json!("found")),
            tool_calls: None,
            tool_call_id: Some("call_1".into()),
            name: None,
        };
        let tool = ToolDef {
            name: "lookup".into(),
            description: "Look things up".into(),
            parameters: json!({"type": "object"}),
        };
        let messages = [
            ChatMessage::text("system", "be terse"),
            ChatMessage::text("user", "hello"),
            assistant,
            tool_result,
        ];
        let body = build_google_body(&model, &messages, &[tool]).expect("google body");

        assert_eq!(body["systemInstruction"], json!({"parts": [{"text": "be terse"}]}));
        assert_eq!(
            body["contents"],
            json!([
                {"role": "user", "parts": [{"text": "hello"}]},
                {
                    "role": "model",
                    "parts": [{"functionCall": {"id": "call_1", "name": "lookup", "args": {"q": "x"}}}]
                },
                {
                    "role": "user",
                    "parts": [{
                        "functionResponse": {
                            "id": "call_1",
                            "name": "lookup",
                            "response": {"name": "lookup", "content": "found"}
                        }
                    }]
                }
            ])
        );
        assert_eq!(
            body["generationConfig"],
            json!({
                "temperature": 0.4,
                "maxOutputTokens": 256,
                "thinkingConfig": {"thinkingBudget": 128}
            })
        );
        assert_eq!(
            body["tools"],
            json!([{
                "functionDeclarations": [{
                    "name": "lookup",
                    "description": "Look things up",
                    "parametersJsonSchema": {"type": "object"}
                }]
            }])
        );
        assert!(body.get("stream").is_none());
        for dropped in ["baseURL", "apiKey", "headers", "timeout", "max_tokens"] {
            assert!(body.get(dropped).is_none(), "{dropped} leaked into the body");
        }
    }

    #[test]
    fn build_anthropic_body_hoists_system_and_maps_messages_tools() {
        let model = test_model(json!({
            "baseURL": "http://evil.test/v1",
            "apiKey": "secret",
            "max_tokens": 128,
            "temperature": 0.3,
            "model": "evil/model",
            "stream": false,
            "stream_options": {"include_usage": true}
        }));
        let messages = [ChatMessage::text("system", "be terse"), ChatMessage::text("user", "hello")];
        let tool = ToolDef {
            name: "get_weather".into(),
            description: "Get the weather".into(),
            parameters: json!({"type": "object"}),
        };
        let body = build_anthropic_body(&model, &messages, &[tool]).expect("anthropic body");

        assert_eq!(body["model"], json!("mock-1"));
        assert_eq!(body["max_tokens"], json!(128));
        assert_eq!(body["stream"], json!(true));
        assert_eq!(body["system"], json!("be terse"));
        assert_eq!(
            body["messages"],
            json!([{"role": "user", "content": [{"type": "text", "text": "hello"}]}])
        );
        assert_eq!(
            body["tools"],
            json!([{
                "name": "get_weather",
                "description": "Get the weather",
                "input_schema": {"type": "object"}
            }])
        );
        assert_eq!(body["temperature"], json!(0.3));
        for dropped in ["baseURL", "apiKey", "stream_options"] {
            assert!(body.get(dropped).is_none(), "{dropped} leaked into the body");
        }
    }

    #[test]
    fn build_anthropic_body_defaults_max_tokens_and_maps_tool_round_trips() {
        let mut model = test_model(json!({}));
        model.limit = Some(json!({"output": 2048}).into());
        let assistant = ChatMessage {
            role: "assistant".into(),
            content: Some(json!(null)),
            tool_calls: Some(json!([{
                "id": "call_1",
                "type": "function",
                "function": {"name": "lookup", "arguments": "{\"q\":\"x\"}"}
            }])),
            tool_call_id: None,
            name: None,
        };
        let tool_result = ChatMessage {
            role: "tool".into(),
            content: Some(json!("found")),
            tool_calls: None,
            tool_call_id: Some("call_1".into()),
            name: None,
        };
        let body = build_anthropic_body(&model, &[assistant, tool_result], &[]).expect("anthropic body");

        assert_eq!(body["max_tokens"], json!(2048));
        assert!(body.get("tools").is_none());
        assert_eq!(
            body["messages"],
            json!([
                {
                    "role": "assistant",
                    "content": [{"type": "tool_use", "id": "call_1", "name": "lookup", "input": {"q": "x"}}]
                },
                {
                    "role": "user",
                    "content": [{"type": "tool_result", "tool_use_id": "call_1", "content": "found"}]
                }
            ])
        );

        // The Messages API requires max_tokens even with no settings/limit.
        let plain = build_anthropic_body(&test_model(json!({})), &[ChatMessage::text("user", "hi")], &[]).expect("plain body");
        assert_eq!(plain["max_tokens"], json!(4096));
        assert!(plain.get("system").is_none());
    }

    #[test]
    fn anthropic_non_stream_events_maps_text_usage_and_stop_reason() {
        let events = anthropic_non_stream_events(
            &json!({
                "content": [
                    {"type": "text", "text": "Hello"},
                    {"type": "tool_use", "id": "call_1", "name": "lookup", "input": {"q": "x"}}
                ],
                "usage": {"input_tokens": 3, "output_tokens": 2},
                "stop_reason": "end_turn"
            })
            .to_string(),
        );
        let events: Vec<_> = events.into_iter().map(|event| event.expect("event")).collect();
        assert!(matches!(&events[0], StreamEvent::Usage(usage) if usage["input_tokens"] == json!(3)));
        assert!(matches!(&events[1], StreamEvent::TextDelta(text) if text == "Hello"));
        assert!(matches!(
            &events[2],
            StreamEvent::ToolCallDelta { index: 1, id: Some(id), name: Some(name), args_delta }
                if id == "call_1" && name == "lookup" && args_delta == "{\"q\":\"x\"}"
        ));
        assert!(matches!(&events[3], StreamEvent::Done { finish_reason: Some(reason) } if reason == "stop"));

        assert!(anthropic_non_stream_events("nope").is_empty());
        let error = anthropic_non_stream_events(&json!({"error": {"type": "overloaded_error"}}).to_string());
        assert!(error.len() == 1 && error[0].is_err());
    }

    #[test]
    fn anthropic_messages_url_handles_base_with_and_without_v1() {
        assert_eq!(
            anthropic_messages_url("https://api.anthropic.com"),
            "https://api.anthropic.com/v1/messages"
        );
        assert_eq!(
            anthropic_messages_url("https://api.anthropic.com/v1/"),
            "https://api.anthropic.com/v1/messages"
        );
        assert_eq!(
            anthropic_messages_url("http://127.0.0.1:9/proxy"),
            "http://127.0.0.1:9/proxy/v1/messages"
        );
    }

    #[test]
    fn google_and_azure_urls_keep_queries_and_pin_paths() {
        assert_eq!(
            google_stream_url("https://generativelanguage.googleapis.com/v1beta", "gemini-2.5-flash"),
            "https://generativelanguage.googleapis.com/v1beta/models/gemini-2.5-flash:streamGenerateContent?alt=sse"
        );
        assert_eq!(
            google_stream_url("http://127.0.0.1:9/proxy?key=k", "models/gemini-3"),
            "http://127.0.0.1:9/proxy/models/gemini-3:streamGenerateContent?key=k&alt=sse"
        );

        assert_eq!(
            azure_chat_url("https://res.openai.azure.com/openai", "2024-10-21"),
            "https://res.openai.azure.com/openai/v1/chat/completions?api-version=2024-10-21"
        );
        assert_eq!(
            azure_chat_url("https://res.openai.azure.com/openai/v1/", "v1"),
            "https://res.openai.azure.com/openai/v1/chat/completions?api-version=v1"
        );
        assert_eq!(
            azure_chat_url("https://proxy.test/openai/v1?api-version=custom", "ignored"),
            "https://proxy.test/openai/v1/chat/completions?api-version=custom"
        );
    }

    #[test]
    fn parse_google_sse_text_maps_text_reasoning_tool_calls_usage_and_finish() {
        let text = [
            r#"data: {"candidates":[{"content":{"parts":[{"text":"why","thought":true}]}}]}"#,
            r#"data: {"candidates":[{"content":{"parts":[{"text":"Hello"},{"functionCall":{"id":"call_1","name":"lookup","args":{"q":"x"}}}]},"finishReason":"STOP"}],"usageMetadata":{"promptTokenCount":3}}"#,
            "",
        ]
        .join("\n");
        let events: Vec<_> = parse_google_sse_text(&text)
            .into_iter()
            .map(|event| event.expect("google event"))
            .collect();
        assert!(matches!(&events[0], StreamEvent::ReasoningDelta(text) if text == "why"));
        assert!(matches!(&events[1], StreamEvent::Usage(usage) if usage["promptTokenCount"] == json!(3)));
        assert!(matches!(&events[2], StreamEvent::TextDelta(text) if text == "Hello"));
        assert!(matches!(
            &events[3],
            StreamEvent::ToolCallDelta { index: 0, id: Some(id), name: Some(name), args_delta }
                if id == "call_1" && name == "lookup" && args_delta == "{\"q\":\"x\"}"
        ));
        assert!(matches!(&events[4], StreamEvent::Done { finish_reason: Some(reason) } if reason == "tool_calls"));

        let blocked = google_non_stream_events(
            &json!({
                "promptFeedback": {"blockReason": "SAFETY"}
            })
            .to_string(),
        );
        let blocked: Vec<_> = blocked.into_iter().map(|event| event.expect("blocked event")).collect();
        assert!(matches!(&blocked[0], StreamEvent::Done { finish_reason: Some(reason) } if reason == "content_filter"));

        let error = google_non_stream_events(&json!({"error": {"message": "boom"}}).to_string());
        assert!(error.len() == 1 && error[0].is_err());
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
        requests: Arc<Mutex<Vec<String>>>,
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

        fn request_count(&self) -> usize {
            self.requests.lock().expect("requests lock").len()
        }
    }

    fn spawn_fake_server(status: u16, reason: &str, content_type: &str, body: String) -> FakeServer {
        spawn_fake_server_sequence(vec![(status, reason.to_owned(), content_type.to_owned(), Vec::new(), body)])
    }

    /// One fake response: status, reason, content type, extra headers, body.
    type FakeResponse = (u16, String, String, Vec<(String, String)>, String);

    /// Fake server answering consecutive connections with `responses`, so a
    /// retry test can return 429 first and 200 on the retried request.
    fn spawn_fake_server_sequence(responses: Vec<FakeResponse>) -> FakeServer {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("bind fake server");
        let port = listener.local_addr().expect("fake server addr").port();
        let captured_request = Arc::new(Mutex::new(String::new()));
        let captured_for_thread = Arc::clone(&captured_request);
        let requests = Arc::new(Mutex::new(Vec::new()));
        let requests_for_thread = Arc::clone(&requests);
        std::thread::spawn(move || {
            for (status, reason, content_type, extra_headers, body) in responses {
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
                let request = String::from_utf8_lossy(&request).into_owned();
                if let Ok(mut slot) = captured_for_thread.lock() {
                    if slot.is_empty() {
                        *slot = request.clone();
                    }
                }
                if let Ok(mut slot) = requests_for_thread.lock() {
                    slot.push(request);
                }
                let mut response = format!(
                    "HTTP/1.1 {status} {reason}\r\nContent-Type: {content_type}\r\nContent-Length: {}\r\nConnection: close\r\n",
                    body.len()
                );
                for (name, value) in extra_headers {
                    response.push_str(&format!("{name}: {value}\r\n"));
                }
                response.push_str("\r\n");
                response.push_str(&body);
                let _ = stream.write_all(response.as_bytes());
                let _ = stream.flush();
            }
        });
        FakeServer {
            base_url: format!("http://127.0.0.1:{port}/v1"),
            captured_request,
            requests,
        }
    }

    /// Fake server that reads the request, waits `delay`, then answers once.
    /// Used to exercise `settings.timeout` without a real slow upstream.
    fn spawn_delayed_fake_server(delay: Duration, body: String) -> FakeServer {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("bind fake server");
        let port = listener.local_addr().expect("fake server addr").port();
        let captured_request = Arc::new(Mutex::new(String::new()));
        let requests = Arc::new(Mutex::new(Vec::new()));
        let captured_for_thread = Arc::clone(&captured_request);
        let requests_for_thread = Arc::clone(&requests);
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
            let request = String::from_utf8_lossy(&request).into_owned();
            if let Ok(mut slot) = captured_for_thread.lock() {
                *slot = request.clone();
            }
            if let Ok(mut slot) = requests_for_thread.lock() {
                slot.push(request);
            }
            std::thread::sleep(delay);
            let response = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            );
            let _ = stream.write_all(response.as_bytes());
            let _ = stream.flush();
        });
        FakeServer {
            base_url: format!("http://127.0.0.1:{port}/v1"),
            captured_request,
            requests,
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

    fn google_sse_body() -> String {
        [
            r#"data: {"candidates":[{"content":{"role":"model","parts":[{"text":"Hel"}]}}],"usageMetadata":{"promptTokenCount":3}}"#,
            "",
            r#"data: {"candidates":[{"content":{"role":"model","parts":[{"text":"lo"},{"functionCall":{"id":"call_1","name":"lookup","args":{"q":"x"}}}]},"finishReason":"STOP"}],"usageMetadata":{"candidatesTokenCount":2}}"#,
            "",
        ]
        .join("\n")
    }

    fn anthropic_sse_body() -> String {
        [
            "event: message_start",
            r#"data: {"type":"message_start","message":{"id":"msg_1","role":"assistant","content":[],"model":"mock-1","usage":{"input_tokens":3,"output_tokens":1}}}"#,
            "",
            "event: content_block_start",
            r#"data: {"type":"content_block_start","index":0,"content_block":{"type":"text","text":""}}"#,
            "",
            "event: content_block_delta",
            r#"data: {"type":"content_block_delta","index":0,"delta":{"type":"text_delta","text":"Hel"}}"#,
            "",
            "event: content_block_delta",
            r#"data: {"type":"content_block_delta","index":0,"delta":{"type":"text_delta","text":"lo"}}"#,
            "",
            "event: content_block_stop",
            r#"data: {"type":"content_block_stop","index":0}"#,
            "",
            "event: message_delta",
            r#"data: {"type":"message_delta","delta":{"stop_reason":"end_turn"},"usage":{"output_tokens":2}}"#,
            "",
            "event: message_stop",
            r#"data: {"type":"message_stop"}"#,
            "",
        ]
        .join("\n")
    }

    async fn collect_results(stream: BoxStream) -> Vec<anyhow::Result<StreamEvent>> {
        use futures_util::StreamExt;
        let mut stream = stream;
        let mut events = Vec::new();
        while let Some(event) = stream.next().await {
            events.push(event);
        }
        events
    }

    async fn collect(stream: BoxStream) -> Vec<StreamEvent> {
        collect_results(stream)
            .await
            .into_iter()
            .map(|event| event.expect("stream event"))
            .collect()
    }

    /// Tool calls stitched by index as `(index, id, name, args)`, mirroring
    /// the session engine's `merge_tool_call_delta` (cumulative id/name
    /// wins, genuine fragments append, argument fragments concatenate) so
    /// assertions check the assembled end state now that fragments stream
    /// through incrementally. Raw fragment counts are asserted separately
    /// where emission timing matters.
    fn assembled_tool_calls(events: &[StreamEvent]) -> Vec<(usize, Option<String>, Option<String>, String)> {
        fn merge_field(slot: &mut Option<String>, incoming: &Option<String>) {
            let Some(incoming) = incoming.as_ref().filter(|value| !value.is_empty()) else {
                return;
            };
            match slot {
                None => *slot = Some(incoming.clone()),
                Some(current) if incoming.starts_with(current.as_str()) => *current = incoming.clone(),
                Some(current) if current.ends_with(incoming.as_str()) => {}
                Some(current) => current.push_str(incoming),
            }
        }
        let mut by_index: BTreeMap<usize, (Option<String>, Option<String>, String)> = BTreeMap::new();
        for event in events {
            let StreamEvent::ToolCallDelta {
                index,
                id,
                name,
                args_delta,
            } = event
            else {
                continue;
            };
            let entry = by_index.entry(*index).or_default();
            merge_field(&mut entry.0, id);
            merge_field(&mut entry.1, name);
            entry.2.push_str(args_delta);
        }
        by_index
            .into_iter()
            .map(|(index, (id, name, args))| (index, id, name, args))
            .collect()
    }

    /// Raw (unstitched) [`StreamEvent::ToolCallDelta`] fragments in stream order.
    fn raw_tool_call_fragments(events: &[StreamEvent]) -> Vec<&StreamEvent> {
        events
            .iter()
            .filter(|event| matches!(event, StreamEvent::ToolCallDelta { .. }))
            .collect()
    }

    fn has_finish_reason(events: &[StreamEvent], reason: &str) -> bool {
        events.iter().any(|event| {
            matches!(
                event,
                StreamEvent::Done {
                    finish_reason: Some(actual)
                } if actual == reason
            )
        })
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
    async fn stream_chat_anthropic_posts_messages_with_x_api_key_and_parses_sse() {
        let server = spawn_fake_server(200, "OK", "text/event-stream", anthropic_sse_body());
        let provider = ConfigProvider::new(
            "mockprov",
            server.base_url.clone(),
            Some("secret".into()),
            BTreeMap::from([("x-tenant".into(), "t".into())]),
        )
        .with_transport(Transport::AnthropicMessages);
        let model = test_model(json!({}));
        let messages = [ChatMessage::text("system", "be terse"), ChatMessage::text("user", "hello")];

        let stream = tokio::time::timeout(
            Duration::from_secs(2),
            provider.stream_chat(&model, &messages, &[], "session-1", &[]),
        )
        .await
        .expect("stream_chat timed out")
        .expect("stream_chat succeeds");
        let events = collect(stream).await;

        let text: String = events
            .iter()
            .filter_map(|event| match event {
                StreamEvent::TextDelta(text) => Some(text.as_str()),
                _ => None,
            })
            .collect();
        assert_eq!(text, "Hello");
        assert!(
            events
                .iter()
                .any(|event| matches!(event, StreamEvent::Usage(usage) if usage["input_tokens"] == json!(3)))
        );
        assert!(
            events
                .iter()
                .any(|event| matches!(event, StreamEvent::Usage(usage) if usage["output_tokens"] == json!(2)))
        );
        assert!(events.iter().any(|event| matches!(
            event,
            StreamEvent::Done {
                finish_reason: Some(reason)
            } if reason == "stop"
        )));

        let captured = server.captured();
        assert!(captured.starts_with("POST /v1/messages"), "request: {captured}");
        assert_eq!(server.captured_header("x-api-key").as_deref(), Some("secret"));
        assert_eq!(server.captured_header("anthropic-version").as_deref(), Some("2023-06-01"));
        assert_eq!(server.captured_header("Authorization"), None);
        assert_eq!(server.captured_header("x-tenant").as_deref(), Some("t"));
        assert_eq!(server.captured_header("x-opencode-session").as_deref(), Some("session-1"));
        let body = server.captured_body();
        assert_eq!(body["model"], json!("mock-1"));
        assert_eq!(body["max_tokens"], json!(4096));
        assert_eq!(body["stream"], json!(true));
        assert_eq!(body["system"], json!("be terse"));
        assert_eq!(
            body["messages"],
            json!([{"role": "user", "content": [{"type": "text", "text": "hello"}]}])
        );
        assert!(body.get("stream_options").is_none());
    }

    #[tokio::test]
    async fn stream_chat_anthropic_assembles_tool_use_input_json_deltas() {
        let body = [
            "event: message_start",
            r#"data: {"type":"message_start","message":{"id":"msg_1","role":"assistant","content":[],"model":"mock-1","usage":{"input_tokens":3,"output_tokens":1}}}"#,
            "",
            "event: content_block_start",
            r#"data: {"type":"content_block_start","index":0,"content_block":{"type":"tool_use","id":"toolu_1","name":"lookup","input":{}}}"#,
            "",
            "event: content_block_delta",
            r#"data: {"type":"content_block_delta","index":0,"delta":{"type":"input_json_delta","partial_json":"{\"q\":"}}"#,
            "",
            "event: content_block_delta",
            r#"data: {"type":"content_block_delta","index":0,"delta":{"type":"input_json_delta","partial_json":""}}"#,
            "",
            "event: content_block_delta",
            r#"data: {"type":"content_block_delta","index":0,"delta":{"type":"input_json_delta","partial_json":"\"x\"}"}}"#,
            "",
            "event: content_block_stop",
            r#"data: {"type":"content_block_stop","index":0}"#,
            "",
            "event: message_delta",
            r#"data: {"type":"message_delta","delta":{"stop_reason":"tool_use"},"usage":{"output_tokens":2}}"#,
            "",
            "event: message_stop",
            r#"data: {"type":"message_stop"}"#,
            "",
        ]
        .join("\n");
        let server = spawn_fake_server(200, "OK", "text/event-stream", body);
        let provider = ConfigProvider::new("mockprov", server.base_url.clone(), None, BTreeMap::new())
            .with_transport(Transport::AnthropicMessages)
            .with_retry_policy(no_retry());
        let model = test_model(json!({}));
        let messages = [ChatMessage::text("user", "look it up")];

        let stream = provider
            .stream_chat(&model, &messages, &[], "session-1", &[])
            .await
            .expect("stream_chat succeeds");
        let events = collect(stream).await;

        let calls = assembled_tool_calls(&events);
        assert_eq!(
            raw_tool_call_fragments(&events).len(),
            3,
            "content_block_start + non-empty input_json_deltas stream through: {events:?}"
        );
        assert_eq!(
            calls.len(),
            1,
            "content_block_start + input_json_delta stitch to one call: {events:?}"
        );
        assert_eq!(calls[0].0, 0);
        assert_eq!(calls[0].1.as_deref(), Some("toolu_1"));
        assert_eq!(calls[0].2.as_deref(), Some("lookup"));
        assert_eq!(
            serde_json::from_str::<Value>(&calls[0].3).expect("anthropic arguments"),
            json!({"q": "x"})
        );
        assert!(has_finish_reason(&events, "tool_calls"), "tool_use finish reason: {events:?}");
    }

    #[tokio::test]
    async fn stream_chat_anthropic_non_stream_tool_use_assembles_input() {
        let body = json!({
            "content": [
                {"type": "text", "text": "calling"},
                {"type": "tool_use", "id": "toolu_1", "name": "lookup", "input": {"q": "x"}}
            ],
            "usage": {"input_tokens": 3, "output_tokens": 2},
            "stop_reason": "tool_use"
        })
        .to_string();
        let server = spawn_fake_server(200, "OK", "application/json", body);
        let provider = ConfigProvider::new("mockprov", server.base_url.clone(), None, BTreeMap::new())
            .with_transport(Transport::AnthropicMessages)
            .with_retry_policy(no_retry());
        let model = test_model(json!({}));
        let messages = [ChatMessage::text("user", "look it up")];

        let stream = provider
            .stream_chat(&model, &messages, &[], "session-1", &[])
            .await
            .expect("stream_chat succeeds");
        let events = collect(stream).await;

        assert!(
            events
                .iter()
                .any(|event| matches!(event, StreamEvent::TextDelta(text) if text == "calling"))
        );
        let calls = assembled_tool_calls(&events);
        assert_eq!(calls.len(), 1, "non-stream tool_use parsed: {events:?}");
        assert_eq!(calls[0].0, 1);
        assert_eq!(calls[0].1.as_deref(), Some("toolu_1"));
        assert_eq!(calls[0].2.as_deref(), Some("lookup"));
        assert_eq!(
            serde_json::from_str::<Value>(&calls[0].3).expect("anthropic input"),
            json!({"q": "x"})
        );
        assert!(has_finish_reason(&events, "tool_calls"), "tool_use finish reason: {events:?}");
    }

    #[tokio::test]
    async fn stream_chat_anthropic_maps_error_status() {
        let server = spawn_fake_server(
            500,
            "Internal Server Error",
            "application/json",
            r#"{"type":"error","error":{"type":"overloaded_error","message":"boom"}}"#.into(),
        );
        let provider = ConfigProvider::new("mockprov", server.base_url.clone(), Some("secret".into()), BTreeMap::new())
            .with_transport(Transport::AnthropicMessages)
            .with_retry_policy(no_retry());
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
    async fn stream_chat_assembles_tool_arguments_split_across_three_chunks() {
        let body = [
            r#"data: {"choices":[{"index":0,"delta":{"role":"assistant","content":null,"tool_calls":[{"index":0,"id":"call_1","type":"function","function":{"name":"get_weather","arguments":""}}]},"finish_reason":null}]}"#,
            "",
            r#"data: {"choices":[{"index":0,"delta":{"tool_calls":[{"index":0,"function":{"arguments":"{\"city\":"}}]}}]}"#,
            "",
            r#"data: {"choices":[{"index":0,"delta":{"tool_calls":[{"index":0,"function":{"arguments":"\"San "}}]}}]}"#,
            "",
            r#"data: {"choices":[{"index":0,"delta":{"tool_calls":[{"index":0,"function":{"arguments":"Francisco\"}"}}]},"finish_reason":"tool_calls"}]}"#,
            "",
            r#"data: {"choices":[],"usage":{"prompt_tokens":4,"completion_tokens":3}}"#,
            "",
            "data: [DONE]",
            "",
        ]
        .join("\n");
        let server = spawn_fake_server(200, "OK", "text/event-stream", body);
        let provider = ConfigProvider::new("mockprov", server.base_url.clone(), None, BTreeMap::new()).with_retry_policy(no_retry());
        let model = test_model(json!({}));
        let messages = [ChatMessage::text("user", "weather?")];

        let stream = provider
            .stream_chat(&model, &messages, &[], "session-1", &[])
            .await
            .expect("stream_chat succeeds");
        let events = collect(stream).await;

        let calls = assembled_tool_calls(&events);
        assert_eq!(
            raw_tool_call_fragments(&events).len(),
            4,
            "each wire fragment streams through as it arrives: {events:?}"
        );
        assert_eq!(calls.len(), 1, "fragments stitch to one assembled call downstream: {events:?}");
        assert_eq!(calls[0].0, 0);
        assert_eq!(calls[0].1.as_deref(), Some("call_1"));
        assert_eq!(calls[0].2.as_deref(), Some("get_weather"));
        assert_eq!(
            serde_json::from_str::<Value>(&calls[0].3).expect("assembled arguments are JSON"),
            json!({"city": "San Francisco"})
        );
        assert!(has_finish_reason(&events, "tool_calls"), "finish_reason preserved: {events:?}");

        let call_position = events
            .iter()
            .position(|event| matches!(event, StreamEvent::ToolCallDelta { .. }))
            .expect("tool call event");
        let done_position = events
            .iter()
            .position(|event| matches!(event, StreamEvent::Done { finish_reason: Some(reason) } if reason == "tool_calls"))
            .expect("done event");
        assert!(call_position < done_position, "assembled call precedes Done: {events:?}");
    }

    #[tokio::test]
    async fn stream_chat_assembles_two_parallel_tool_calls_by_index_order() {
        let body = [
            r#"data: {"choices":[{"index":0,"delta":{"role":"assistant","tool_calls":[{"index":0,"id":"call_a","type":"function","function":{"name":"lookup","arguments":""}},{"index":1,"id":"call_b","type":"function","function":{"name":"fetch","arguments":""}}]}}]}"#,
            "",
            r#"data: {"choices":[{"index":0,"delta":{"tool_calls":[{"index":1,"function":{"arguments":"{\"url\":"}},{"index":0,"function":{"arguments":"{\"q\":"}}]}}]}"#,
            "",
            r#"data: {"choices":[{"index":0,"delta":{"tool_calls":[{"index":0,"function":{"arguments":"\"one\"}"}},{"index":1,"function":{"arguments":"\"https://example.test\"}"}}]},"finish_reason":"tool_calls"}]}"#,
            "",
            "data: [DONE]",
            "",
        ]
        .join("\n");
        let server = spawn_fake_server(200, "OK", "text/event-stream", body);
        let provider = ConfigProvider::new("mockprov", server.base_url.clone(), None, BTreeMap::new()).with_retry_policy(no_retry());
        let model = test_model(json!({}));
        let messages = [ChatMessage::text("user", "two calls")];

        let stream = provider
            .stream_chat(&model, &messages, &[], "session-1", &[])
            .await
            .expect("stream_chat succeeds");
        let events = collect(stream).await;

        let calls = assembled_tool_calls(&events);
        assert_eq!(
            raw_tool_call_fragments(&events).len(),
            6,
            "interleaved parallel fragments stream through unstitched: {events:?}"
        );
        assert_eq!(calls.len(), 2, "fragments stitch to one call per parallel index: {events:?}");
        assert_eq!(calls[0].0, 0);
        assert_eq!(calls[0].1.as_deref(), Some("call_a"));
        assert_eq!(calls[0].2.as_deref(), Some("lookup"));
        assert_eq!(
            serde_json::from_str::<Value>(&calls[0].3).expect("first arguments"),
            json!({"q": "one"})
        );
        assert_eq!(calls[1].0, 1);
        assert_eq!(calls[1].1.as_deref(), Some("call_b"));
        assert_eq!(calls[1].2.as_deref(), Some("fetch"));
        assert_eq!(
            serde_json::from_str::<Value>(&calls[1].3).expect("second arguments"),
            json!({"url": "https://example.test"})
        );
        assert!(has_finish_reason(&events, "tool_calls"), "finish_reason preserved: {events:?}");
    }

    #[tokio::test]
    async fn stream_chat_non_stream_fallback_assembles_message_tool_calls() {
        let body = json!({
            "choices": [{
                "index": 0,
                "message": {
                    "role": "assistant",
                    "content": null,
                    "tool_calls": [
                        {"id": "call_1", "type": "function", "function": {"name": "lookup", "arguments": "{\"q\":\"x\"}"}},
                        {"id": "call_2", "type": "function", "function": {"name": "fetch", "arguments": {"url": "https://example.test"}}}
                    ]
                },
                "finish_reason": "tool_calls"
            }],
            "usage": {"prompt_tokens": 2, "completion_tokens": 3}
        })
        .to_string();
        let server = spawn_fake_server(200, "OK", "application/json", body);
        let provider = ConfigProvider::new("mockprov", server.base_url.clone(), None, BTreeMap::new()).with_retry_policy(no_retry());
        let model = test_model(json!({}));
        let messages = [ChatMessage::text("user", "two calls")];

        let stream = provider
            .stream_chat(&model, &messages, &[], "session-1", &[])
            .await
            .expect("stream_chat succeeds");
        let events = collect(stream).await;

        let calls = assembled_tool_calls(&events);
        assert_eq!(calls.len(), 2, "non-stream tool_calls parsed: {events:?}");
        assert_eq!(calls[0].0, 0);
        assert_eq!(calls[0].1.as_deref(), Some("call_1"));
        assert_eq!(calls[0].2.as_deref(), Some("lookup"));
        assert_eq!(
            serde_json::from_str::<Value>(&calls[0].3).expect("string arguments"),
            json!({"q": "x"})
        );
        assert_eq!(calls[1].0, 1);
        assert_eq!(calls[1].1.as_deref(), Some("call_2"));
        assert_eq!(calls[1].2.as_deref(), Some("fetch"));
        assert_eq!(
            serde_json::from_str::<Value>(&calls[1].3).expect("object arguments"),
            json!({"url": "https://example.test"})
        );
        assert!(has_finish_reason(&events, "tool_calls"), "finish_reason preserved: {events:?}");
    }

    #[tokio::test]
    async fn stream_chat_malformed_tool_arguments_emit_error_instead_of_call() {
        let body = [
            r#"data: {"choices":[{"delta":{"tool_calls":[{"index":0,"id":"call_bad","type":"function","function":{"name":"lookup","arguments":"{\"q\":"}}]}}]}"#,
            "",
            r#"data: {"choices":[{"delta":{"tool_calls":[{"index":0,"function":{"arguments":"oops"}}]},"finish_reason":"tool_calls"}]}"#,
            "",
            "data: [DONE]",
            "",
        ]
        .join("\n");
        let server = spawn_fake_server(200, "OK", "text/event-stream", body);
        let provider = ConfigProvider::new("mockprov", server.base_url.clone(), None, BTreeMap::new()).with_retry_policy(no_retry());
        let model = test_model(json!({}));
        let messages = [ChatMessage::text("user", "bad args")];

        let stream = provider
            .stream_chat(&model, &messages, &[], "session-1", &[])
            .await
            .expect("stream_chat succeeds");
        let results = collect_results(stream).await;

        let errors: Vec<String> = results
            .iter()
            .filter_map(|event| event.as_ref().err().map(ToString::to_string))
            .collect();
        assert_eq!(errors.len(), 1, "one malformed-arguments error: {results:?}");
        assert!(errors[0].contains("tool call 0"), "{errors:?}");
        assert!(errors[0].contains("not valid JSON"), "{errors:?}");
        let events: Vec<&StreamEvent> = results.iter().filter_map(|event| event.as_ref().ok()).collect();
        // The raw fragments are streamed as they arrive and stitch to the
        // malformed call downstream: the session engine settles it (parse
        // error / input-incomplete) and never executes it — covered
        // end-to-end by tests/official_session_stream.rs. The provider
        // surfaces the validation Err after Done for direct consumers.
        let calls: Vec<&&StreamEvent> = events
            .iter()
            .filter(|event| matches!(event, StreamEvent::ToolCallDelta { .. }))
            .collect();
        assert_eq!(calls.len(), 2, "malformed fragments streamed incrementally: {events:?}");
        let stitched_args: String = calls
            .iter()
            .map(|event| match event {
                StreamEvent::ToolCallDelta { args_delta, .. } => args_delta.as_str(),
                _ => unreachable!(),
            })
            .collect();
        assert_eq!(stitched_args, "{\"q\":oops", "raw malformed arguments preserved");
        assert!(
            matches!(calls[0], StreamEvent::ToolCallDelta { id: Some(id), name: Some(name), .. } if id == "call_bad" && name == "lookup"),
            "id/name ride the first fragment: {calls:?}"
        );
        let done_pos = results
            .iter()
            .position(|event| matches!(event, Ok(StreamEvent::Done { .. })))
            .expect("Done present");
        let err_pos = results.iter().position(|event| event.is_err()).expect("Err present");
        assert!(done_pos < err_pos, "Done precedes the malformed-arguments Err: {results:?}");
        assert!(
            events.iter().any(|event| matches!(
                event,
                StreamEvent::Done {
                    finish_reason: Some(reason)
                } if reason == "tool_calls"
            )),
            "finish_reason preserved after the error: {events:?}"
        );
    }

    #[tokio::test]
    async fn assemble_tool_calls_streams_fragments_before_later_events_and_coalesces_done() {
        use futures_util::StreamExt;
        // A text delta between fragments must stay between them (wire
        // order), a split name must ride the fragments for the session
        // merger to append, and the two Done events (finish chunk +
        // `[DONE]`) coalesce into one Done after the last fragment.
        let inner: BoxStream = futures_util::stream::iter(vec![
            Ok(StreamEvent::ToolCallDelta {
                index: 0,
                id: Some("call_1".into()),
                name: Some("get_".into()),
                args_delta: String::new(),
            }),
            Ok(StreamEvent::ToolCallDelta {
                index: 0,
                id: None,
                name: Some("weather".into()),
                args_delta: "{\"city\":".into(),
            }),
            Ok(StreamEvent::TextDelta("middle".into())),
            Ok(StreamEvent::ToolCallDelta {
                index: 0,
                id: None,
                name: None,
                args_delta: "\"SF\"}".into(),
            }),
            Ok(StreamEvent::Done {
                finish_reason: Some("tool_calls".into()),
            }),
            Ok(StreamEvent::Done { finish_reason: None }),
        ])
        .boxed();
        let results = collect_results(assemble_tool_calls(inner)).await;

        assert_eq!(results.len(), 5, "fragments + text + one coalesced Done: {results:?}");
        assert!(
            matches!(&results[0], Ok(StreamEvent::ToolCallDelta { id: Some(id), name: Some(name), args_delta, .. }) if id == "call_1" && name == "get_" && args_delta.is_empty()),
            "first fragment passes through untouched: {results:?}"
        );
        assert!(
            matches!(&results[1], Ok(StreamEvent::ToolCallDelta { name: Some(name), args_delta, .. }) if name == "weather" && args_delta == "{\"city\":"),
            "second fragment precedes the later text: {results:?}"
        );
        assert!(
            matches!(&results[2], Ok(StreamEvent::TextDelta(text)) if text == "middle"),
            "text keeps its wire position between fragments: {results:?}"
        );
        assert!(
            matches!(&results[3], Ok(StreamEvent::ToolCallDelta { args_delta, .. }) if args_delta == "\"SF\"}"),
            "final fragment precedes Done: {results:?}"
        );
        assert!(
            matches!(&results[4], Ok(StreamEvent::Done { finish_reason: Some(reason) }) if reason == "tool_calls"),
            "Done coalesced with the first finish reason: {results:?}"
        );

        let events: Vec<StreamEvent> = results.into_iter().map(|event| event.expect("event")).collect();
        let calls = assembled_tool_calls(&events);
        assert_eq!(calls.len(), 1, "fragments stitch to one call: {events:?}");
        assert_eq!(calls[0].2.as_deref(), Some("get_weather"), "split name appended downstream");
        assert_eq!(calls[0].3, "{\"city\":\"SF\"}");
    }

    #[tokio::test]
    async fn assemble_tool_calls_emits_fragments_before_a_mid_call_stream_error() {
        use futures_util::StreamExt;
        let inner: BoxStream = futures_util::stream::iter(vec![
            Ok(StreamEvent::ToolCallDelta {
                index: 0,
                id: Some("call_1".into()),
                name: Some("lookup".into()),
                args_delta: "{\"q\":".into(),
            }),
            Err(anyhow::anyhow!("transport boom")),
        ])
        .boxed();
        let mut stream = assemble_tool_calls(inner);

        // The session consumer breaks on the Err, so the fragment must
        // already have been emitted for its abort path to record the
        // partial call; polling past the Err (Done synthesis) is not
        // part of that contract and is deliberately not exercised here.
        let first = stream.next().await.expect("fragment before the error");
        assert!(
            matches!(&first, Ok(StreamEvent::ToolCallDelta { id: Some(id), args_delta, .. }) if id == "call_1" && args_delta == "{\"q\":"),
            "fragment emitted before the transport error: {first:?}"
        );
        let second = stream.next().await.expect("stream error");
        let message = second.expect_err("transport error").to_string();
        assert!(message.contains("transport boom"), "{message}");
    }

    #[tokio::test]
    async fn assemble_tool_calls_appends_empty_object_correction_for_argless_calls() {
        use futures_util::StreamExt;
        // A call whose only fragment carries empty arguments assembled to
        // `"{}"` before incremental streaming; appending a correction
        // fragment keeps that end state (the session would otherwise
        // record `""` as a JSON parse error). A bare `[DONE]` Done also
        // synthesizes the `tool_calls` finish reason.
        let inner: BoxStream = futures_util::stream::iter(vec![
            Ok(StreamEvent::ToolCallDelta {
                index: 2,
                id: Some("call_1".into()),
                name: Some("noop".into()),
                args_delta: String::new(),
            }),
            Ok(StreamEvent::Done { finish_reason: None }),
        ])
        .boxed();
        let results = collect_results(assemble_tool_calls(inner)).await;

        assert_eq!(results.len(), 3, "fragment + correction + Done: {results:?}");
        assert!(
            matches!(&results[1], Ok(StreamEvent::ToolCallDelta { index: 2, id: None, name: None, args_delta }) if args_delta == "{}"),
            "empty-object correction fragment: {results:?}"
        );
        assert!(
            matches!(&results[2], Ok(StreamEvent::Done { finish_reason: Some(reason) }) if reason == "tool_calls"),
            "tool_calls finish synthesized from bare Done: {results:?}"
        );
        let events: Vec<StreamEvent> = results.into_iter().map(|event| event.expect("event")).collect();
        let calls = assembled_tool_calls(&events);
        assert_eq!(calls.len(), 1);
        assert_eq!(calls[0].3, "{}", "stitched arguments are the empty object");
    }

    #[tokio::test]
    async fn stream_chat_maps_error_status() {
        let server = spawn_fake_server(500, "Internal Server Error", "application/json", r#"{"error":"boom"}"#.into());
        let provider =
            ConfigProvider::new("mockprov", server.base_url.clone(), Some("secret".into()), BTreeMap::new()).with_retry_policy(no_retry());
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

    #[tokio::test]
    async fn stream_chat_retries_429_then_uses_successful_response() {
        let server = spawn_fake_server_sequence(vec![
            (
                429,
                "Too Many Requests".into(),
                "application/json".into(),
                vec![("Retry-After".into(), "0".into())],
                r#"{"error":"slow down"}"#.into(),
            ),
            (200, "OK".into(), "text/event-stream".into(), Vec::new(), sse_body()),
        ]);
        let provider = ConfigProvider::new("mockprov", server.base_url.clone(), Some("secret".into()), BTreeMap::new()).with_retry_policy(
            crate::providers::RetryPolicy {
                max_retries: 1,
                base_delay_ms: 0,
            },
        );
        let model = test_model(json!({}));
        let messages = [ChatMessage::text("user", "hello")];

        let stream = provider
            .stream_chat(&model, &messages, &[], "session-1", &[])
            .await
            .expect("the retried request succeeds");
        let events = collect(stream).await;
        let text: String = events
            .iter()
            .filter_map(|event| match event {
                StreamEvent::TextDelta(text) => Some(text.as_str()),
                _ => None,
            })
            .collect();
        assert_eq!(text, "Hello");

        assert_eq!(server.request_count(), 2);
        assert_eq!(server.captured_header("x-opencode-session").as_deref(), Some("session-1"));
        // Both attempts sent the same rebuilt body (the retry is not a
        // replay of a consumed request builder).
        let requests = server.requests.lock().expect("requests lock");
        let bodies: Vec<&str> = requests
            .iter()
            .map(|request| request.split("\r\n\r\n").nth(1).unwrap_or(""))
            .collect();
        assert_eq!(bodies[0], bodies[1]);
        assert!(bodies[1].contains(r#""model":"mock-1""#), "body: {}", bodies[1]);
    }

    #[tokio::test]
    async fn config_provider_merges_settings_and_options_headers_into_requests() {
        let native_server = spawn_fake_server(200, "OK", "text/event-stream", "data: [DONE]\n\n".into());
        let native = ConfigProvider::from_config(
            "native",
            &json!({
                "package": "aisdk:@ai-sdk/openai-compatible",
                "headers": {"x-top": "top"},
                "settings": {
                    "baseURL": native_server.base_url.clone(),
                    "headers": {"x-settings": "settings"}
                }
            }),
        )
        .expect("native config provider")
        .with_retry_policy(no_retry());
        let mut model = test_model(json!({"headers": {"x-model": "model"}}));
        model.headers = BTreeMap::from([("x-model".into(), "model".into())]).into();
        let messages = [ChatMessage::text("user", "hello")];
        let stream = native
            .stream_chat(&model, &messages, &[], "session-1", &[])
            .await
            .expect("native request succeeds");
        let _ = collect(stream).await;
        assert_eq!(native_server.captured_header("x-top").as_deref(), Some("top"));
        assert_eq!(native_server.captured_header("x-settings").as_deref(), Some("settings"));
        assert_eq!(native_server.captured_header("x-model").as_deref(), Some("model"));

        let legacy_server = spawn_fake_server(200, "OK", "text/event-stream", "data: [DONE]\n\n".into());
        let legacy = ConfigProvider::from_config(
            "legacy",
            &json!({
                "npm": "@ai-sdk/openai-compatible",
                "api": legacy_server.base_url.clone(),
                "options": {"headers": {"x-legacy": "legacy"}}
            }),
        )
        .expect("legacy config provider")
        .with_retry_policy(no_retry());
        let stream = legacy
            .stream_chat(&test_model(json!({})), &messages, &[], "session-1", &[])
            .await
            .expect("legacy request succeeds");
        let _ = collect(stream).await;
        assert_eq!(legacy_server.captured_header("x-legacy").as_deref(), Some("legacy"));
    }

    #[tokio::test]
    async fn model_settings_override_temperature_and_max_tokens_in_request_body() {
        let server = spawn_fake_server(200, "OK", "text/event-stream", "data: [DONE]\n\n".into());
        let provider = ConfigProvider::new("mockprov", server.base_url.clone(), None, BTreeMap::new()).with_retry_policy(no_retry());
        let model = test_model(json!({"temperature": 0.7, "max_tokens": 123}));
        let messages = [ChatMessage::text("user", "hello")];

        let stream = provider
            .stream_chat(&model, &messages, &[], "session-1", &[])
            .await
            .expect("request succeeds");
        let _ = collect(stream).await;
        let body = server.captured_body();
        assert_eq!(body["temperature"], json!(0.7));
        assert_eq!(body["max_tokens"], json!(123));
    }

    #[tokio::test]
    async fn settings_timeout_aborts_slow_request_with_provider_error() {
        let server = spawn_delayed_fake_server(Duration::from_millis(400), "data: [DONE]\n\n".into());
        let provider = ConfigProvider::from_config(
            "slow",
            &json!({
                "package": "aisdk:@ai-sdk/openai-compatible",
                "settings": {"baseURL": server.base_url.clone(), "timeout": 40}
            }),
        )
        .expect("slow config provider")
        .with_retry_policy(no_retry());
        assert_eq!(provider.timeout, Some(Duration::from_millis(40)));
        let model = test_model(json!({}));
        let messages = [ChatMessage::text("user", "hello")];

        let result = tokio::time::timeout(
            Duration::from_secs(2),
            provider.stream_chat(&model, &messages, &[], "session-1", &[]),
        )
        .await
        .expect("outer timeout must not fire");
        let Err(error) = result else {
            panic!("slow request must time out");
        };
        let message = error.to_string();
        assert!(message.contains("timed out after 40 ms"), "{message}");
        assert!(message.contains("slow"), "{message}");
    }

    #[test]
    fn timeout_setting_accepts_numbers_objects_and_false() {
        let settings = |value: Value| value.as_object().cloned().expect("settings object");
        assert_eq!(
            configured_timeout(&settings(json!({"timeout": 25}))),
            Some(Duration::from_millis(25))
        );
        assert_eq!(
            configured_timeout(&settings(json!({"timeout": {"total": 50}}))),
            Some(Duration::from_millis(50))
        );
        assert_eq!(
            configured_timeout(&settings(json!({"timeout": {"headers": 75}}))),
            Some(Duration::from_millis(75))
        );
        assert_eq!(configured_timeout(&settings(json!({"timeout": false}))), None);
        assert_eq!(parse_timeout_setting(&json!(false)), Some(TimeoutSetting::Disabled));
    }

    #[tokio::test]
    async fn stream_chat_google_posts_generate_content_sse_with_api_key() {
        let server = spawn_fake_server(200, "OK", "text/event-stream", google_sse_body());
        let provider = ConfigProvider::from_config(
            "google",
            &json!({
                "package": "aisdk:@ai-sdk/google",
                "settings": {"baseURL": server.base_url.clone(), "apiKey": "google-key"}
            }),
        )
        .expect("google config provider")
        .with_retry_policy(no_retry());
        let model = test_model(json!({"temperature": 0.2, "max_tokens": 99}));
        let messages = [ChatMessage::text("user", "hello")];
        let tool = ToolDef {
            name: "lookup".into(),
            description: "Look things up".into(),
            parameters: json!({"type": "object"}),
        };

        let stream = provider
            .stream_chat(&model, &messages, &[tool], "session-1", &[])
            .await
            .expect("google request succeeds");
        let events = collect(stream).await;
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
            StreamEvent::ToolCallDelta { id: Some(id), name: Some(name), args_delta, .. }
                if id == "call_1" && name == "lookup" && args_delta == "{\"q\":\"x\"}"
        )));
        assert!(events.iter().any(|event| matches!(
            event,
            StreamEvent::Done { finish_reason: Some(reason) } if reason == "tool_calls"
        )));

        let captured = server.captured();
        assert!(
            captured.starts_with("POST /v1/models/mock-1:streamGenerateContent?alt=sse"),
            "request: {captured}"
        );
        assert_eq!(server.captured_header("x-goog-api-key").as_deref(), Some("google-key"));
        assert_eq!(server.captured_header("Authorization"), None);
        let body = server.captured_body();
        assert_eq!(body["contents"], json!([{"role": "user", "parts": [{"text": "hello"}]}]));
        assert_eq!(body["generationConfig"]["temperature"], json!(0.2));
        assert_eq!(body["generationConfig"]["maxOutputTokens"], json!(99));
        assert_eq!(
            body["tools"],
            json!([{
                "functionDeclarations": [{
                    "name": "lookup",
                    "description": "Look things up",
                    "parametersJsonSchema": {"type": "object"}
                }]
            }])
        );
        assert!(body.get("stream").is_none());
    }

    #[tokio::test]
    async fn stream_chat_azure_adds_api_version_and_api_key_header() {
        let server = spawn_fake_server(200, "OK", "text/event-stream", sse_body());
        let provider = ConfigProvider::from_config(
            "azure",
            &json!({
                "package": "aisdk:@ai-sdk/azure",
                "settings": {
                    "baseURL": server.base_url.clone(),
                    "apiKey": "azure-key",
                    "apiVersion": "2024-10-21"
                }
            }),
        )
        .expect("azure config provider")
        .with_retry_policy(no_retry());
        let model = test_model(json!({}));
        let messages = [ChatMessage::text("user", "hello")];

        let stream = provider
            .stream_chat(&model, &messages, &[], "session-1", &[])
            .await
            .expect("azure request succeeds");
        let events = collect(stream).await;
        assert!(
            events
                .iter()
                .any(|event| matches!(event, StreamEvent::TextDelta(text) if text == "Hel"))
        );

        let captured = server.captured();
        assert!(
            captured.starts_with("POST /v1/chat/completions?api-version=2024-10-21"),
            "request: {captured}"
        );
        assert_eq!(server.captured_header("api-key").as_deref(), Some("azure-key"));
        assert_eq!(server.captured_header("Authorization"), None);
        assert_eq!(server.captured_body()["model"], json!("mock-1"));
    }
}
