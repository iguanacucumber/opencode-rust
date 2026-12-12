use crate::types::{BoxStream, ChatMessage, ModelInfo, Provider, ToolDef};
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

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use std::collections::BTreeMap;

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
}
