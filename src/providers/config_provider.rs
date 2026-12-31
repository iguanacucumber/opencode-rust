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
//! `usageMetadata` SSE events. A `google-vertex` package/id uses Vertex
//! publisher URLs with ADC/service-account/authorized-user/metadata token
//! exchange and caching; Bedrock Mantle packages/ids use an OpenAI-compatible
//! endpoint with bearer or SigV4 auth.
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
//! A package containing `bedrock` (or a provider id `amazon-bedrock` /
//! `bedrock` with no package) selects [`Transport::Bedrock`]: the request goes
//! to `{baseURL}/model/{encoded model}/converse-stream` (baseURL defaults to
//! `https://bedrock-runtime.{region}.amazonaws.com`) with a Bedrock Converse
//! body (`modelId`, `messages`, `system`, `inferenceConfig`, `toolConfig`).
//! Authentication is either `Authorization: Bearer ...` when `apiKey` (or
//! `AWS_BEARER_TOKEN_BEDROCK`) is configured, or AWS SigV4 (`AWS4-HMAC-SHA256`,
//! service `bedrock`) using `settings.credentials` or the environment's
//! `AWS_ACCESS_KEY_ID` / `AWS_SECRET_ACCESS_KEY` / `AWS_SESSION_TOKEN` in the
//! configured `region` (falling back to `AWS_REGION`, `AWS_DEFAULT_REGION`,
//! then `us-east-1`). Replies are parsed from the AWS binary event stream
//! (`application/vnd.amazon.eventstream`). Bedrock Mantle selects the
//! OpenAI-compatible transport with bearer or SigV4 authentication. Bedrock
//! entries are skipped by `GET {baseURL}/models` discovery; their configured
//! models are listed from config definitions.
//!
//! Every other qualifying package keeps chat completions.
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

use crate::types::{
    BoxStream, ChatMessage, ModelInfo, Provider, SpeechInput, StreamEvent, ToolDef, TranscriptionInput, TranscriptionOutput,
};
use anyhow::Context;
use base64::Engine as _;
use base64::engine::general_purpose::{STANDARD, URL_SAFE_NO_PAD};
use hmac::{Hmac, Mac};
use ring::rand::SystemRandom;
use ring::signature::{RSA_PKCS1_SHA256, RsaKeyPair};
use serde_json::{Map, Value, json};
use sha2::{Digest, Sha256};
use std::borrow::Borrow;
use std::collections::{BTreeMap, HashMap, VecDeque};
use std::future::Future;
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::sync::{Arc, LazyLock, Mutex, OnceLock, RwLock};
use std::time::{Duration, Instant};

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

/// Vercel AI Gateway endpoint used by the `vercel` provider.
pub const VERCEL_GATEWAY_BASE_URL: &str = "https://ai-gateway.vercel.sh/v1";

/// Refuseless API endpoint used by the `refuseless` provider.
pub const REFUSELESS_BASE_URL: &str = "https://api.refuseless.com/v1";

/// Default Google Cloud Vertex AI location when neither config nor env names one.
pub const VERTEX_DEFAULT_LOCATION: &str = "us-central1";

/// Default Vertex AI publisher for model ids without a publisher prefix.
pub const VERTEX_DEFAULT_PUBLISHER: &str = "google";

/// OAuth token endpoint used for Google service-account / ADC exchanges.
pub const VERTEX_DEFAULT_TOKEN_URI: &str = "https://oauth2.googleapis.com/token";

/// OAuth scope requested for Vertex AI access.
const VERTEX_SCOPE: &str = "https://www.googleapis.com/auth/cloud-platform";

/// Bound for one OAuth token exchange request.
const VERTEX_TOKEN_TIMEOUT: Duration = Duration::from_secs(10);

/// Hard bound for one metadata-server request (metadata fallback is opt-in).
const VERTEX_METADATA_TIMEOUT: Duration = Duration::from_secs(2);

/// Default GCE metadata server host; only contacted when metadata fallback is enabled.
const VERTEX_DEFAULT_METADATA_BASE: &str = "http://metadata.google.internal";

const VERTEX_METADATA_TOKEN_PATH: &str = "/computeMetadata/v1/instance/service-accounts/default/token";
const VERTEX_METADATA_PROJECT_PATH: &str = "/computeMetadata/v1/project/project-id";

/// Default AWS region when neither settings nor the environment names one.
pub const BEDROCK_DEFAULT_REGION: &str = "us-east-1";

/// AWS SigV4 service name used for Bedrock Runtime Converse requests.
const BEDROCK_SIGV4_SERVICE: &str = "bedrock";

/// AWS SigV4 service name used for the Bedrock Mantle endpoint.
const BEDROCK_MANTLE_SIGV4_SERVICE: &str = "bedrock-mantle";

/// Upper bound for one AWS event-stream frame; a malformed length field must
/// not make the parser buffer unbounded bytes.
const MAX_BEDROCK_FRAME_BYTES: usize = 16 * 1024 * 1024;

/// Minimum AWS event-stream frame: 12-byte prelude + 4-byte message CRC.
const BEDROCK_MIN_FRAME_BYTES: usize = 16;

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
    /// Google Vertex AI `generateContent` streaming (`POST
    /// {baseURL}/projects/{project}/locations/{location}/publishers/{publisher}/models/{model}:streamGenerateContent?alt=sse`).
    GoogleVertex,
    /// Azure `OpenAI` chat completions (`api-key` + `api-version`).
    AzureChatCompletions,
    /// AWS Bedrock Converse streaming (`POST
    /// {baseURL}/model/{model}/converse-stream`, SigV4 or bearer auth, AWS
    /// event-stream binary reply).
    Bedrock,
    /// AWS Bedrock Mantle `OpenAI`-compatible chat completions (`POST
    /// {baseURL}/chat/completions`, Bedrock API key bearer or SigV4).
    BedrockMantle,
    /// Vercel AI Gateway, choosing chat completions, Anthropic Messages, or
    /// Responses per model id.
    VercelGateway,
    /// `OpenAI` Responses API (`POST {baseURL}/responses`).
    OpenAiResponses,
}

impl Transport {
    /// Pick the transport from a provider package id. Missing packages keep
    /// the chat-completions default; an unrecognised package means the entry
    /// is not claimed by this module.
    fn from_package(package: Option<&str>) -> Option<Self> {
        let Some(package) = package else {
            return Some(Self::ChatCompletions);
        };
        let package = package.to_ascii_lowercase();
        if package.contains("vercel-ai-gateway") || package.contains("@ai-sdk/gateway") {
            Some(Self::VercelGateway)
        } else if package.contains("vertex") {
            Some(Self::GoogleVertex)
        } else if package.contains("mantle") {
            Some(Self::BedrockMantle)
        } else if package.contains("bedrock") {
            Some(Self::Bedrock)
        } else if package.contains("anthropic") {
            Some(Self::AnthropicMessages)
        } else if package.contains("google") {
            Some(Self::GoogleGenerateContent)
        } else if package.contains("azure") {
            Some(Self::AzureChatCompletions)
        } else if package.contains("openai-compatible") {
            Some(Self::ChatCompletions)
        } else if package.contains("openai-transcription")
            || package.ends_with("/transcriptions")
            || package.starts_with("@opencode/ai/protocols/")
            || package.ends_with("/chat")
            || package.contains("alibaba")
        {
            Some(Self::ChatCompletions)
        } else {
            None
        }
    }

    fn default_base_url(self) -> Option<&'static str> {
        match self {
            Self::GoogleGenerateContent => Some(GOOGLE_DEFAULT_BASE_URL),
            Self::VercelGateway => Some(VERCEL_GATEWAY_BASE_URL),
            _ => None,
        }
    }

    fn is_aws_bedrock(self) -> bool {
        matches!(self, Self::Bedrock | Self::BedrockMantle)
    }

    /// Resolve the wire transport for one model. Vercel AI Gateway exposes
    /// multiple protocol surfaces and picks them by model family (matching
    /// upstream `vercelGateway` protocol selection).
    fn for_model(self, model: &ModelInfo) -> Self {
        if self != Self::VercelGateway {
            return self;
        }
        let id = model.model_id.as_str();
        if id.starts_with("openai/gpt-") || id.starts_with("spacexai/grok-") {
            Self::OpenAiResponses
        } else if id.starts_with("anthropic/") {
            Self::AnthropicMessages
        } else {
            Self::ChatCompletions
        }
    }
}

fn is_bedrock_provider_id(id: &str) -> bool {
    id.eq_ignore_ascii_case("amazon-bedrock") || id.eq_ignore_ascii_case("bedrock")
}

fn is_bedrock_mantle_provider_id(id: &str) -> bool {
    let id = id.to_ascii_lowercase();
    id == "mantle" || id == "bedrock-mantle" || id == "amazon-bedrock-mantle" || id == "amazon-bedrock/mantle"
}

fn is_google_vertex_provider_id(id: &str) -> bool {
    let id = id.to_ascii_lowercase();
    id == "google-vertex" || id == "google-vertex-anthropic" || id == "vertex" || id == "google-vertex-ai"
}

fn is_vercel_provider_id(id: &str) -> bool {
    id.eq_ignore_ascii_case("vercel") || id.eq_ignore_ascii_case("vercel-ai-gateway")
}

fn is_refuseless_provider_id(id: &str) -> bool {
    id.eq_ignore_ascii_case("refuseless")
}

fn builtin_package_for_id(id: &str) -> Option<&'static str> {
    if is_vercel_provider_id(id) {
        Some("@opencode/ai/providers/vercel-ai-gateway")
    } else if is_refuseless_provider_id(id) {
        Some("@opencode/ai/providers/openai-compatible")
    } else {
        None
    }
}

fn builtin_env_api_key(id: &str) -> Option<String> {
    let names: &[&str] = if is_vercel_provider_id(id) {
        &["AI_GATEWAY_API_KEY", "VERCEL_OIDC_TOKEN"]
    } else if is_refuseless_provider_id(id) {
        &["REFUSELESS_API_KEY"]
    } else {
        return None;
    };
    names.iter().find_map(|name| env_nonempty(name))
}

fn builtin_base_url_env(id: &str) -> Option<String> {
    if is_vercel_provider_id(id) {
        credential_env_base(&["AI_GATEWAY_BASE_URL", "VERCEL_AI_GATEWAY_BASE_URL", "VERCEL_BASE_URL"])
    } else if is_refuseless_provider_id(id) {
        credential_env_base(&["REFUSELESS_BASE_URL"])
    } else {
        None
    }
}

fn is_mantle_endpoint_setting(raw: &Value, settings: &Map<String, Value>) -> bool {
    let value = setting_str(settings, &["endpoint", "apiEndpoint", "api_endpoint"]).or_else(|| raw.get("endpoint").and_then(Value::as_str));
    value.is_some_and(|value| value.trim().eq_ignore_ascii_case("mantle"))
        || setting_bool(settings, &["mantle"])
            .or_else(|| raw.get("mantle").and_then(Value::as_bool))
            .unwrap_or(false)
}

/// Static AWS credentials parsed from provider settings. Environment
/// credentials are resolved per request when this is absent.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BedrockCredentials {
    pub access_key_id: String,
    pub secret_access_key: String,
    pub session_token: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum BedrockAuth {
    Bearer(String),
    SigV4(BedrockCredentials),
    NoAuth,
}

/// `settings.auth` mode for AWS Bedrock / Bedrock Mantle transports.
#[derive(Debug, Clone, PartialEq, Eq)]
enum BedrockAuthMode {
    Auto,
    Bearer,
    SigV4,
    Invalid(String),
}

fn parse_bedrock_auth_value(value: Option<&Value>) -> BedrockAuthMode {
    let text = match value {
        Some(Value::String(text)) => text.trim().to_ascii_lowercase(),
        Some(Value::Object(map)) => map
            .get("type")
            .or_else(|| map.get("mode"))
            .or_else(|| map.get("scheme"))
            .and_then(Value::as_str)
            .map(|text| text.trim().to_ascii_lowercase())
            .unwrap_or_default(),
        Some(Value::Null) | None => return BedrockAuthMode::Auto,
        Some(other) => other.to_string().trim().to_ascii_lowercase(),
    };
    match text.as_str() {
        "" | "auto" | "default" => BedrockAuthMode::Auto,
        "bearer" | "bearer-token" | "bearer_token" | "api-key" | "api_key" | "apikey" | "token" | "bedrock-api-key" => {
            BedrockAuthMode::Bearer
        }
        "sigv4" | "sig-v4" | "aws" | "aws-sigv4" | "iam" | "access-key" | "access_key" | "accesskey" => BedrockAuthMode::SigV4,
        _ => BedrockAuthMode::Invalid(format!("unsupported settings.auth mode {text:?} (expected bearer, sigv4, or auto)")),
    }
}

fn configured_bedrock_auth_mode(raw: &Value, settings: &Map<String, Value>) -> BedrockAuthMode {
    let value = setting_json(settings, &["auth", "authMode", "authentication"])
        .or_else(|| raw.get("auth"))
        .or_else(|| raw.get("authMode"));
    parse_bedrock_auth_value(value)
}

fn configured_bedrock_auth_explicit(raw: &Value, settings: &Map<String, Value>) -> bool {
    let in_settings = settings.iter().any(|(key, value)| {
        (key.eq_ignore_ascii_case("auth") || key.eq_ignore_ascii_case("authMode") || key.eq_ignore_ascii_case("authentication"))
            && !value.is_null()
    });
    let in_raw = ["auth", "authMode", "authentication"]
        .iter()
        .any(|key| raw.get(*key).is_some_and(|value| !value.is_null()));
    in_settings || in_raw
}

fn configured_bedrock_api_key_disabled(raw: &Value, settings: &Map<String, Value>) -> bool {
    let from_settings = settings.iter().any(|(key, value)| {
        (key.eq_ignore_ascii_case("apiKey") || key.eq_ignore_ascii_case("api_key")) && matches!(value, Value::Bool(false))
    });
    let from_raw = ["apiKey", "api_key"]
        .iter()
        .any(|key| matches!(raw.get(*key), Some(Value::Bool(false))));
    from_settings || from_raw
}

#[derive(Clone)]
enum VertexCredentialSource {
    ServiceAccount {
        client_email: String,
        private_key: String,
        token_uri: String,
    },
    AuthorizedUser {
        client_id: String,
        client_secret: String,
        refresh_token: String,
        token_uri: String,
    },
    Static(String),
    Metadata {
        base: String,
    },
    Unavailable(String),
}

struct VertexCachedToken {
    access_token: String,
    refresh_at: Instant,
}

#[derive(Clone, Default)]
struct VertexTokenCache {
    inner: Arc<Mutex<Option<VertexCachedToken>>>,
}

impl VertexTokenCache {
    fn get_valid(&self) -> Option<String> {
        let guard = self.inner.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
        let cached = guard.as_ref()?;
        (Instant::now() < cached.refresh_at).then(|| cached.access_token.clone())
    }

    fn store(&self, access_token: String, expires_in: u64) {
        let skew_secs = (expires_in / 10).min(60);
        let lifetime = Duration::from_secs(expires_in.saturating_sub(skew_secs));
        let refresh_at = if lifetime.is_zero() {
            Instant::now()
        } else {
            Instant::now() + lifetime
        };
        let mut guard = self.inner.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
        *guard = Some(VertexCachedToken { access_token, refresh_at });
    }

    fn clear(&self) {
        let mut guard = self.inner.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
        *guard = None;
    }
}

#[derive(Clone)]
struct VertexAuthContext {
    source: VertexCredentialSource,
    cache: VertexTokenCache,
}

impl VertexAuthContext {
    fn metadata_base(&self) -> Option<&str> {
        match &self.source {
            VertexCredentialSource::Metadata { base } => Some(base.as_str()),
            _ => None,
        }
    }

    fn invalidate(&self) {
        self.cache.clear();
    }

    /// Return a cached OAuth access token, exchanging or refreshing credentials
    /// when needed. Static tokens and the opt-in metadata fallback return
    /// immediately/by a bounded local request respectively.
    async fn access_token(&self, client: &reqwest::Client) -> anyhow::Result<String> {
        if let VertexCredentialSource::Static(token) = &self.source {
            return Ok(token.clone());
        }
        if let Some(token) = self.cache.get_valid() {
            return Ok(token);
        }
        let (token, expires_in) = match &self.source {
            VertexCredentialSource::ServiceAccount {
                client_email,
                private_key,
                token_uri,
            } => {
                let now = current_unix_secs();
                let assertion = build_vertex_jwt_assertion(client_email, private_key, token_uri, now)?;
                let body = format!(
                    "grant_type={}&assertion={}",
                    form_encode("urn:ietf:params:oauth:grant-type:jwt-bearer"),
                    form_encode(&assertion)
                );
                exchange_vertex_token(client, token_uri, body, "google-vertex token exchange").await?
            }
            VertexCredentialSource::AuthorizedUser {
                client_id,
                client_secret,
                refresh_token,
                token_uri,
            } => {
                let body = format!(
                    "grant_type=refresh_token&client_id={}&client_secret={}&refresh_token={}",
                    form_encode(client_id),
                    form_encode(client_secret),
                    form_encode(refresh_token)
                );
                exchange_vertex_token(client, token_uri, body, "google-vertex token refresh").await?
            }
            VertexCredentialSource::Metadata { base } => fetch_vertex_metadata_token(client, base).await?,
            VertexCredentialSource::Static(_) => unreachable!("static tokens returned above"),
            VertexCredentialSource::Unavailable(message) => anyhow::bail!("{message}"),
        };
        self.cache.store(token.clone(), expires_in);
        Ok(token)
    }
}

struct VertexSettings {
    project: Option<String>,
    location: String,
    publisher: String,
    auth: VertexAuthContext,
}

fn current_unix_secs() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |duration| duration.as_secs())
}

fn pem_to_der(pem: &str) -> anyhow::Result<Vec<u8>> {
    let pem = if !pem.contains('\n') && pem.contains("\\n") {
        pem.replace("\\n", "\n")
    } else {
        pem.to_owned()
    };
    let body: String = pem
        .lines()
        .map(str::trim)
        .filter(|line| !line.is_empty() && !line.starts_with("-----"))
        .collect();
    if body.is_empty() {
        anyhow::bail!("Google service-account private_key is empty");
    }
    STANDARD
        .decode(body.as_bytes())
        .context("decode Google service-account private_key PEM")
}

fn build_vertex_jwt_assertion(client_email: &str, private_key: &str, token_uri: &str, now_secs: u64) -> anyhow::Result<String> {
    let header = json!({"alg": "RS256", "typ": "JWT"});
    let claims = json!({
        "iss": client_email,
        "scope": VERTEX_SCOPE,
        "aud": token_uri,
        "iat": now_secs,
        "exp": now_secs.saturating_add(3600),
    });
    let signing_input = format!(
        "{}.{}",
        URL_SAFE_NO_PAD.encode(header.to_string().as_bytes()),
        URL_SAFE_NO_PAD.encode(claims.to_string().as_bytes())
    );
    let der = pem_to_der(private_key)?;
    let key_pair = RsaKeyPair::from_pkcs8(&der).map_err(|error| anyhow::anyhow!("invalid Google service-account private key: {error}"))?;
    let mut signature = vec![0u8; key_pair.public().modulus_len()];
    key_pair
        .sign(&RSA_PKCS1_SHA256, &SystemRandom::new(), signing_input.as_bytes(), &mut signature)
        .map_err(|_| anyhow::anyhow!("failed to sign Google service-account JWT assertion"))?;
    Ok(format!("{signing_input}.{}", URL_SAFE_NO_PAD.encode(&signature)))
}

fn form_encode(value: &str) -> String {
    let mut out = String::with_capacity(value.len());
    for byte in value.bytes() {
        if byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'.' | b'_' | b'~') {
            out.push(byte as char);
        } else {
            out.push_str(&format!("%{byte:02X}"));
        }
    }
    out
}

fn vertex_token_error_detail(text: &str) -> String {
    if let Ok(value) = serde_json::from_str::<Value>(text) {
        let description = value
            .get("error_description")
            .and_then(Value::as_str)
            .or_else(|| value.get("error").and_then(Value::as_str))
            .or_else(|| value.pointer("/error/message").and_then(Value::as_str));
        if let Some(description) = description.filter(|description| !description.is_empty()) {
            if let Some(code) = value.get("error").and_then(Value::as_str).filter(|code| *code != description) {
                return format!("{code}: {description}");
            }
            return description.to_owned();
        }
    }
    truncate_body(text.trim(), 512)
}

fn parse_vertex_expires_in(value: &Value) -> u64 {
    match value.get("expires_in") {
        Some(Value::Number(number)) => number
            .as_u64()
            .or_else(|| {
                number
                    .as_f64()
                    .filter(|value| value.is_finite() && *value > 0.0)
                    .map(|value| value as u64)
            })
            .unwrap_or(0),
        Some(Value::String(text)) => text.trim().parse().unwrap_or(0),
        _ => 3600,
    }
}

async fn exchange_vertex_token(client: &reqwest::Client, token_uri: &str, body: String, context: &str) -> anyhow::Result<(String, u64)> {
    let response = tokio::time::timeout(
        VERTEX_TOKEN_TIMEOUT,
        client
            .post(token_uri)
            .header(reqwest::header::CONTENT_TYPE, "application/x-www-form-urlencoded")
            .header(reqwest::header::ACCEPT, "application/json")
            .body(body)
            .send(),
    )
    .await
    .map_err(|_| anyhow::anyhow!("{context} timed out after {} s", VERTEX_TOKEN_TIMEOUT.as_secs()))?
    .with_context(|| format!("{context} request failed"))?;
    let status = response.status();
    let text = response.text().await.unwrap_or_default();
    if !status.is_success() {
        let detail = vertex_token_error_detail(&text);
        if detail.is_empty() {
            anyhow::bail!("{context} failed with status {status}");
        }
        anyhow::bail!("{context} failed with status {status}: {detail}");
    }
    let value: Value = serde_json::from_str(&text).with_context(|| format!("{context} response was not valid JSON"))?;
    let access_token = value
        .get("access_token")
        .and_then(Value::as_str)
        .filter(|token| !token.is_empty())
        .ok_or_else(|| anyhow::anyhow!("{context} response missing access_token"))?
        .to_owned();
    Ok((access_token, parse_vertex_expires_in(&value)))
}

fn vertex_metadata_url(base: &str, path: &str) -> String {
    let base = base.trim().trim_end_matches('/');
    if path == VERTEX_METADATA_TOKEN_PATH && base.ends_with("/token") {
        return base.to_owned();
    }
    if let Some(prefix) = base.strip_suffix("/token") {
        return format!("{prefix}{path}");
    }
    format!("{base}{path}")
}

async fn fetch_vertex_metadata_token(client: &reqwest::Client, base: &str) -> anyhow::Result<(String, u64)> {
    let url = vertex_metadata_url(base, VERTEX_METADATA_TOKEN_PATH);
    let response = tokio::time::timeout(
        VERTEX_METADATA_TIMEOUT,
        client
            .get(&url)
            .header("Metadata-Flavor", "Google")
            .header(reqwest::header::ACCEPT, "application/json")
            .send(),
    )
    .await
    .map_err(|_| {
        anyhow::anyhow!(
            "google-vertex metadata token request timed out after {} s",
            VERTEX_METADATA_TIMEOUT.as_secs()
        )
    })?
    .context("google-vertex metadata token request failed")?;
    let status = response.status();
    let text = response.text().await.unwrap_or_default();
    if !status.is_success() {
        let detail = truncate_body(text.trim(), 512);
        if detail.is_empty() {
            anyhow::bail!("google-vertex metadata token request failed with status {status}");
        }
        anyhow::bail!("google-vertex metadata token request failed with status {status}: {detail}");
    }
    let value: Value = serde_json::from_str(&text).context("google-vertex metadata token response was not valid JSON")?;
    let access_token = value
        .get("access_token")
        .and_then(Value::as_str)
        .filter(|token| !token.is_empty())
        .ok_or_else(|| anyhow::anyhow!("google-vertex metadata token response missing access_token"))?
        .to_owned();
    Ok((access_token, parse_vertex_expires_in(&value)))
}

async fn fetch_vertex_metadata_project(client: &reqwest::Client, base: &str) -> anyhow::Result<String> {
    let url = vertex_metadata_url(base, VERTEX_METADATA_PROJECT_PATH);
    let response = tokio::time::timeout(VERTEX_METADATA_TIMEOUT, client.get(&url).header("Metadata-Flavor", "Google").send())
        .await
        .map_err(|_| {
            anyhow::anyhow!(
                "google-vertex metadata project request timed out after {} s",
                VERTEX_METADATA_TIMEOUT.as_secs()
            )
        })?
        .context("google-vertex metadata project request failed")?;
    let status = response.status();
    let text = response.text().await.unwrap_or_default();
    if !status.is_success() {
        anyhow::bail!("google-vertex metadata project request failed with status {status}");
    }
    let project = text.trim();
    if project.is_empty() {
        anyhow::bail!("google-vertex metadata project response was empty");
    }
    Ok(project.to_owned())
}

fn parse_vertex_credentials_json(
    value: &Value,
    origin: &str,
    token_uri_override: Option<&str>,
) -> Result<(VertexCredentialSource, Option<String>), String> {
    let object = value
        .as_object()
        .ok_or_else(|| format!("google-vertex {origin}: credentials must be a JSON object"))?;
    let token_uri = token_uri_override
        .map(str::to_owned)
        .or_else(|| {
            object
                .get("token_uri")
                .or_else(|| object.get("token_uri_default"))
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|uri| !uri.is_empty())
                .map(ToOwned::to_owned)
        })
        .unwrap_or_else(|| VERTEX_DEFAULT_TOKEN_URI.to_owned());
    let kind = object.get("type").and_then(Value::as_str).unwrap_or("");
    let project_id = object
        .get("project_id")
        .or_else(|| object.get("quota_project_id"))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|project| !project.is_empty())
        .map(ToOwned::to_owned);
    if kind == "service_account" || (object.contains_key("client_email") && object.contains_key("private_key")) {
        let client_email = object
            .get("client_email")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|email| !email.is_empty())
            .ok_or_else(|| format!("google-vertex {origin}: service account missing client_email"))?
            .to_owned();
        let private_key = object
            .get("private_key")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|key| !key.is_empty())
            .ok_or_else(|| format!("google-vertex {origin}: service account missing private_key"))?
            .to_owned();
        return Ok((
            VertexCredentialSource::ServiceAccount {
                client_email,
                private_key,
                token_uri,
            },
            project_id,
        ));
    }
    if kind == "authorized_user" || (object.contains_key("refresh_token") && object.contains_key("client_id")) {
        let client_id = object
            .get("client_id")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|value| !value.is_empty())
            .ok_or_else(|| format!("google-vertex {origin}: authorized_user credentials missing client_id"))?
            .to_owned();
        let client_secret = object
            .get("client_secret")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|value| !value.is_empty())
            .ok_or_else(|| format!("google-vertex {origin}: authorized_user credentials missing client_secret"))?
            .to_owned();
        let refresh_token = object
            .get("refresh_token")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|value| !value.is_empty())
            .ok_or_else(|| format!("google-vertex {origin}: authorized_user credentials missing refresh_token"))?
            .to_owned();
        return Ok((
            VertexCredentialSource::AuthorizedUser {
                client_id,
                client_secret,
                refresh_token,
                token_uri,
            },
            project_id,
        ));
    }
    if let Some(token) = object
        .get("access_token")
        .or_else(|| object.get("accessToken"))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|token| !token.is_empty())
    {
        return Ok((VertexCredentialSource::Static(token.to_owned()), project_id));
    }
    Err(format!(
        "google-vertex {origin}: unsupported credentials type {:?} (expected service_account, authorized_user, or access_token)",
        if kind.is_empty() { "<missing>" } else { kind }
    ))
}

fn read_vertex_credentials_file(
    path: &Path,
    origin: &str,
    token_uri_override: Option<&str>,
) -> Result<(VertexCredentialSource, Option<String>), String> {
    let text = std::fs::read_to_string(path).map_err(|error| {
        format!(
            "google-vertex {origin}: failed to read credentials file {}: {error}",
            path.display()
        )
    })?;
    let value: Value = serde_json::from_str(&text).map_err(|error| {
        format!(
            "google-vertex {origin}: credentials file {} is not valid JSON: {error}",
            path.display()
        )
    })?;
    parse_vertex_credentials_json(&value, origin, token_uri_override)
}

fn parse_vertex_credentials_value(
    value: &Value,
    origin: &str,
    token_uri_override: Option<&str>,
) -> Result<(VertexCredentialSource, Option<String>), String> {
    match value {
        Value::Object(_) => parse_vertex_credentials_json(value, origin, token_uri_override),
        Value::String(text) => {
            let expanded = expand_env_templates(text.trim());
            let text = expanded.trim();
            if text.starts_with('{') {
                let value: Value =
                    serde_json::from_str(text).map_err(|error| format!("google-vertex {origin}: credentials JSON is invalid: {error}"))?;
                parse_vertex_credentials_json(&value, origin, token_uri_override)
            } else {
                read_vertex_credentials_file(Path::new(text), origin, token_uri_override)
            }
        }
        _ => Err(format!("google-vertex {origin}: credentials must be a JSON object or file path")),
    }
}

fn normalize_metadata_base(value: &str) -> String {
    let value = value.trim().trim_end_matches('/');
    if value.starts_with("http://") || value.starts_with("https://") {
        value.to_owned()
    } else {
        format!("http://{value}")
    }
}

fn vertex_metadata_setting(value: &Value) -> Option<String> {
    match value {
        Value::Bool(true) => Some(VERTEX_DEFAULT_METADATA_BASE.to_owned()),
        Value::Bool(false) | Value::Null => None,
        Value::String(text) => match text.trim().to_ascii_lowercase().as_str() {
            "" | "false" | "0" | "off" | "disabled" => None,
            "true" | "1" | "on" | "enabled" => Some(VERTEX_DEFAULT_METADATA_BASE.to_owned()),
            _ => Some(normalize_metadata_base(text.trim())),
        },
        Value::Object(map) => {
            if map.get("enabled").and_then(Value::as_bool) == Some(false) {
                return None;
            }
            let url = map
                .get("url")
                .or_else(|| map.get("baseUrl"))
                .or_else(|| map.get("baseURL"))
                .or_else(|| map.get("host"))
                .or_else(|| map.get("endpoint"))
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|url| !url.is_empty());
            if let Some(url) = url {
                return Some(normalize_metadata_base(url));
            }
            if map.get("enabled").and_then(Value::as_bool) == Some(true) {
                return Some(VERTEX_DEFAULT_METADATA_BASE.to_owned());
            }
            None
        }
        _ => None,
    }
}

fn configured_vertex_metadata_base(raw: &Value, settings: &Map<String, Value>) -> Option<String> {
    let configured = setting_json(
        settings,
        &[
            "metadataServer",
            "metadata_server",
            "metadataHost",
            "metadata_host",
            "gceMetadata",
            "gce_metadata",
        ],
    )
    .or_else(|| raw.get("metadataServer"))
    .or_else(|| raw.get("metadata_server"));
    if let Some(value) = configured {
        return vertex_metadata_setting(value);
    }
    for name in ["GCE_METADATA_HOST", "GOOGLE_METADATA_HOST", "GOOGLE_VERTEX_METADATA_SERVER"] {
        if let Some(host) = env_nonempty(name) {
            return Some(normalize_metadata_base(&host));
        }
    }
    None
}

fn resolve_vertex_credentials(
    raw: &Value,
    settings: &Map<String, Value>,
    token_uri_override: Option<&str>,
    metadata_base: Option<String>,
) -> (VertexCredentialSource, Option<String>) {
    if let Some(token) = setting_str(settings, &["accessToken", "access_token", "token"])
        .or_else(|| raw.get("accessToken").and_then(Value::as_str))
        .or_else(|| raw.get("access_token").and_then(Value::as_str))
        .and_then(secret_value)
        .or_else(|| env_nonempty("GOOGLE_VERTEX_ACCESS_TOKEN"))
    {
        return (VertexCredentialSource::Static(token), None);
    }
    let inline = setting_json(
        settings,
        &[
            "credentials",
            "serviceAccount",
            "service_account",
            "serviceAccountJson",
            "service_account_json",
            "googleCredentials",
            "credentialsFile",
            "credentials_file",
            "credentialsPath",
            "credentials_path",
        ],
    )
    .or_else(|| raw.get("credentials"))
    .or_else(|| raw.get("credentialsFile"))
    .or_else(|| raw.get("serviceAccount"));
    if let Some(value) = inline {
        let origin = "settings.credentials";
        match parse_vertex_credentials_value(value, origin, token_uri_override) {
            Ok((source, project_id)) => return (source, project_id),
            Err(error) => return (VertexCredentialSource::Unavailable(error), None),
        }
    }
    if let Some(path) = env_nonempty("GOOGLE_APPLICATION_CREDENTIALS") {
        let path = expand_env_templates(&path);
        let path = path.trim();
        match read_vertex_credentials_file(Path::new(path), "GOOGLE_APPLICATION_CREDENTIALS", token_uri_override) {
            Ok((source, project_id)) => return (source, project_id),
            Err(error) => return (VertexCredentialSource::Unavailable(error), None),
        }
    }
    let adc_path = env_nonempty("CLOUDSDK_CONFIG")
        .map(|dir| PathBuf::from(dir).join("application_default_credentials.json"))
        .or_else(|| env_nonempty("HOME").map(|home| PathBuf::from(home).join(".config/gcloud/application_default_credentials.json")));
    if let Some(path) = adc_path.filter(|path| path.is_file()) {
        match read_vertex_credentials_file(&path, "application default credentials", token_uri_override) {
            Ok((source, project_id)) => return (source, project_id),
            Err(error) => return (VertexCredentialSource::Unavailable(error), None),
        }
    }
    if let Some(token) = setting_str(settings, &["apiKey", "api_key"])
        .or_else(|| raw.get("apiKey").and_then(Value::as_str))
        .or_else(|| raw.get("api_key").and_then(Value::as_str))
        .and_then(secret_value)
    {
        return (VertexCredentialSource::Static(token), None);
    }
    if let Some(base) = metadata_base {
        return (VertexCredentialSource::Metadata { base }, None);
    }
    (
        VertexCredentialSource::Unavailable(
            "google-vertex credentials not configured: set GOOGLE_APPLICATION_CREDENTIALS or settings.credentials (metadata server fallback is disabled unless settings.metadataServer / GCE_METADATA_HOST is set)"
                .to_owned(),
        ),
        None,
    )
}

fn configured_vertex_project(raw: &Value, settings: &Map<String, Value>, credential_project: Option<String>) -> Option<String> {
    let keys = ["project", "projectId", "projectID", "project_id"];
    for value in [
        keys.iter().find_map(|key| setting_str(settings, &[*key])),
        keys.iter().find_map(|key| raw.get(*key).and_then(Value::as_str)),
    ]
    .into_iter()
    .flatten()
    {
        if let Some(project) = secret_value(value) {
            return Some(project);
        }
    }
    for name in [
        "GOOGLE_CLOUD_PROJECT",
        "GCLOUD_PROJECT",
        "GOOGLE_PROJECT_ID",
        "VERTEX_PROJECT",
        "VERTEX_PROJECT_ID",
    ] {
        if let Some(project) = env_nonempty(name) {
            return Some(project);
        }
    }
    credential_project
}

fn configured_vertex_location(raw: &Value, settings: &Map<String, Value>) -> String {
    let keys = ["location", "vertexLocation", "vertex_location", "region"];
    for value in [
        keys.iter().find_map(|key| setting_str(settings, &[*key])),
        keys.iter().find_map(|key| raw.get(*key).and_then(Value::as_str)),
    ]
    .into_iter()
    .flatten()
    {
        if let Some(location) = secret_value(value) {
            return location;
        }
    }
    for name in [
        "GOOGLE_CLOUD_LOCATION",
        "VERTEX_LOCATION",
        "GOOGLE_CLOUD_REGION",
        "VERTEX_REGION",
        "GOOGLE_REGION",
    ] {
        if let Some(location) = env_nonempty(name) {
            return location;
        }
    }
    VERTEX_DEFAULT_LOCATION.to_owned()
}

fn configured_vertex_publisher(raw: &Value, settings: &Map<String, Value>) -> String {
    let keys = ["publisher", "vertexPublisher", "vertex_publisher"];
    keys.iter()
        .find_map(|key| setting_str(settings, &[*key]))
        .or_else(|| keys.iter().find_map(|key| raw.get(*key).and_then(Value::as_str)))
        .map(str::trim)
        .filter(|publisher| !publisher.is_empty())
        .map_or_else(|| VERTEX_DEFAULT_PUBLISHER.to_owned(), ToOwned::to_owned)
}

fn configured_vertex_settings(raw: &Value, settings: &Map<String, Value>) -> VertexSettings {
    let metadata_base = configured_vertex_metadata_base(raw, settings);
    let token_uri_override = setting_str(settings, &["tokenURI", "tokenUri", "tokenURL", "tokenUrl", "token_uri"])
        .or_else(|| raw.get("tokenURI").and_then(Value::as_str))
        .or_else(|| raw.get("tokenURL").and_then(Value::as_str))
        .map(str::trim)
        .filter(|uri| !uri.is_empty())
        .map(ToOwned::to_owned)
        .or_else(|| credential_env_base(&["GOOGLE_OAUTH_TOKEN_URL", "VERTEX_TOKEN_URI", "GOOGLE_TOKEN_URI"]));
    let (source, credential_project) = resolve_vertex_credentials(raw, settings, token_uri_override.as_deref(), metadata_base);
    let project = configured_vertex_project(raw, settings, credential_project);
    let location = configured_vertex_location(raw, settings);
    let publisher = configured_vertex_publisher(raw, settings);
    VertexSettings {
        project,
        location,
        publisher,
        auth: VertexAuthContext {
            source,
            cache: VertexTokenCache::default(),
        },
    }
}

fn vertex_default_base_url(location: &str) -> String {
    let location = location.trim();
    if location.eq_ignore_ascii_case("global") {
        "https://aiplatform.googleapis.com/v1".to_owned()
    } else {
        format!("https://{location}-aiplatform.googleapis.com/v1")
    }
}

fn mantle_default_base_url(region: &str) -> String {
    format!("https://bedrock-mantle.{region}.api.aws/v1")
}

fn credential_env_base(names: &[&str]) -> Option<String> {
    names.iter().find_map(|name| env_nonempty(name))
}

fn vertex_model_target(model_id: &str, default_publisher: &str) -> (String, String) {
    let id = model_id.trim().trim_start_matches('/');
    if let Some(rest) = id.strip_prefix("publishers/") {
        if let Some((publisher, model)) = rest.split_once("/models/") {
            return (publisher.to_owned(), model.to_owned());
        }
    }
    if let Some(index) = id.find("/publishers/") {
        let rest = &id[index + "/publishers/".len()..];
        if let Some((publisher, model)) = rest.split_once("/models/") {
            return (publisher.to_owned(), model.to_owned());
        }
    }
    if let Some(rest) = id.strip_prefix("models/") {
        return (default_publisher.to_owned(), rest.to_owned());
    }
    if let Some((publisher, rest)) = id.split_once('/') {
        if !publisher.is_empty() && !rest.is_empty() && !matches!(publisher, "projects" | "locations" | "models" | "publishers") {
            return (publisher.to_owned(), rest.trim_start_matches("models/").to_owned());
        }
    }
    (default_publisher.to_owned(), id.to_owned())
}

fn encode_vertex_model_segment(segment: &str) -> String {
    const HEX: &[u8; 16] = b"0123456789ABCDEF";
    let mut out = String::with_capacity(segment.len());
    for &byte in segment.as_bytes() {
        if byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'.' | b'_' | b'~' | b'@') {
            out.push(byte as char);
        } else {
            out.push('%');
            out.push(HEX[(byte >> 4) as usize] as char);
            out.push(HEX[(byte & 0x0f) as usize] as char);
        }
    }
    out
}

fn vertex_stream_url(base_url: &str, project: &str, location: &str, publisher: &str, model: &str) -> String {
    let path = format!(
        "/projects/{}/locations/{}/publishers/{}/models/{}:streamGenerateContent?alt=sse",
        encode_vertex_model_segment(project),
        encode_vertex_model_segment(location),
        encode_vertex_model_segment(publisher),
        encode_vertex_model_segment(model)
    );
    join_base_path(base_url, &path)
}

fn vertex_models_url(base_url: &str, project: &str, location: &str, publisher: &str) -> String {
    let path = format!(
        "/projects/{}/locations/{}/publishers/{}/models",
        encode_vertex_model_segment(project),
        encode_vertex_model_segment(location),
        encode_vertex_model_segment(publisher)
    );
    join_base_path(base_url, &path)
}

fn vertex_publisher_model_from_name(name: &str) -> Option<(String, String)> {
    let name = name.trim().trim_start_matches('/');
    if let Some(index) = name.find("/publishers/") {
        let rest = &name[index + "/publishers/".len()..];
        if let Some((publisher, model)) = rest.split_once("/models/") {
            if !publisher.is_empty() && !model.is_empty() {
                return Some((publisher.to_owned(), model.to_owned()));
            }
        }
    }
    if let Some(rest) = name.strip_prefix("publishers/") {
        if let Some((publisher, model)) = rest.split_once("/models/") {
            if !publisher.is_empty() && !model.is_empty() {
                return Some((publisher.to_owned(), model.to_owned()));
            }
        }
    }
    if let Some((publisher, model)) = name.split_once("/models/") {
        if !publisher.is_empty() && !model.is_empty() && !publisher.contains('/') {
            return Some((publisher.to_owned(), model.to_owned()));
        }
    }
    if let Some(model) = name.strip_prefix("models/") {
        if !model.is_empty() {
            return Some((VERTEX_DEFAULT_PUBLISHER.to_owned(), model.to_owned()));
        }
    }
    if let Some((publisher, model)) = name.split_once('/') {
        if !publisher.is_empty() && !model.is_empty() {
            return Some((publisher.to_owned(), model.to_owned()));
        }
    }
    if name.is_empty() {
        None
    } else {
        Some((VERTEX_DEFAULT_PUBLISHER.to_owned(), name.to_owned()))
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
    "region",
    "credentials",
    "auth",
    "profile",
    "project",
    "project_id",
    "projectId",
    "location",
    "publisher",
    "tokenURI",
    "tokenUri",
    "tokenURL",
    "tokenUrl",
    "metadataServer",
    "serviceAccount",
    "credentialsFile",
    "endpoint",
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
    "region",
    "credentials",
    "auth",
    "profile",
    "project",
    "project_id",
    "projectId",
    "location",
    "publisher",
    "tokenURI",
    "tokenUri",
    "tokenURL",
    "tokenUrl",
    "metadataServer",
    "serviceAccount",
    "credentialsFile",
    "endpoint",
];

/// Bedrock Converse body keys managed by [`build_bedrock_body`]; values for
/// these in `model.settings` never leak into `inferenceConfig`.
const BEDROCK_MANAGED_BODY_KEYS: &[&str] = &[
    "modelId",
    "model",
    "messages",
    "system",
    "stream",
    "stream_options",
    "tools",
    "toolConfig",
    "inferenceConfig",
    "additionalModelRequestFields",
    "serviceTier",
    "guardrailConfig",
    "outputConfig",
    "requestMetadata",
    "toolChoice",
    "tool_choice",
];

/// A config-defined provider speaking chat completions, Anthropic Messages,
/// Google Gemini, Azure chat completions, or Bedrock Converse.
#[derive(Clone)]
pub struct ConfigProvider {
    pub id: String,
    pub client: reqwest::Client,
    pub api_key: Option<String>,
    pub base_url: String,
    pub headers: BTreeMap<String, String>,
    pub transport: Transport,
    /// Explicit `integrationID` from config; when absent the provider id is
    /// the integration id (upstream `provider.integrationID ?? provider.id`).
    pub integration_id: Option<String>,
    /// `settings.timeout`, in milliseconds (see [`TimeoutSetting`]).
    pub timeout: Option<Duration>,
    /// Azure `api-version` query value; unused by other transports.
    pub api_version: Option<String>,
    /// AWS region for Bedrock host/SigV4 scope; unused by other transports.
    pub region: String,
    /// Static AWS credentials from Bedrock settings; env credentials are used
    /// when absent.
    pub bedrock_credentials: Option<BedrockCredentials>,
    /// `settings.auth` (`auto`/`bearer`/`sigv4`) for Bedrock transports.
    bedrock_auth_mode: BedrockAuthMode,
    /// Explicit `apiKey: false`: send no credential and leave `authorization` to caller headers.
    bedrock_no_auth: bool,
    /// An explicit `auth` setting was provided (rejected with `apiKey: false`).
    bedrock_auth_explicit: bool,
    /// Google Cloud project for Vertex AI publisher URLs.
    pub vertex_project: Option<String>,
    /// Google Cloud location/region for Vertex AI publisher URLs.
    pub vertex_location: String,
    /// Default Vertex AI publisher (normally `google`).
    pub vertex_publisher: String,
    /// Vertex AI credential source + OAuth token cache.
    vertex_auth: Option<VertexAuthContext>,
    pub retry: crate::providers::RetryPolicy,
    /// Instance-local override set by
    /// [`ConfigProvider::set_integration_credential`].
    integration_credential: Arc<RwLock<Option<String>>>,
    /// Whether this provider consults the process-wide active credential map
    /// populated by `Registry::apply_active_credentials`. On for
    /// `from_config`/registry paths; off for direct test `new` constructors
    /// unless they opt in.
    registry_credentials: bool,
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
            integration_id: None,
            timeout: None,
            api_version: None,
            region: bedrock_region_from_env(false),
            bedrock_credentials: None,
            bedrock_auth_mode: BedrockAuthMode::Auto,
            bedrock_no_auth: false,
            bedrock_auth_explicit: false,
            vertex_project: None,
            vertex_location: VERTEX_DEFAULT_LOCATION.to_owned(),
            vertex_publisher: VERTEX_DEFAULT_PUBLISHER.to_owned(),
            vertex_auth: None,
            retry: crate::providers::RetryPolicy::from_env(),
            integration_credential: Arc::new(RwLock::new(None)),
            registry_credentials: false,
        }
    }

    /// Opt this provider into process-wide DB-derived active credentials.
    /// The integration id is explicit `integrationID` when configured, else
    /// this provider's `id`.
    #[must_use]
    #[allow(dead_code)]
    pub fn with_registry_credentials(mut self) -> Self {
        self.registry_credentials = true;
        self
    }

    /// Set or clear an instance-local credential override. `None` clears the
    /// override so the provider falls back to registry credentials / its
    /// configured `apiKey`.
    #[allow(dead_code)]
    pub fn set_integration_credential(&self, key: Option<String>) {
        let mut guard = self.integration_credential.write().unwrap_or_else(|poisoned| poisoned.into_inner());
        *guard = key.filter(|key| !key.is_empty());
    }

    /// Effective integration id: configured `integrationID` when present,
    /// otherwise the provider id.
    #[must_use]
    pub fn integration_id(&self) -> &str {
        self.integration_id.as_deref().filter(|id| !id.is_empty()).unwrap_or(&self.id)
    }

    /// Request-time API key: instance override, then active credential for
    /// the provider's integration, then configured/env `apiKey`.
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
            if let Some(key) = crate::providers::integration_credential_key(self.integration_id()) {
                return Some(key);
            }
        }
        self.api_key.as_deref().filter(|key| !key.is_empty()).map(ToOwned::to_owned)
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

    /// Build headers for OpenAI-compatible audio media requests from the
    /// provider/model config, including bearer (or Azure `api-key`) auth.
    fn media_headers(&self, model: &ModelInfo) -> anyhow::Result<Vec<(String, String)>> {
        match self.transport {
            Transport::ChatCompletions | Transport::AzureChatCompletions => {}
            _ => anyhow::bail!("config provider {} does not support audio media for this transport", self.id),
        }
        let mut headers: Vec<(String, String)> = self.headers.iter().map(|(name, value)| (name.clone(), value.clone())).collect();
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
        if let Some(key) = self.resolved_api_key().filter(|key| !key.trim().is_empty()) {
            match self.transport {
                Transport::ChatCompletions => {
                    if !has_header(&headers, "Authorization") {
                        push_header(&mut headers, "Authorization", &format!("Bearer {key}"));
                    }
                }
                Transport::AzureChatCompletions => {
                    if !has_header(&headers, "api-key") {
                        push_header(&mut headers, "api-key", &key);
                    }
                }
                _ => {}
            }
        }
        Ok(headers)
    }

    /// POST an audio media payload with the provider's timeout/retry policy
    /// and map non-2xx responses into provider errors.
    async fn media_post(
        &self,
        model: &ModelInfo,
        url: &str,
        headers: &[(String, String)],
        content_type: &str,
        body: Vec<u8>,
    ) -> anyhow::Result<reqwest::Response> {
        // Caller headers override the JSON content-type, but a multipart body
        // must keep the generated boundary.
        let multipart = content_type.starts_with("multipart/");
        let caller_content_type = !multipart && has_header(headers, "content-type");
        let filtered: Vec<(String, String)>;
        let applied_headers: &[(String, String)] = if multipart {
            filtered = headers
                .iter()
                .filter(|(name, _)| !name.eq_ignore_ascii_case("content-type"))
                .cloned()
                .collect();
            &filtered
        } else {
            headers
        };
        let send = crate::providers::with_retry(&self.retry, || {
            let mut request = apply_headers(self.client.post(url), applied_headers);
            if multipart {
                request = request.header("content-type", content_type);
            } else if !caller_content_type {
                request = request.header("content-type", content_type);
            }
            let request = request.body(body.clone());
            request.send()
        });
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
        Ok(response)
    }

    /// Resolve AWS auth at request time. `settings.auth` selects `auto`
    /// (configured key / AWS bearer env wins, else SigV4), `bearer` (key
    /// required) or `sigv4` (credentials required, configured key ignored).
    fn resolve_bedrock_auth(&self) -> anyhow::Result<BedrockAuth> {
        let is_mantle = self.transport == Transport::BedrockMantle;
        let label = if is_mantle { "config bedrock mantle" } else { "config bedrock" };
        if self.bedrock_no_auth {
            if self.bedrock_auth_explicit {
                anyhow::bail!("Amazon Bedrock auth cannot be combined with apiKey: false");
            }
            return Ok(BedrockAuth::NoAuth);
        }
        let bearer_token = || {
            self.resolved_api_key()
                .as_deref()
                .map(str::trim)
                .filter(|key| !key.is_empty())
                .map(ToOwned::to_owned)
                .or_else(|| is_mantle.then(|| env_nonempty("BEDROCK_MANTLE_API_KEY")).flatten())
                .or_else(|| env_nonempty("AWS_BEARER_TOKEN_BEDROCK"))
        };
        match &self.bedrock_auth_mode {
            BedrockAuthMode::Auto => {
                if let Some(token) = bearer_token() {
                    Ok(BedrockAuth::Bearer(token))
                } else {
                    Ok(BedrockAuth::SigV4(self.sigv4_credentials(label)?))
                }
            }
            BedrockAuthMode::Bearer => {
                let token = bearer_token().ok_or_else(|| {
                    anyhow::anyhow!(
                        "{label}: settings.auth=bearer but no Bedrock API key is configured: set settings.apiKey, BEDROCK_MANTLE_API_KEY, or AWS_BEARER_TOKEN_BEDROCK"
                    )
                })?;
                Ok(BedrockAuth::Bearer(token))
            }
            BedrockAuthMode::SigV4 => Ok(BedrockAuth::SigV4(self.sigv4_credentials(label)?)),
            BedrockAuthMode::Invalid(message) => anyhow::bail!("{label}: {message}"),
        }
    }

    fn sigv4_credentials(&self, label: &str) -> anyhow::Result<BedrockCredentials> {
        if let Some(credentials) = &self.bedrock_credentials {
            return Ok(credentials.clone());
        }
        let access_key_id = env_nonempty("AWS_ACCESS_KEY_ID").ok_or_else(|| {
            anyhow::anyhow!(
                "{label}: AWS credentials missing: set AWS_ACCESS_KEY_ID/AWS_SECRET_ACCESS_KEY, configure settings.apiKey for bearer auth, or configure settings.credentials"
            )
        })?;
        let secret_access_key =
            env_nonempty("AWS_SECRET_ACCESS_KEY").ok_or_else(|| anyhow::anyhow!("{label}: AWS_SECRET_ACCESS_KEY is not set"))?;
        let session_token = env_nonempty("AWS_SESSION_TOKEN");
        Ok(BedrockCredentials {
            access_key_id,
            secret_access_key,
            session_token,
        })
    }

    async fn vertex_access_token(&self) -> anyhow::Result<String> {
        let auth = self
            .vertex_auth
            .as_ref()
            .ok_or_else(|| anyhow::anyhow!("google-vertex: provider was not configured with Vertex auth"))?;
        auth.access_token(&self.client).await
    }

    fn require_vertex_project(&self) -> anyhow::Result<String> {
        self.vertex_project
            .as_deref()
            .map(str::trim)
            .filter(|project| !project.is_empty())
            .map(ToOwned::to_owned)
            .or_else(|| {
                [
                    "GOOGLE_CLOUD_PROJECT",
                    "GCLOUD_PROJECT",
                    "GOOGLE_PROJECT_ID",
                    "VERTEX_PROJECT",
                    "VERTEX_PROJECT_ID",
                ]
                .iter()
                .find_map(|name| env_nonempty(name))
            })
            .ok_or_else(|| anyhow::anyhow!("google-vertex project is not configured: set settings.project or GOOGLE_CLOUD_PROJECT"))
    }

    async fn resolve_vertex_project(&self) -> anyhow::Result<String> {
        if let Ok(project) = self.require_vertex_project() {
            return Ok(project);
        }
        let metadata = self
            .vertex_auth
            .as_ref()
            .and_then(|auth| auth.metadata_base())
            .map(ToOwned::to_owned);
        if let Some(base) = metadata {
            match fetch_vertex_metadata_project(&self.client, &base).await {
                Ok(project) => return Ok(project),
                Err(error) => {
                    return Err(anyhow::anyhow!(
                        "google-vertex project is not configured: set settings.project or GOOGLE_CLOUD_PROJECT ({error})"
                    ));
                }
            }
        }
        self.require_vertex_project()
    }

    fn vertex_location_value(&self) -> String {
        let location = self.vertex_location.trim();
        if location.is_empty() {
            configured_vertex_location(&Value::Null, &Map::new())
        } else {
            location.to_owned()
        }
    }

    fn vertex_publisher_value(&self) -> &str {
        let publisher = self.vertex_publisher.trim();
        if publisher.is_empty() {
            VERTEX_DEFAULT_PUBLISHER
        } else {
            publisher
        }
    }

    fn aws_sigv4_service(&self) -> &'static str {
        if self.transport == Transport::BedrockMantle {
            let runtime_host = reqwest::Url::parse(&self.base_url)
                .ok()
                .and_then(|url| url.host_str().map(str::to_ascii_lowercase))
                .is_some_and(|host| host.contains("bedrock-runtime"));
            if runtime_host {
                BEDROCK_SIGV4_SERVICE
            } else {
                BEDROCK_MANTLE_SIGV4_SERVICE
            }
        } else {
            BEDROCK_SIGV4_SERVICE
        }
    }

    /// Build a provider from one `providers.<id>` (or legacy
    /// `provider.<id>`) entry. Returns `None` when the entry does not
    /// qualify for generic dispatch: it has an unsupported package, or it
    /// has no usable `baseURL` and no transport default. Packages containing
    /// `vertex` select [`Transport::GoogleVertex`], `mantle` selects
    /// [`Transport::BedrockMantle`], `bedrock` selects [`Transport::Bedrock`],
    /// `anthropic` selects [`Transport::AnthropicMessages`], non-Vertex
    /// `google` selects [`Transport::GoogleGenerateContent`], `azure` selects
    /// [`Transport::AzureChatCompletions`], and `openai-compatible` (or no
    /// package) keeps chat completions. Package-less ids `google-vertex`,
    /// `google-vertex-anthropic`, `amazon-bedrock`/`bedrock`, and
    /// `bedrock-mantle`/`amazon-bedrock-mantle` select their transports too.
    #[must_use]
    pub fn from_config(id: &str, raw: &Value) -> Option<Self> {
        if id.is_empty() || !raw.is_object() {
            return None;
        }
        let settings = entry_settings(raw);
        let builtin_vercel = is_vercel_provider_id(id);
        let builtin_refuseless = is_refuseless_provider_id(id);
        let package = configured_package(raw, &settings).or_else(|| builtin_package_for_id(id).map(str::to_owned));
        let mut transport = match package.as_deref() {
            Some(package) => Transport::from_package(Some(package))?,
            None if builtin_vercel => Transport::VercelGateway,
            None if is_bedrock_mantle_provider_id(id) => Transport::BedrockMantle,
            None if is_google_vertex_provider_id(id) => Transport::GoogleVertex,
            None if is_bedrock_provider_id(id) => Transport::Bedrock,
            None => Transport::ChatCompletions,
        };
        if transport == Transport::Bedrock && is_mantle_endpoint_setting(raw, &settings) {
            transport = Transport::BedrockMantle;
        }
        let is_vertex = transport == Transport::GoogleVertex;
        let is_bedrock = transport == Transport::Bedrock;
        let is_mantle = transport == Transport::BedrockMantle;
        let is_aws = transport.is_aws_bedrock();
        let vertex = is_vertex.then(|| configured_vertex_settings(raw, &settings));
        let region = if is_aws {
            configured_bedrock_region(raw, &settings, is_mantle)
        } else {
            String::new()
        };
        let base_url = configured_base_url(raw, &settings)
            .or_else(|| {
                is_vertex
                    .then(|| credential_env_base(&["GOOGLE_VERTEX_BASE_URL", "VERTEX_BASE_URL"]))
                    .flatten()
            })
            .or_else(|| {
                is_mantle
                    .then(|| credential_env_base(&["AWS_BEDROCK_BASE_URL", "BEDROCK_MANTLE_API_BASE", "BEDROCK_MANTLE_BASE_URL"]))
                    .flatten()
            })
            .or_else(|| builtin_base_url_env(id))
            .or_else(|| transport.default_base_url().map(ToOwned::to_owned))
            .or_else(|| builtin_refuseless.then(|| REFUSELESS_BASE_URL.to_owned()))
            .or_else(|| vertex.as_ref().map(|vertex| vertex_default_base_url(&vertex.location)))
            .or_else(|| is_mantle.then(|| mantle_default_base_url(&region)))
            .or_else(|| is_bedrock.then(|| bedrock_default_base_url(&region)))?;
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
        let api_key = if is_aws {
            configured_bedrock_api_key(raw, &settings)
        } else {
            configured_api_key(raw, &settings).or_else(|| builtin_env_api_key(id))
        };
        let mut provider = Self::new(id, base_url, api_key, configured_headers(raw, &settings)).with_transport(transport);
        provider.integration_id = raw
            .get("integrationID")
            .or_else(|| raw.get("integrationId"))
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|id| !id.is_empty())
            .map(ToOwned::to_owned)
            .or_else(|| {
                setting_str(&settings, &["integrationID", "integrationId"])
                    .map(str::trim)
                    .filter(|id| !id.is_empty())
                    .map(ToOwned::to_owned)
            })
            .or_else(|| builtin_vercel.then(|| "vercel".to_owned()))
            .or_else(|| builtin_refuseless.then(|| "refuseless".to_owned()));
        provider.registry_credentials = true;
        provider.timeout = timeout;
        provider.api_version = api_version;
        if let Some(vertex) = vertex {
            provider.vertex_project = vertex.project;
            provider.vertex_location = vertex.location;
            provider.vertex_publisher = vertex.publisher;
            provider.vertex_auth = Some(vertex.auth);
        }
        if is_aws {
            provider.region = region;
            provider.bedrock_credentials = configured_bedrock_credentials(raw, &settings);
            provider.bedrock_auth_mode = configured_bedrock_auth_mode(raw, &settings);
            provider.bedrock_no_auth = configured_bedrock_api_key_disabled(raw, &settings);
            provider.bedrock_auth_explicit = configured_bedrock_auth_explicit(raw, &settings);
        }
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

/// One config provider eligible for model discovery.
struct DiscoveryTarget {
    id: String,
    provider: ConfigProvider,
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
    let provider = ConfigProvider::from_config(id, raw)?;
    // Bedrock Converse has no `GET /models` endpoint on the runtime host;
    // configured models are catalogued from config definitions instead.
    // Bedrock Mantle exposes an OpenAI-compatible `/models` route and is a
    // discovery target. Built-in Vercel and Refuseless catalogs come from the
    // bundled/live model catalog, so skip config-time `/models` discovery.
    if provider.transport == Transport::Bedrock || is_vercel_provider_id(id) || is_refuseless_provider_id(id) {
        return None;
    }
    Some(DiscoveryTarget {
        id: id.to_owned(),
        provider,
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

fn configured_bedrock_region(raw: &Value, settings: &Map<String, Value>, is_mantle: bool) -> String {
    for candidate in [setting_str(settings, &["region"]), raw.get("region").and_then(Value::as_str)]
        .into_iter()
        .flatten()
    {
        let expanded = expand_env_templates(candidate.trim());
        let region = expanded.trim();
        if !region.is_empty() && !region.contains("{env:") && !region.contains("${") {
            return region.to_owned();
        }
    }
    // `settings.credentials.region` / `raw.credentials.region` are accepted
    // below an explicit `settings.region` / `raw.region` override.
    for source in [
        setting_json(settings, &["credentials"]),
        raw.get("credentials"),
        raw.get("options").and_then(|options| options.get("credentials")),
    ]
    .into_iter()
    .flatten()
    .filter_map(Value::as_object)
    {
        let region = ["region", "awsRegion", "aws_region", "regionName", "region_name"]
            .iter()
            .find_map(|key| {
                source
                    .iter()
                    .find(|(existing, _)| existing.eq_ignore_ascii_case(key))
                    .and_then(|(_, value)| value.as_str())
            });
        if let Some(region) = region {
            let expanded = expand_env_templates(region.trim());
            let region = expanded.trim();
            if !region.is_empty() && !region.contains("{env:") && !region.contains("${") {
                return region.to_owned();
            }
        }
    }
    bedrock_region_from_env(is_mantle)
}

fn bedrock_region_from_env(is_mantle: bool) -> String {
    let names: &[&str] = if is_mantle {
        &["BEDROCK_MANTLE_REGION", "AWS_REGION_NAME", "AWS_REGION", "AWS_DEFAULT_REGION"]
    } else {
        &["AWS_REGION", "AWS_REGION_NAME", "AWS_DEFAULT_REGION"]
    };
    for name in names {
        if let Some(region) = env_nonempty(name) {
            return region;
        }
    }
    BEDROCK_DEFAULT_REGION.to_owned()
}

fn env_nonempty(name: &str) -> Option<String> {
    std::env::var(name)
        .ok()
        .map(|value| value.trim().to_owned())
        .filter(|value| !value.is_empty())
}

fn configured_bedrock_credentials(raw: &Value, settings: &Map<String, Value>) -> Option<BedrockCredentials> {
    let credential_objects: Vec<&Map<String, Value>> = [
        setting_json(settings, &["credentials"]).and_then(Value::as_object),
        raw.get("credentials").and_then(Value::as_object),
        raw.get("options")
            .and_then(|options| options.get("credentials"))
            .and_then(Value::as_object),
    ]
    .into_iter()
    .flatten()
    .collect();
    let lookup = |keys: &[&str]| -> Option<String> {
        let from_object = credential_objects.iter().find_map(|object| {
            keys.iter().find_map(|key| {
                object
                    .iter()
                    .find(|(existing, _)| existing.eq_ignore_ascii_case(key))
                    .and_then(|(_, value)| value.as_str())
            })
        });
        let from_settings = setting_str(settings, keys);
        let from_raw = keys.iter().find_map(|key| raw.get(*key).and_then(Value::as_str));
        from_object.or(from_settings).or(from_raw).and_then(secret_value)
    };
    let access_key_id = lookup(&["accessKeyId", "access_key_id", "accessKeyID", "aws_access_key_id"])?;
    let secret_access_key = lookup(&["secretAccessKey", "secret_access_key", "aws_secret_access_key"])?;
    let session_token = lookup(&["sessionToken", "session_token", "aws_session_token"]);
    Some(BedrockCredentials {
        access_key_id,
        secret_access_key,
        session_token,
    })
}

fn bedrock_default_base_url(region: &str) -> String {
    format!("https://bedrock-runtime.{region}.amazonaws.com")
}

/// AWS Converse streaming URL for `base_url` and one model id. The model id
/// is a single path segment (inference-profile prefixes like `us.`/`global.`
/// and `:` version suffixes stay in the id) and is percent-encoded to match
/// the upstream `/model/{encodeURIComponent(modelId)}/converse-stream` route.
fn bedrock_converse_url(base_url: &str, model_id: &str) -> String {
    join_base_path(
        base_url,
        &format!("/model/{}/converse-stream", percent_encode_path_segment(model_id)),
    )
}

async fn discover_provider_models(client: &reqwest::Client, target: &DiscoveryTarget) -> Vec<ModelInfo> {
    let provider = &target.provider;
    let package = target.package.as_deref();
    let transport = provider.transport;
    let result = tokio::time::timeout(DISCOVERY_TIMEOUT, async {
        let mut headers: Vec<(String, String)> = provider.headers.iter().map(|(name, value)| (name.clone(), value.clone())).collect();
        let url = match transport {
            Transport::GoogleVertex => {
                let project = provider.resolve_vertex_project().await?;
                let location = provider.vertex_location_value();
                let publisher = provider.vertex_publisher_value().to_owned();
                if !has_header(&headers, "Authorization") {
                    let token = provider.vertex_access_token().await?;
                    push_header(&mut headers, "Authorization", &format!("Bearer {token}"));
                }
                vertex_models_url(&provider.base_url, &project, &location, &publisher)
            }
            Transport::BedrockMantle => {
                let url = join_base_path(&provider.base_url, MODELS_PATH);
                match provider.resolve_bedrock_auth()? {
                    BedrockAuth::Bearer(token) => {
                        if !has_header(&headers, "Authorization") {
                            push_header(&mut headers, "Authorization", &format!("Bearer {token}"));
                        }
                    }
                    BedrockAuth::SigV4(credentials) => {
                        let region = if provider.region.trim().is_empty() {
                            bedrock_region_from_env(true)
                        } else {
                            provider.region.clone()
                        };
                        let datetime = current_amz_datetime();
                        let signed = sign_aws_sigv4(
                            "GET",
                            &url,
                            &headers,
                            &[],
                            &credentials,
                            &region,
                            provider.aws_sigv4_service(),
                            &datetime,
                        )?;
                        headers = signed.headers;
                    }
                    BedrockAuth::NoAuth => {}
                }
                url
            }
            _ => {
                let url = join_base_path(&provider.base_url, MODELS_PATH);
                if let Some(key) = provider.resolved_api_key().filter(|key| !key.trim().is_empty()) {
                    if package.is_some_and(is_google_package) {
                        if !has_header(&headers, "x-goog-api-key") {
                            push_header(&mut headers, "x-goog-api-key", &key);
                        }
                    } else if package.is_some_and(is_azure_package) {
                        if !has_header(&headers, "api-key") {
                            push_header(&mut headers, "api-key", &key);
                        }
                    } else if !has_header(&headers, "Authorization") {
                        push_header(&mut headers, "Authorization", &format!("Bearer {key}"));
                    }
                }
                url
            }
        };
        let request = apply_headers(client.get(&url).header(reqwest::header::ACCEPT, "application/json"), &headers);
        let response = request.send().await.context("discovery request failed")?;
        let status = response.status();
        if !status.is_success() {
            anyhow::bail!("discovery request failed with status {status}");
        }
        response.json::<Value>().await.context("discovery response was not valid JSON")
    })
    .await;
    match result {
        Ok(Ok(value)) => {
            if transport == Transport::GoogleVertex {
                parse_vertex_discovered_models(&target.id, package, &value)
            } else {
                parse_discovered_models(&target.id, package, &value)
            }
        }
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

fn parse_vertex_discovered_models(provider_id: &str, package: Option<&str>, value: &Value) -> Vec<ModelInfo> {
    let items = value
        .get("models")
        .and_then(Value::as_array)
        .or_else(|| value.get("data").and_then(Value::as_array))
        .or_else(|| value.as_array())
        .map(Vec::as_slice)
        .unwrap_or_default();
    let mut models: Vec<ModelInfo> = Vec::new();
    for item in items {
        if !item.is_object() {
            continue;
        }
        let Some(raw_name) = item
            .get("name")
            .or_else(|| item.get("id"))
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|name| !name.is_empty())
        else {
            continue;
        };
        let Some((publisher, model_name)) = vertex_publisher_model_from_name(raw_name) else {
            continue;
        };
        let id = if publisher == VERTEX_DEFAULT_PUBLISHER {
            model_name
        } else {
            format!("{publisher}/{model_name}")
        };
        if models.iter().any(|model| model.id == id) {
            continue;
        }
        let name = item
            .get("displayName")
            .or_else(|| item.get("display_name"))
            .and_then(Value::as_str)
            .filter(|name| !name.is_empty())
            .map(ToOwned::to_owned);
        let mut model = discovered_model(provider_id, package, id, name);
        model.settings = json!({"publisher": publisher}).into();
        models.push(model);
    }
    models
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

fn is_aws_credential_env(name: &str) -> bool {
    matches!(
        name,
        "AWS_ACCESS_KEY_ID"
            | "AWS_SECRET_ACCESS_KEY"
            | "AWS_SESSION_TOKEN"
            | "AWS_REGION"
            | "AWS_DEFAULT_REGION"
            | "AWS_PROFILE"
            | "AWS_BEARER_TOKEN_BEDROCK"
    )
}

/// Bedrock bearer key resolution mirrors [`configured_api_key`] but never
/// mistakes an `env` entry naming an AWS signing variable for a bearer token.
fn configured_bedrock_api_key(raw: &Value, settings: &Map<String, Value>) -> Option<String> {
    for key in ["apiKey", "api_key"] {
        let value = setting_str(settings, &[key]).or_else(|| raw.get(key).and_then(Value::as_str));
        if let Some(value) = value.and_then(secret_value) {
            return Some(value);
        }
    }
    for name in provider_env_names(raw) {
        if is_aws_credential_env(&name) {
            continue;
        }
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

fn openai_audio_format(mime: &str) -> String {
    let lower = mime.to_ascii_lowercase();
    let subtype = lower
        .strip_prefix("audio/")
        .unwrap_or("")
        .split(';')
        .next()
        .unwrap_or("")
        .trim()
        .trim_start_matches("x-");
    match subtype {
        "mpeg" => "mp3".to_string(),
        "wave" | "vnd.wave" => "wav".to_string(),
        other if !other.is_empty() => other.to_string(),
        _ => "wav".to_string(),
    }
}

fn openai_media_part_owned(media: crate::providers::ContentMedia) -> Option<Value> {
    let crate::providers::ContentMedia { mime, data, name } = media;
    let bare = mime.split(';').next().unwrap_or("").trim().to_ascii_lowercase();
    if bare.starts_with("audio/") {
        let mut audio = Map::new();
        audio.insert("data".to_string(), Value::String(data));
        audio.insert("format".to_string(), Value::String(openai_audio_format(&bare)));
        let mut part = Map::new();
        part.insert("type".to_string(), Value::String("input_audio".to_string()));
        part.insert("input_audio".to_string(), Value::Object(audio));
        return Some(Value::Object(part));
    }
    let is_pdf = bare == "application/pdf";
    let is_video = bare.starts_with("video/");
    let is_image = bare.starts_with("image/");
    if !is_pdf && !is_video && !is_image {
        return None;
    }
    let mut data_url = String::with_capacity("data:;base64,".len() + bare.len() + data.len());
    data_url.push_str("data:");
    data_url.push_str(&bare);
    data_url.push_str(";base64,");
    data_url.push_str(&data);
    drop(data);
    let mut part = Map::new();
    if is_pdf {
        let mut file = Map::new();
        file.insert(
            "filename".to_string(),
            Value::String(name.unwrap_or_else(|| "document.pdf".to_string())),
        );
        file.insert("file_data".to_string(), Value::String(data_url));
        part.insert("type".to_string(), Value::String("file".to_string()));
        part.insert("file".to_string(), Value::Object(file));
        return Some(Value::Object(part));
    }
    let (kind, key) = if is_video {
        ("video_url", "video_url")
    } else {
        ("image_url", "image_url")
    };
    let mut wrapper = Map::new();
    wrapper.insert("url".to_string(), Value::String(data_url));
    part.insert("type".to_string(), Value::String(kind.to_string()));
    part.insert(key.to_string(), Value::Object(wrapper));
    Some(Value::Object(part))
}

fn openai_text_part_value(text: &str) -> Value {
    let mut part = Map::new();
    part.insert("type".to_string(), Value::String("text".to_string()));
    part.insert("text".to_string(), Value::String(text.to_owned()));
    Value::Object(part)
}

/// Lower canonical internal media parts (and already-lowered OpenAI content
/// parts) for Chat Completions into the wire JSON array. Tool-result media is
/// hoisted into a trailing `user` attachment message, mirroring upstream
/// `openai-chat.ts` `lowerToolMessages`/`flushAttachments`.
/// Lower one owned chat message into its OpenAI wire message (if any) and
/// any tool-media attachment parts that must be flushed into the trailing
/// user attachment message.
fn lower_openai_single_message_owned(
    message: ChatMessage,
    customs: &crate::providers::freeform::CustomTools,
) -> (Option<Value>, Vec<Value>) {
    use crate::providers::{media_part_data_owned, media_part_meta, openai_compatible_message_from_parts};
    let ChatMessage {
        role,
        content,
        tool_calls,
        tool_call_id,
        name,
    } = message;
    if role == "tool" {
        let mut attachments = Vec::new();
        let main = match content {
            Some(Value::Array(parts)) => {
                let has_media = parts.iter().any(|part| media_part_meta(part).is_some());
                if has_media {
                    let mut text_buf = String::new();
                    let mut any_text = false;
                    for item in parts {
                        if media_part_meta(&item).is_some() {
                            let Some(media) = media_part_data_owned(item) else {
                                continue;
                            };
                            let media_name = media.name.clone();
                            let Some(lowered) = openai_media_part_owned(media) else {
                                continue;
                            };
                            if let Some(name) = media_name.as_deref().filter(|name| !name.is_empty())
                                && lowered.get("type").and_then(Value::as_str) != Some("file")
                            {
                                attachments.push(openai_text_part_value(name));
                            }
                            attachments.push(lowered);
                        } else if let Some(text) = item.get("text").and_then(Value::as_str).or_else(|| item.as_str()) {
                            if any_text {
                                text_buf.push('\n');
                            }
                            text_buf.push_str(text);
                            any_text = true;
                        }
                    }
                    Some(openai_compatible_message_from_parts(
                        role,
                        Some(Value::String(text_buf)),
                        tool_calls,
                        tool_call_id,
                        name,
                        customs,
                    ))
                } else {
                    let mut text_buf = String::new();
                    let mut first = true;
                    for item in &parts {
                        if let Some(text) = item.as_str().or_else(|| item.get("text").and_then(Value::as_str)) {
                            if !first {
                                text_buf.push('\n');
                            }
                            first = false;
                            text_buf.push_str(text);
                        }
                    }
                    drop(parts);
                    Some(openai_compatible_message_from_parts(
                        role,
                        Some(Value::String(text_buf)),
                        tool_calls,
                        tool_call_id,
                        name,
                        customs,
                    ))
                }
            }
            other => Some(openai_compatible_message_from_parts(
                role,
                other,
                tool_calls,
                tool_call_id,
                name,
                customs,
            )),
        };
        return (main, attachments);
    }
    if role == "user" {
        if let Some(Value::Array(parts)) = content {
            let has_cache_control = parts.iter().any(|part| part.get("cache_control").is_some());
            let contains_media = parts.iter().any(|part| media_part_meta(part).is_some());
            if !contains_media && !has_cache_control {
                let mut joined = String::new();
                for part in &parts {
                    let text = part.as_str().or_else(|| part.get("text").and_then(Value::as_str)).unwrap_or("");
                    if !text.is_empty() {
                        joined.push_str(text);
                    }
                }
                drop(parts);
                return (
                    Some(openai_compatible_message_from_parts(
                        role,
                        Some(Value::String(joined)),
                        tool_calls,
                        tool_call_id,
                        name,
                        customs,
                    )),
                    Vec::new(),
                );
            }
            if contains_media {
                let mut content: Vec<Value> = Vec::new();
                let mut all_text = !has_cache_control;
                for part in parts {
                    if media_part_meta(&part).is_some() {
                        let Some(media) = media_part_data_owned(part) else {
                            continue;
                        };
                        if let Some(lowered) = openai_media_part_owned(media) {
                            if lowered.get("type").and_then(Value::as_str) != Some("text") {
                                all_text = false;
                            }
                            content.push(lowered);
                        }
                        continue;
                    }
                    let text = part.as_str().or_else(|| part.get("text").and_then(Value::as_str)).unwrap_or("");
                    if !text.is_empty() {
                        if part.get("cache_control").is_some() {
                            all_text = false;
                        }
                        content.push(openai_text_part_value(text));
                    }
                }
                let content = if all_text {
                    Value::String(
                        content
                            .iter()
                            .filter_map(|part| part.get("text").and_then(Value::as_str))
                            .collect::<Vec<_>>()
                            .join(""),
                    )
                } else {
                    Value::Array(content)
                };
                return (
                    Some(openai_compatible_message_from_parts(
                        role,
                        Some(content),
                        tool_calls,
                        tool_call_id,
                        name,
                        customs,
                    )),
                    Vec::new(),
                );
            }
            return (
                Some(openai_compatible_message_from_parts(
                    role,
                    Some(Value::Array(parts)),
                    tool_calls,
                    tool_call_id,
                    name,
                    customs,
                )),
                Vec::new(),
            );
        }
    }
    (
        Some(openai_compatible_message_from_parts(
            role,
            content,
            tool_calls,
            tool_call_id,
            name,
            customs,
        )),
        Vec::new(),
    )
}

fn openai_chat_compatibility_bool(model: &ModelInfo, key: &str) -> Option<bool> {
    let settings = model.settings.as_object()?;
    let compatibility = settings
        .iter()
        .find(|(existing, _)| existing.eq_ignore_ascii_case("compatibility"))
        .and_then(|(_, value)| value.as_object())?;
    compatibility
        .iter()
        .find(|(existing, _)| existing.eq_ignore_ascii_case(key))
        .and_then(|(_, value)| value.as_bool())
}

fn openai_chat_compatibility_string(model: &ModelInfo, key: &str) -> Option<String> {
    let settings = model.settings.as_object()?;
    let compatibility = settings
        .iter()
        .find(|(existing, _)| existing.eq_ignore_ascii_case("compatibility"))
        .and_then(|(_, value)| value.as_object())?;
    compatibility
        .iter()
        .find(|(existing, _)| existing.eq_ignore_ascii_case(key))
        .and_then(|(_, value)| value.as_str())
        .map(str::to_owned)
}

fn openai_chat_requires_assistant_after_tool(model: &ModelInfo) -> bool {
    if let Some(value) = openai_chat_compatibility_bool(model, "requireAssistantAfterTool") {
        return value;
    }
    let id = model.model_id.to_ascii_lowercase();
    ["mistral", "devstral", "codestral", "pixtral", "mixtral"]
        .iter()
        .any(|family| id.contains(family))
}

fn openai_chat_supports_native_system_updates(model: &ModelInfo) -> bool {
    if let Some(value) = openai_chat_compatibility_bool(model, "supportsSystemUpdates") {
        return value;
    }
    model.capabilities.get("systemUpdates").and_then(Value::as_bool).unwrap_or(false)
}

fn escape_system_update_text(text: &str) -> String {
    text.replace('&', "&amp;").replace('<', "&lt;").replace('>', "&gt;")
}

fn wrapped_system_update_text(text: &str) -> String {
    format!("<system-update>\n{}\n</system-update>", escape_system_update_text(text))
}

fn openai_user_content_parts(content: Option<&Value>) -> Vec<Value> {
    match content {
        None | Some(Value::Null) => Vec::new(),
        Some(Value::String(text)) => vec![openai_text_part_value(text)],
        Some(Value::Array(parts)) => parts.clone(),
        Some(other) => vec![openai_text_part_value(&other.to_string())],
    }
}

fn openai_bridge_tools(out: &mut Vec<Value>, strict: bool) {
    if !strict {
        return;
    }
    let last_is_tool = out
        .last()
        .and_then(|message| message.get("role"))
        .and_then(Value::as_str)
        .is_some_and(|role| role.eq_ignore_ascii_case("tool"));
    if last_is_tool {
        out.push(json!({"role": "assistant", "content": "Done."}));
    }
}

fn openai_push_user(out: &mut Vec<Value>, next: Value, strict: bool) {
    let merge = strict
        && out
            .last()
            .and_then(|message| message.get("role"))
            .and_then(Value::as_str)
            .is_some_and(|role| role.eq_ignore_ascii_case("user"))
        && next
            .get("role")
            .and_then(Value::as_str)
            .is_some_and(|role| role.eq_ignore_ascii_case("user"));
    if !merge {
        out.push(next);
        return;
    }
    let Some(previous) = out.last_mut() else {
        out.push(next);
        return;
    };
    let previous_content = previous.get("content").cloned().unwrap_or(Value::Null);
    let next_content = next.get("content").cloned().unwrap_or(Value::Null);
    let merged = match (&previous_content, &next_content) {
        (Value::String(previous), Value::String(next)) => Value::String(format!("{previous}\n{next}")),
        _ => {
            let mut parts = openai_user_content_parts(Some(&previous_content));
            parts.extend(openai_user_content_parts(Some(&next_content)));
            Value::Array(parts)
        }
    };
    if let Some(object) = previous.as_object_mut() {
        object.insert("content".to_owned(), merged);
    }
}

fn flush_openai_attachments(
    out: &mut Vec<Value>,
    pending: &mut Vec<Value>,
    strict: bool,
    customs: &crate::providers::freeform::CustomTools,
) {
    if pending.is_empty() {
        return;
    }
    openai_bridge_tools(out, strict);
    out.push(crate::providers::openai_compatible_message_from_parts(
        "user".to_string(),
        Some(Value::Array(std::mem::take(pending))),
        None,
        None,
        None,
        customs,
    ));
}

fn flush_openai_system_updates(
    out: &mut Vec<Value>,
    pending_system: &mut Vec<Value>,
    pending_attachments: &mut Vec<Value>,
    strict: bool,
    customs: &crate::providers::freeform::CustomTools,
) {
    if pending_system.is_empty() {
        return;
    }
    flush_openai_attachments(out, pending_attachments, strict, customs);
    openai_bridge_tools(out, strict);
    out.extend(std::mem::take(pending_system));
}

fn append_openai_system_update(out: &mut Vec<Value>, wrapped: &str) {
    if let Some(last) = out.last_mut()
        && last
            .get("role")
            .and_then(Value::as_str)
            .is_some_and(|role| role.eq_ignore_ascii_case("user"))
        && let Some(object) = last.as_object_mut()
    {
        match object.get_mut("content") {
            Some(Value::String(existing)) => {
                if !existing.is_empty() {
                    existing.push('\n');
                }
                existing.push_str(wrapped);
                return;
            }
            Some(Value::Array(items)) => {
                items.push(openai_text_part_value(wrapped));
                return;
            }
            Some(Value::Null) | None => {
                object.insert("content".to_owned(), Value::String(wrapped.to_owned()));
                return;
            }
            _ => {}
        }
    }
    out.push(json!({"role": "user", "content": wrapped}));
}

fn openai_assistant_message_is_empty(message: &ChatMessage) -> bool {
    let has_calls = match message.tool_calls.as_ref() {
        Some(Value::Array(calls)) => !calls.is_empty(),
        Some(Value::Object(_)) => true,
        _ => false,
    };
    if has_calls {
        return false;
    }
    match message.content.as_ref() {
        None | Some(Value::Null) => true,
        Some(Value::Array(parts)) => parts.iter().all(|part| {
            if part.get("type").and_then(Value::as_str) == Some("reasoning") {
                return true;
            }
            part.as_str()
                .or_else(|| part.get("text").and_then(Value::as_str))
                .unwrap_or("")
                .trim()
                .is_empty()
        }),
        Some(Value::String(text)) => text.trim().is_empty(),
        Some(other) => other.to_string().trim().is_empty(),
    }
}

fn openai_tool_call_ids(tool_calls: Option<&Value>) -> Vec<String> {
    let mut ids = Vec::new();
    match tool_calls {
        Some(Value::Array(items)) => {
            for item in items {
                if let Some(id) = item
                    .get("id")
                    .or_else(|| item.get("call_id"))
                    .and_then(Value::as_str)
                    .filter(|id| !id.is_empty())
                {
                    ids.push(id.to_owned());
                }
            }
        }
        Some(Value::Object(_)) => {
            if let Some(id) = tool_calls
                .and_then(|value| value.get("id").or_else(|| value.get("call_id")))
                .and_then(Value::as_str)
                .filter(|id| !id.is_empty())
            {
                ids.push(id.to_owned());
            }
        }
        _ => {}
    }
    ids
}

fn lower_openai_chat_messages_value_owned(
    model: &ModelInfo,
    messages: Vec<ChatMessage>,
    customs: &crate::providers::freeform::CustomTools,
) -> anyhow::Result<Value> {
    let strict = openai_chat_requires_assistant_after_tool(model);
    let native_system_updates = openai_chat_supports_native_system_updates(model);
    let mut out: Vec<Value> = Vec::with_capacity(messages.len());
    let mut pending_attachments: Vec<Value> = Vec::new();
    let mut pending_system_updates: Vec<Value> = Vec::new();
    let mut pending_tool_calls: std::collections::HashSet<String> = std::collections::HashSet::new();
    let mut leading_system = true;
    for message in messages {
        let role = message.role.to_ascii_lowercase();
        if role == "system" && leading_system {
            let (main, attachments) = lower_openai_single_message_owned(message, customs);
            if let Some(main) = main {
                out.push(main);
            }
            pending_attachments.extend(attachments);
            continue;
        }
        leading_system = false;
        if role != "tool" && role != "system" {
            pending_tool_calls.clear();
            flush_openai_system_updates(&mut out, &mut pending_system_updates, &mut pending_attachments, strict, customs);
        }
        if role == "user" {
            openai_bridge_tools(&mut out, strict);
            let (main, attachments) = lower_openai_single_message_owned(message, customs);
            if let Some(main) = main {
                openai_push_user(&mut out, main, strict);
            }
            pending_attachments.extend(attachments);
            continue;
        }
        if role == "system" {
            let text = content_text(message.content.as_ref());
            if native_system_updates {
                let lowered = json!({"role": "system", "content": text});
                if pending_tool_calls.is_empty() {
                    flush_openai_attachments(&mut out, &mut pending_attachments, strict, customs);
                    openai_bridge_tools(&mut out, strict);
                    out.push(lowered);
                } else {
                    pending_system_updates.push(lowered);
                }
            } else {
                let wrapped = wrapped_system_update_text(&text);
                openai_bridge_tools(&mut out, strict);
                if !pending_attachments.is_empty() {
                    let mut content = std::mem::take(&mut pending_attachments);
                    content.push(openai_text_part_value(&wrapped));
                    out.push(json!({"role": "user", "content": content}));
                } else {
                    append_openai_system_update(&mut out, &wrapped);
                }
            }
            continue;
        }
        if role == "tool" {
            let tool_call_id = message.tool_call_id.clone();
            let (main, attachments) = lower_openai_single_message_owned(message, customs);
            if let Some(main) = main {
                out.push(main);
            }
            pending_attachments.extend(attachments);
            if let Some(id) = tool_call_id.filter(|id| !id.is_empty()) {
                pending_tool_calls.remove(&id);
            }
            if pending_tool_calls.is_empty() {
                flush_openai_system_updates(&mut out, &mut pending_system_updates, &mut pending_attachments, strict, customs);
            }
            continue;
        }
        if role == "assistant" {
            if openai_assistant_message_is_empty(&message) {
                continue;
            }
            flush_openai_attachments(&mut out, &mut pending_attachments, strict, customs);
            for id in openai_tool_call_ids(message.tool_calls.as_ref()) {
                pending_tool_calls.insert(id);
            }
            let (main, attachments) = lower_openai_single_message_owned(message, customs);
            if let Some(main) = main {
                openai_push_user(&mut out, main, strict);
            }
            pending_attachments.extend(attachments);
            continue;
        }
        flush_openai_attachments(&mut out, &mut pending_attachments, strict, customs);
        let (main, attachments) = lower_openai_single_message_owned(message, customs);
        if let Some(main) = main {
            openai_push_user(&mut out, main, strict);
        }
        pending_attachments.extend(attachments);
    }
    flush_openai_system_updates(&mut out, &mut pending_system_updates, &mut pending_attachments, strict, customs);
    flush_openai_attachments(&mut out, &mut pending_attachments, strict, customs);
    Ok(Value::Array(out))
}

fn openai_chat_needs_full_lowering(model: &ModelInfo, messages: &[Arc<ChatMessage>]) -> bool {
    if openai_chat_requires_assistant_after_tool(model) {
        return true;
    }
    let mut leading_system = true;
    for message in messages {
        let role = message.role.to_ascii_lowercase();
        if role == "system" && leading_system {
            continue;
        }
        leading_system = false;
        if role == "system" || (role == "assistant" && openai_assistant_message_is_empty(message)) {
            return true;
        }
    }
    false
}
/// Assemble the OpenAI-compatible chat-completions body around an already
/// lowered `messages` array.
fn openai_chat_body_with_messages(
    model: &ModelInfo,
    tools: &[ToolDef],
    customs: &crate::providers::freeform::CustomTools,
    messages_value: Value,
) -> anyhow::Result<Value> {
    let mut body = Map::new();
    if let Some(settings) = model.settings.as_object() {
        for (key, value) in settings {
            if RESERVED_BODY_KEYS.iter().any(|reserved| reserved.eq_ignore_ascii_case(key))
                || (key.eq_ignore_ascii_case("provider") && value.is_string())
            {
                continue;
            }
            body.insert(key.clone(), value.clone());
        }
    }
    body.insert("model".into(), Value::String(model.model_id.clone()));
    body.insert("messages".into(), messages_value);
    body.insert("stream".into(), Value::Bool(true));
    body.insert("stream_options".into(), json!({"include_usage": true}));
    if !body.contains_key("max_completion_tokens") && !body.contains_key("max_tokens") {
        let output = model
            .limit
            .as_ref()
            .and_then(|limit| limit.get("output"))
            .and_then(Value::as_u64)
            .filter(|output| *output > 0)
            .unwrap_or(32_000)
            .min(256_000);
        let max_tokens_field = openai_chat_compatibility_string(model, "maxTokensField")
            .filter(|field| matches!(field.as_str(), "max_tokens" | "max_completion_tokens"))
            .unwrap_or_else(|| "max_completion_tokens".to_owned());
        body.insert(max_tokens_field, json!(output));
    }
    if tools.is_empty() {
        body.remove("tools");
    } else {
        let tools: Vec<Value> = tools
            .iter()
            .map(|tool| crate::providers::freeform::chat_tool(tool, customs.get(&tool.name)))
            .collect();
        body.insert("tools".into(), Value::Array(tools));
    }
    Ok(Value::Object(body))
}

/// Pure: build the `OpenAI` chat-completions request body. Extra
/// `model.settings` entries merge first (e.g. `temperature`), then managed
/// fields overwrite them so settings can never clobber `model`/`messages`/
/// `stream`; tools are emitted only when non-empty.
///
/// # Errors
/// Returns an error only if `messages` cannot be serialized, which
/// cannot happen for the plain [`ChatMessage`] data model.
pub fn build_body(model: &ModelInfo, messages: &[ChatMessage], tools: &[ToolDef]) -> anyhow::Result<Value> {
    let (folded_tools, folded_messages) = crate::providers::tool_updates::fold_all(messages, tools);
    let customs = crate::providers::freeform::custom_tools(model, &folded_tools);
    let lowered = lower_openai_chat_messages_value_owned(model, folded_messages, &customs)?;
    openai_chat_body_with_messages(model, &folded_tools, &customs, lowered)
}

/// Owned-transcript variant used by production requests so large media
/// payloads move into the wire body instead of being cloned.
pub(crate) fn build_body_owned(model: &ModelInfo, messages: Vec<ChatMessage>, tools: &[ToolDef]) -> anyhow::Result<Value> {
    let (folded_tools, folded_messages) = crate::providers::tool_updates::fold_all(&messages, tools);
    let customs = crate::providers::freeform::custom_tools(model, &folded_tools);
    let lowered = lower_openai_chat_messages_value_owned(model, folded_messages, &customs)?;
    openai_chat_body_with_messages(model, &folded_tools, &customs, lowered)
}

const WIRE_CACHE_MAX_BYTES: usize = 12 * 1024 * 1024;
const WIRE_BODY_CHUNK_SIZE: usize = 64 * 1024;
const WIRE_SHARE_MIN_BYTES: usize = 8 * 1024;

#[derive(Clone)]
struct CachedWireMessage {
    main: Option<Vec<bytes::Bytes>>,
    attachments: Vec<Vec<bytes::Bytes>>,
    weight: usize,
}

#[derive(Default)]
struct WireCacheState {
    entries: HashMap<String, HashMap<(u64, u64, u64), Arc<CachedWireMessage>>>,
    order: VecDeque<(String, u64, u64, u64)>,
    bytes: usize,
}

static WIRE_CACHE: LazyLock<Mutex<WireCacheState>> = LazyLock::new(|| Mutex::new(WireCacheState::default()));

#[derive(Clone)]
struct ChatBodyTemplate {
    prefix: bytes::Bytes,
    suffix: bytes::Bytes,
}

static CHAT_BODY_TEMPLATES: LazyLock<Mutex<HashMap<u64, ChatBodyTemplate>>> = LazyLock::new(|| Mutex::new(HashMap::new()));

struct FnvHashWriter(u64);

impl std::io::Write for FnvHashWriter {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        self.0 = wire_hash_update(self.0, buf);
        Ok(buf.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

fn hash_serialized<T: serde::Serialize + ?Sized>(hash: &mut u64, value: &T) {
    let mut writer = FnvHashWriter(*hash);
    let _ = serde_json::to_writer(&mut writer, value);
    *hash = writer.0;
}

fn chat_body_template_key(provider_id: &str, model: &ModelInfo, tools: &[ToolDef]) -> u64 {
    let mut hash = 0xcbf2_9ce4_8422_2325u64;
    hash = wire_hash_update(hash, provider_id.as_bytes());
    hash = wire_hash_update(hash, b"\0");
    hash_serialized(&mut hash, &model.model_id);
    hash_serialized(&mut hash, &model.settings);
    hash_serialized(&mut hash, &model.capabilities);
    hash_serialized(&mut hash, tools);
    hash
}

fn chat_body_template(
    provider_id: &str,
    model: &ModelInfo,
    tools: &[ToolDef],
    customs: &crate::providers::freeform::CustomTools,
) -> anyhow::Result<ChatBodyTemplate> {
    let key = chat_body_template_key(provider_id, model, tools);
    if let Some(template) = CHAT_BODY_TEMPLATES.lock().unwrap_or_else(|err| err.into_inner()).get(&key).cloned() {
        return Ok(template);
    }
    let skeleton = openai_chat_body_with_messages(model, tools, customs, Value::Array(Vec::new()))?;
    let bytes = serde_json::to_vec(&skeleton)?;
    let marker = b"\"messages\":[]";
    let pos = bytes
        .windows(marker.len())
        .position(|window| window == marker)
        .ok_or_else(|| anyhow::anyhow!("serialized chat body missing messages array placeholder"))?;
    let prefix_end = pos + marker.len() - 1;
    let suffix_start = pos + marker.len();
    let template = ChatBodyTemplate {
        prefix: bytes::Bytes::copy_from_slice(&bytes[..prefix_end]),
        suffix: bytes::Bytes::copy_from_slice(&bytes[suffix_start..]),
    };
    let mut cache = CHAT_BODY_TEMPLATES.lock().unwrap_or_else(|err| err.into_inner());
    if cache.len() >= 16 {
        cache.clear();
    }
    cache.insert(key, template.clone());
    Ok(template)
}

/// Drop cached lowered/serialized wire message fragments for one session.
pub(crate) fn clear_session_wire_cache(session_id: &str) {
    let mut guard = WIRE_CACHE.lock().unwrap_or_else(|err| err.into_inner());
    let state = &mut *guard;
    if let Some(entries) = state.entries.remove(session_id) {
        let removed: usize = entries.values().map(|entry| entry.weight).sum();
        state.bytes = state.bytes.saturating_sub(removed);
    }
    state.order.retain(|(session, _, _, _)| session != session_id);
}

fn wire_cache_get_many(session_id: &str, keys: &[(u64, u64, u64)]) -> Vec<Option<Arc<CachedWireMessage>>> {
    if keys.is_empty() {
        return Vec::new();
    }
    let guard = WIRE_CACHE.lock().unwrap_or_else(|err| err.into_inner());
    let entries = guard.entries.get(session_id);
    keys.iter()
        .map(|key| entries.and_then(|entries| entries.get(key)).cloned())
        .collect()
}

fn wire_cache_insert(session_id: &str, key: (u64, u64, u64), entry: Arc<CachedWireMessage>) {
    if entry.weight > WIRE_CACHE_MAX_BYTES {
        return;
    }
    let mut guard = WIRE_CACHE.lock().unwrap_or_else(|err| err.into_inner());
    let state = &mut *guard;
    if state.entries.get(session_id).is_some_and(|entries| entries.contains_key(&key)) {
        return;
    }
    while state.bytes.saturating_add(entry.weight) > WIRE_CACHE_MAX_BYTES {
        let Some((old_session, old_epoch, old_scope, old_message_key)) = state.order.pop_front() else {
            break;
        };
        let mut remove_session = false;
        if let Some(entries) = state.entries.get_mut(&old_session) {
            if let Some(old) = entries.remove(&(old_epoch, old_scope, old_message_key)) {
                state.bytes = state.bytes.saturating_sub(old.weight);
            }
            remove_session = entries.is_empty();
        }
        if remove_session {
            state.entries.remove(&old_session);
        }
    }
    state.bytes = state.bytes.saturating_add(entry.weight);
    let (epoch, scope, message_key) = key;
    state.entries.entry(session_id.to_owned()).or_default().insert(key, entry);
    state.order.push_back((session_id.to_owned(), epoch, scope, message_key));
}

fn wire_hash_update(mut hash: u64, bytes: &[u8]) -> u64 {
    for byte in bytes {
        hash ^= u64::from(*byte);
        hash = hash.wrapping_mul(0x0000_0100_0000_01b3);
    }
    hash
}

fn wire_scope_hash(provider_id: &str, model: &ModelInfo, customs: &crate::providers::freeform::CustomTools) -> u64 {
    let mut hash = 0xcbf2_9ce4_8422_2325u64;
    hash = wire_hash_update(hash, provider_id.as_bytes());
    hash = wire_hash_update(hash, b"\0");
    hash = wire_hash_update(hash, model.model_id.as_bytes());
    hash = wire_hash_update(hash, b"\0");
    hash = wire_hash_update(hash, format!("{:?}", model.capabilities).as_bytes());
    if !customs.is_empty() {
        let mut names: Vec<&String> = customs.keys().collect();
        names.sort();
        for name in names {
            hash = wire_hash_update(hash, b"\0");
            hash = wire_hash_update(hash, name.as_bytes());
            hash = wire_hash_update(hash, b"=");
            hash = wire_hash_update(hash, format!("{:?}", customs[name]).as_bytes());
        }
    }
    hash
}

struct WireBodyAssembler {
    chunks: Vec<bytes::Bytes>,
    current: Vec<u8>,
}

impl WireBodyAssembler {
    fn new() -> Self {
        Self {
            chunks: Vec::new(),
            current: Vec::with_capacity(WIRE_BODY_CHUNK_SIZE),
        }
    }

    fn flush_current(&mut self) {
        if self.current.is_empty() {
            return;
        }
        let next = Vec::with_capacity(WIRE_BODY_CHUNK_SIZE);
        let chunk = std::mem::replace(&mut self.current, next);
        self.chunks.push(bytes::Bytes::from(chunk));
    }

    fn push_slice(&mut self, bytes: &[u8]) {
        if bytes.is_empty() {
            return;
        }
        if self.current.len() + bytes.len() <= WIRE_BODY_CHUNK_SIZE {
            self.current.extend_from_slice(bytes);
            return;
        }
        self.flush_current();
        if bytes.len() >= WIRE_BODY_CHUNK_SIZE {
            self.chunks.push(bytes::Bytes::copy_from_slice(bytes));
        } else {
            self.current.extend_from_slice(bytes);
        }
    }

    fn append_chunks(&mut self, chunks: &[bytes::Bytes]) {
        for chunk in chunks {
            if chunk.len() >= WIRE_SHARE_MIN_BYTES {
                self.flush_current();
                self.chunks.push(chunk.clone());
            } else {
                self.push_slice(chunk);
            }
        }
    }

    fn push_json<T: serde::Serialize + ?Sized>(&mut self, value: &T) -> anyhow::Result<()> {
        let bytes = serde_json::to_vec(value)?;
        self.append_chunks(&[bytes::Bytes::from(bytes)]);
        Ok(())
    }

    fn finish(mut self) -> crate::providers::JsonBody {
        self.flush_current();
        crate::providers::JsonBody::from_chunks(self.chunks)
    }
}

fn attachment_wrapper_template() -> &'static (bytes::Bytes, bytes::Bytes) {
    static TEMPLATE: OnceLock<(bytes::Bytes, bytes::Bytes)> = OnceLock::new();
    TEMPLATE.get_or_init(|| {
        let empty = crate::providers::openai_compatible_message_from_parts(
            "user".to_string(),
            Some(Value::Array(Vec::new())),
            None,
            None,
            None,
            &crate::providers::freeform::CustomTools::new(),
        );
        let bytes = serde_json::to_vec(&empty).expect("serialize attachment wrapper template");
        let pos = bytes.windows(2).position(|pair| pair == b"[]").expect("empty attachment array");
        (
            bytes::Bytes::copy_from_slice(&bytes[..=pos]),
            bytes::Bytes::copy_from_slice(&bytes[pos + 1..]),
        )
    })
}

fn emit_wire_message(assembler: &mut WireBodyAssembler, first: &mut bool, chunks: &[bytes::Bytes]) {
    if !*first {
        assembler.push_slice(b",");
    }
    *first = false;
    assembler.append_chunks(chunks);
}

fn flush_wire_attachments(assembler: &mut WireBodyAssembler, pending: &mut Vec<Vec<bytes::Bytes>>, first: &mut bool) {
    if pending.is_empty() {
        return;
    }
    let (prefix, suffix) = attachment_wrapper_template();
    if !*first {
        assembler.push_slice(b",");
    }
    *first = false;
    assembler.push_slice(prefix);
    let mut first_part = true;
    for part in pending.drain(..) {
        if !first_part {
            assembler.push_slice(b",");
        }
        first_part = false;
        assembler.append_chunks(&part);
    }
    assembler.push_slice(suffix);
}

/// Build the compact OpenAI chat-completions request body directly as
/// reusable byte chunks. Unchanged messages reuse cached lowered fragments
/// keyed by stable session message keys, so only newly appended messages are
/// lowered/serialized again.
fn build_chat_body_cached(
    provider_id: &str,
    model: &ModelInfo,
    messages: Vec<Arc<ChatMessage>>,
    message_keys: &[u64],
    cache_epoch: u64,
    session_id: &str,
    tools: &[ToolDef],
) -> anyhow::Result<crate::providers::JsonBody> {
    if message_keys.len() != messages.len() {
        anyhow::bail!("message cache key count mismatch");
    }
    let customs = crate::providers::freeform::custom_tools(model, tools);
    let scope = wire_scope_hash(provider_id, model, &customs);
    let template = chat_body_template(provider_id, model, tools, &customs)?;
    let mut assembler = WireBodyAssembler::new();
    assembler.append_chunks(std::slice::from_ref(&template.prefix));
    let mut first_wire = true;
    let mut pending_parts: Vec<Vec<bytes::Bytes>> = Vec::new();
    let cache_keys: Vec<(u64, u64, u64)> = message_keys.iter().map(|message_key| (cache_epoch, scope, *message_key)).collect();
    let cached_entries = wire_cache_get_many(session_id, &cache_keys);
    for ((message, cache_key), cached) in messages.into_iter().zip(cache_keys).zip(cached_entries) {
        if message.role != "tool" && message.role != "system" && !pending_parts.is_empty() {
            flush_wire_attachments(&mut assembler, &mut pending_parts, &mut first_wire);
        }
        if let Some(entry) = cached {
            if let Some(main) = &entry.main {
                emit_wire_message(&mut assembler, &mut first_wire, main);
            }
            for part in &entry.attachments {
                pending_parts.push(part.clone());
            }
        } else {
            let (main, attachments) = lower_openai_single_message_owned((*message).clone(), &customs);
            let main_chunks = match main {
                Some(value) => Some(crate::providers::serialize_json_chunks(value)?.into_chunks()),
                None => None,
            };
            let mut attachment_chunks = Vec::with_capacity(attachments.len());
            for part in attachments {
                attachment_chunks.push(crate::providers::serialize_json_chunks(part)?.into_chunks());
            }
            let weight = main_chunks
                .as_ref()
                .map_or(0, |chunks| chunks.iter().map(bytes::Bytes::len).sum::<usize>())
                + attachment_chunks
                    .iter()
                    .map(|chunks| chunks.iter().map(bytes::Bytes::len).sum::<usize>())
                    .sum::<usize>();
            let entry = Arc::new(CachedWireMessage {
                main: main_chunks,
                attachments: attachment_chunks,
                weight,
            });
            wire_cache_insert(session_id, cache_key, Arc::clone(&entry));
            if let Some(main) = &entry.main {
                emit_wire_message(&mut assembler, &mut first_wire, main);
            }
            for part in &entry.attachments {
                pending_parts.push(part.clone());
            }
        }
    }
    flush_wire_attachments(&mut assembler, &mut pending_parts, &mut first_wire);
    assembler.push_slice(b"]");
    assembler.append_chunks(std::slice::from_ref(&template.suffix));
    Ok(assembler.finish())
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
/// Anthropic/Google/Bedrock translations: a string as-is, an array of parts
/// joined with `\n` keeping string parts and each part's `text` field
/// (images are dropped — this helper is text-only), `null`/missing as empty,
/// the structured tool-error marker's text, and any other object as compact
/// JSON.
fn content_text(content: Option<&Value>) -> String {
    crate::providers::message_content_text(content)
}

fn anthropic_text_block(text: &str) -> Value {
    json!({ "type": "text", "text": text })
}

/// Normalise a `tool_calls` value: an array as-is, a single object wrapped,
/// `null` as empty.
fn tool_call_values(tool_calls: &Value) -> anyhow::Result<&[Value]> {
    match tool_calls {
        Value::Array(calls) => Ok(calls.as_slice()),
        Value::Object(_) => Ok(std::slice::from_ref(tool_calls)),
        Value::Null => Ok(&[]),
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

fn anthropic_media_block(media: &crate::providers::ContentMedia) -> Option<Value> {
    let bare = media.mime.split(';').next().unwrap_or("").trim().to_ascii_lowercase();
    if bare.starts_with("image/") {
        return Some(json!({
            "type": "image",
            "source": {"type": "base64", "media_type": bare, "data": media.data},
        }));
    }
    if bare == "application/pdf" {
        let mut block = json!({
            "type": "document",
            "source": {"type": "base64", "media_type": bare, "data": media.data},
        });
        if let Some(name) = media.name.as_deref().filter(|name| !name.is_empty()) {
            block["title"] = json!(name);
        }
        return Some(block);
    }
    if bare.starts_with("video/") {
        return Some(json!({
            "type": "video",
            "source": {"type": "base64", "media_type": bare, "data": media.data},
        }));
    }
    None
}

/// Anthropic content blocks for one non-system, non-tool message: text
/// parts from `content`, then one `tool_use` block per `tool_calls` entry.
fn anthropic_content_blocks<M: Borrow<ChatMessage>>(message: &M) -> anyhow::Result<Vec<Value>> {
    let message = message.borrow();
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
                if let Some(media) = crate::providers::media_part_data(part) {
                    if let Some(block) = anthropic_media_block(&media) {
                        blocks.push(block);
                    }
                    continue;
                }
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
            let (id, name, input) = tool_call_parts(call)?;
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
fn google_inline_data(data: &str, fallback_mime: Option<&str>) -> Option<Value> {
    if let Some(rest) = data.strip_prefix("data:") {
        let (meta, payload) = rest.split_once(',')?;
        let mime = meta.split(';').next().unwrap_or("").trim();
        return Some(json!({
            "inlineData": {
                "mimeType": if mime.is_empty() { fallback_mime.unwrap_or("application/octet-stream") } else { mime },
                "data": payload,
            }
        }));
    }
    fallback_mime.map(|mime| json!({ "inlineData": { "mimeType": mime, "data": data } }))
}

fn google_audio_mime(format: &str) -> String {
    match format.trim().to_ascii_lowercase().as_str() {
        "wav" | "wave" => "audio/wav".to_string(),
        "mp3" | "mpeg" => "audio/mpeg".to_string(),
        "m4a" | "mp4" => "audio/mp4".to_string(),
        "ogg" | "opus" => "audio/ogg".to_string(),
        "webm" => "audio/webm".to_string(),
        "flac" => "audio/flac".to_string(),
        "aac" => "audio/aac".to_string(),
        other if other.starts_with("audio/") => other.to_string(),
        other => format!("audio/{other}"),
    }
}

fn google_media_part(item: &Value) -> Option<Value> {
    if let Some(media) = crate::providers::media_part_data(item) {
        return Some(json!({
            "inlineData": {"mimeType": media.mime, "data": media.data}
        }));
    }
    match item.get("type").and_then(Value::as_str) {
        Some("input_audio") => {
            let audio = item.get("input_audio")?;
            let data = audio.get("data").and_then(Value::as_str)?;
            let format = audio.get("format").and_then(Value::as_str).unwrap_or("wav");
            let fallback = google_audio_mime(format);
            google_inline_data(data, Some(&fallback))
        }
        Some("image_url") => {
            let image_url = item.get("image_url")?;
            let url = image_url.get("url").and_then(Value::as_str).or_else(|| image_url.as_str())?;
            google_inline_data(url, None)
        }
        _ => None,
    }
}

fn google_content_parts<M: Borrow<ChatMessage>>(message: &M) -> anyhow::Result<Vec<Value>> {
    let message = message.borrow();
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
                if let Some(media) = google_media_part(item) {
                    parts.push(media);
                    continue;
                }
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
            let (id, name, input) = tool_call_parts(call)?;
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
fn google_tool_response_name<M: Borrow<ChatMessage>>(messages: &[M], message: &ChatMessage, call_id: &str) -> String {
    if let Some(name) = message.name.as_deref().filter(|name| !name.is_empty()) {
        return name.to_owned();
    }
    for previous in messages {
        let Some(calls) = previous.borrow().tool_calls.as_ref().and_then(Value::as_array) else {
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
pub fn build_google_body<M: Borrow<ChatMessage>>(model: &ModelInfo, messages: &[M], tools: &[ToolDef]) -> anyhow::Result<Value> {
    let owned: Vec<ChatMessage> = messages.iter().map(|message| message.borrow().clone()).collect();
    let (clean_tools, clean_messages) = crate::providers::tool_updates::fold_all(&owned, tools);
    let tools = clean_tools.as_slice();
    let mut system_parts: Vec<Value> = Vec::new();
    let mut contents: Vec<Value> = Vec::new();
    for message in &clean_messages {
        let message = message;
        if message.role.eq_ignore_ascii_case("system") || message.role.eq_ignore_ascii_case("developer") {
            let text = content_text(message.content.as_ref());
            if !text.is_empty() {
                system_parts.push(json!({ "text": text }));
            }
            continue;
        }
        if message.role.eq_ignore_ascii_case("tool") || message.role.eq_ignore_ascii_case("function") {
            let call_id = message.tool_call_id.as_deref().or(message.name.as_deref()).unwrap_or_default();
            let name = google_tool_response_name(&clean_messages, message, call_id);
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
pub fn build_anthropic_body<M: Borrow<ChatMessage>>(model: &ModelInfo, messages: &[M], tools: &[ToolDef]) -> anyhow::Result<Value> {
    let owned: Vec<ChatMessage> = messages.iter().map(|message| message.borrow().clone()).collect();
    let (planned_tools, planned_messages) = crate::providers::tool_updates::plan_anthropic(model, &owned, tools);
    let tools = planned_tools.as_slice();
    let mut system_parts: Vec<String> = Vec::new();
    let mut translated: Vec<Value> = Vec::new();
    let mut held_tool_updates: Vec<crate::providers::tool_updates::ToolChanges> = Vec::new();
    for message in &planned_messages {
        let message = message;
        if let Some(changes) = crate::providers::tool_updates::parse_marker(message) {
            held_tool_updates.push(changes);
            continue;
        }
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
            let content = if let Some(parts) = message.content.as_ref().and_then(Value::as_array)
                && parts.iter().any(|part| crate::providers::media_part_data(part).is_some())
            {
                let mut blocks: Vec<Value> = Vec::new();
                for part in parts {
                    if let Some(media) = crate::providers::media_part_data(part) {
                        if let Some(media_block) = anthropic_media_block(&media) {
                            blocks.push(media_block);
                        }
                    } else if let Some(text) = part
                        .as_str()
                        .or_else(|| part.get("text").and_then(Value::as_str))
                        .filter(|text| !text.is_empty())
                    {
                        blocks.push(anthropic_text_block(text));
                    }
                }
                Value::Array(blocks)
            } else {
                Value::String(content_text(message.content.as_ref()))
            };
            let mut block = json!({
                "type": "tool_result",
                "tool_use_id": tool_use_id,
                "content": content,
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
            blocks.push(anthropic_text_block(&content_text(message.content.as_ref())));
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
            let managed = ANTHROPIC_MANAGED_BODY_KEYS.iter().any(|managed| managed.eq_ignore_ascii_case(key));
            if !managed && !is_provider_setting_key(key) && !crate::providers::is_anthropic_reasoning_setting_key(key) {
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
    crate::providers::apply_anthropic_reasoning_settings(model, &mut body);
    crate::providers::apply_anthropic_thinking_default(model, &mut body);
    Ok(Value::Object(body))
}

/// Bedrock text content blocks from a shared message's `content` value:
/// strings and array parts with a `text` field become `{"text": ...}`;
/// images and other non-text parts are dropped, matching the text-only
/// lowering used by the Anthropic and Google transports here.
fn bedrock_text_blocks(content: Option<&Value>) -> Vec<Value> {
    let mut blocks = Vec::new();
    match content {
        None | Some(Value::Null) => {}
        Some(Value::String(text)) => {
            if !text.is_empty() {
                blocks.push(json!({ "text": text }));
            }
        }
        Some(Value::Array(parts)) => {
            for part in parts {
                if part.is_object() && crate::providers::content_is_tool_error(Some(part)) {
                    let text = crate::providers::message_content_text(Some(part));
                    if !text.is_empty() {
                        blocks.push(json!({ "text": text }));
                    }
                    continue;
                }
                let text = match part {
                    Value::String(text) => Some(text.as_str()),
                    other => other.get("text").and_then(Value::as_str),
                };
                if let Some(text) = text.filter(|text| !text.is_empty()) {
                    blocks.push(json!({ "text": text }));
                }
            }
        }
        Some(other) => {
            let text = crate::providers::message_content_text(Some(other));
            if !text.is_empty() {
                blocks.push(json!({ "text": text }));
            }
        }
    }
    blocks
}

/// Converse expects consecutive user-role turns (for example parallel tool
/// results) merged into one user message's content blocks.
fn push_bedrock_user_message(messages: &mut Vec<Value>, blocks: Vec<Value>) {
    if let Some(previous) = messages.last_mut() {
        if previous.get("role").and_then(Value::as_str) == Some("user") {
            if let Some(content) = previous.get_mut("content").and_then(Value::as_array_mut) {
                content.extend(blocks);
                return;
            }
        }
    }
    messages.push(json!({ "role": "user", "content": blocks }));
}

fn bedrock_setting_is_provider_or_managed(key: &str) -> bool {
    is_provider_setting_key(key)
        || RESERVED_BODY_KEYS.iter().any(|reserved| reserved.eq_ignore_ascii_case(key))
        || BEDROCK_MANAGED_BODY_KEYS.iter().any(|managed| managed.eq_ignore_ascii_case(key))
}

/// Map `model.settings` into Bedrock's `inferenceConfig`. A literal
/// `inferenceConfig` object is the base, then recognised model settings
/// override it; provider configuration keys never leak.
fn bedrock_inference_config(model: &ModelInfo) -> Option<Value> {
    let mut config = Map::new();
    if let Some(existing) = setting_value(model, "inferenceConfig").and_then(Value::as_object) {
        config.extend(existing.clone());
    }
    if let Some(settings) = model.settings.as_object() {
        for (key, value) in settings {
            if value.is_null() || bedrock_setting_is_provider_or_managed(key) {
                continue;
            }
            let normalized = key.to_ascii_lowercase().replace(['_', '-'], "");
            match normalized.as_str() {
                "temperature" => {
                    config.insert("temperature".into(), value.clone());
                }
                "maxtokens" | "maxoutputtokens" | "maxcompletiontokens" => {
                    config.insert("maxTokens".into(), value.clone());
                }
                "topp" => {
                    config.insert("topP".into(), value.clone());
                }
                "stop" | "stopsequences" => {
                    let sequences = match value {
                        Value::String(text) => json!([text]),
                        other => other.clone(),
                    };
                    config.insert("stopSequences".into(), sequences);
                }
                _ => {}
            }
        }
    }
    if !config.contains_key("maxTokens") {
        if let Some(output) = model
            .limit
            .as_ref()
            .and_then(|limit| limit.get("output"))
            .filter(|value| !value.is_null())
        {
            config.insert("maxTokens".into(), output.clone());
        }
    }
    (!config.is_empty()).then_some(Value::Object(config))
}

/// Bedrock model-specific fields, including `top_k` from settings. A literal
/// `additionalModelRequestFields` object is merged first.
fn normalize_bedrock_thinking(value: &Value) -> Value {
    let Some(object) = value.as_object() else {
        return value.clone();
    };
    let mut normalized = object.clone();
    if normalized.get("type").and_then(Value::as_str) == Some("enabled")
        && let Some(budget) = normalized.remove("budgetTokens")
    {
        normalized.entry("budget_tokens".to_owned()).or_insert(budget);
    }
    Value::Object(normalized)
}

fn push_bedrock_beta(betas: &mut Vec<Value>, beta: &str) {
    if !betas.iter().any(|existing| existing.as_str() == Some(beta)) {
        betas.push(Value::String(beta.to_owned()));
    }
}

fn bedrock_additional_model_fields(model: &ModelInfo) -> Option<Value> {
    let mut fields = Map::new();
    if let Some(existing) = setting_value(model, "additionalModelRequestFields").and_then(Value::as_object) {
        fields.extend(existing.clone());
    }
    if let Some(settings) = model.settings.as_object() {
        for (key, value) in settings {
            if value.is_null() || bedrock_setting_is_provider_or_managed(key) {
                continue;
            }
            let normalized = key.to_ascii_lowercase().replace(['_', '-'], "");
            match normalized.as_str() {
                "topk" => {
                    fields.insert("top_k".into(), value.clone());
                }
                "thinking" => {
                    fields.insert("thinking".into(), value.clone());
                }
                _ => {}
            }
        }
    }
    let mut betas: Vec<Value> = Vec::new();
    if let Some(existing) = fields.remove("anthropic_beta") {
        match existing {
            Value::Array(items) => {
                for item in items {
                    if let Some(beta) = item.as_str() {
                        push_bedrock_beta(&mut betas, beta);
                    }
                }
            }
            Value::String(beta) => push_bedrock_beta(&mut betas, &beta),
            _ => {}
        }
    }
    let mut thinking = fields.get("thinking").cloned().map(|value| normalize_bedrock_thinking(&value));
    let thinking_is_off = thinking
        .as_ref()
        .is_some_and(|thinking| matches!(thinking.get("type").and_then(Value::as_str), Some("disabled" | "between_tools")));
    let supports_binding = crate::providers::supports_thinking_block_binding(model);
    if !thinking_is_off {
        if thinking.is_none() && supports_binding {
            thinking = Some(json!({"type": "adaptive"}));
        }
        if let Some(Value::Object(object)) = thinking.as_mut() {
            if supports_binding {
                let mut binding = object.get("block_binding").and_then(Value::as_object).cloned().unwrap_or_default();
                binding
                    .entry("prefix_mismatch_behavior".to_owned())
                    .or_insert_with(|| json!("drop_block"));
                object.insert("block_binding".to_owned(), Value::Object(binding));
            }
            if object.get("block_binding").is_some_and(|binding| !binding.is_null()) {
                push_bedrock_beta(&mut betas, crate::providers::THINKING_BINDING_BETA);
            }
            match object.get("display").and_then(Value::as_str) {
                Some("titles") => push_bedrock_beta(&mut betas, crate::providers::THINKING_TITLES_BETA),
                Some("updates") => push_bedrock_beta(&mut betas, crate::providers::THINKING_UPDATES_BETA),
                _ => {}
            }
        }
    }
    if let Some(thinking) = thinking {
        fields.insert("thinking".into(), thinking);
    }
    if !betas.is_empty() {
        fields.insert("anthropic_beta".into(), Value::Array(betas));
    }
    (!fields.is_empty()).then_some(Value::Object(fields))
}

fn bedrock_tool_choice(model: &ModelInfo) -> Option<Value> {
    let value = setting_value(model, "toolChoice").or_else(|| setting_value(model, "tool_choice"))?;
    match value {
        Value::String(choice) => match choice.to_ascii_lowercase().as_str() {
            "auto" => Some(json!({ "auto": {} })),
            "required" | "any" => Some(json!({ "any": {} })),
            "none" => None,
            _ if !choice.trim().is_empty() => Some(json!({ "tool": { "name": choice } })),
            _ => None,
        },
        Value::Object(map) => {
            if map.contains_key("auto") || map.contains_key("any") || map.contains_key("tool") {
                Some(Value::Object(map.clone()))
            } else if let Some(name) = value.pointer("/function/name").and_then(Value::as_str) {
                Some(json!({ "tool": { "name": name } }))
            } else {
                map.get("name")
                    .and_then(Value::as_str)
                    .map(|name| json!({ "tool": { "name": name } }))
            }
        }
        _ => None,
    }
}

/// Pure: build the Bedrock Converse request body used by [`Transport::Bedrock`].
///
/// `system`/`developer` messages become the top-level `system` text-block
/// array; `tool`/`function` messages become user `toolResult` blocks (merged
/// with adjacent user-role blocks); assistant tool calls become `toolUse`
/// blocks; every other message maps to a user/assistant content-block
/// message. Tools become `toolConfig.tools[].toolSpec` with the JSON schema
/// under `inputSchema.json`. Recognised sampling settings map into
/// `inferenceConfig`, and provider configuration keys never reach the body.
///
/// # Errors
/// Returns an error for a `tool` message without `tool_call_id`, an
/// unsupported `tool_calls` shape, a tool call without id/name, or tool-call
/// arguments that are not valid JSON.
pub fn build_bedrock_body<M: Borrow<ChatMessage>>(model: &ModelInfo, messages: &[M], tools: &[ToolDef]) -> anyhow::Result<Value> {
    let owned: Vec<ChatMessage> = messages.iter().map(|message| message.borrow().clone()).collect();
    let (clean_tools, clean_messages) = crate::providers::tool_updates::fold_all(&owned, tools);
    let tools = clean_tools.as_slice();
    let mut system_blocks: Vec<Value> = Vec::new();
    let mut translated: Vec<Value> = Vec::new();
    for message in &clean_messages {
        let message = message;
        if message.role.eq_ignore_ascii_case("system") || message.role.eq_ignore_ascii_case("developer") {
            let text = content_text(message.content.as_ref());
            if !text.is_empty() {
                system_blocks.push(json!({ "text": text }));
            }
            continue;
        }
        if message.role.eq_ignore_ascii_case("tool") || message.role.eq_ignore_ascii_case("function") {
            let tool_use_id = message
                .tool_call_id
                .as_deref()
                .filter(|id| !id.is_empty())
                .ok_or_else(|| anyhow::anyhow!("config bedrock: tool message missing tool_call_id"))?;
            let is_error = crate::providers::content_is_tool_error(message.content.as_ref());
            let tool_result = json!({
                "toolResult": {
                    "toolUseId": tool_use_id,
                    "content": [{ "text": content_text(message.content.as_ref()) }],
                    "status": if is_error { "error" } else { "success" },
                }
            });
            push_bedrock_user_message(&mut translated, vec![tool_result]);
            continue;
        }
        if message.role.eq_ignore_ascii_case("assistant") {
            let mut blocks = bedrock_text_blocks(message.content.as_ref());
            if let Some(tool_calls) = &message.tool_calls {
                for call in tool_call_values(tool_calls)? {
                    let (id, name, input) = tool_call_parts(call)?;
                    blocks.push(json!({
                        "toolUse": {
                            "toolUseId": id,
                            "name": name,
                            "input": input,
                        }
                    }));
                }
            }
            if !blocks.is_empty() {
                translated.push(json!({ "role": "assistant", "content": blocks }));
            }
            continue;
        }
        let mut blocks = bedrock_text_blocks(message.content.as_ref());
        if blocks.is_empty() {
            blocks.push(json!({ "text": content_text(message.content.as_ref()) }));
        }
        push_bedrock_user_message(&mut translated, blocks);
    }

    let mut body = Map::new();
    body.insert("modelId".into(), Value::String(model.model_id.clone()));
    if !system_blocks.is_empty() {
        body.insert("system".into(), Value::Array(system_blocks));
    }
    body.insert("messages".into(), Value::Array(translated));
    if let Some(inference_config) = bedrock_inference_config(model) {
        body.insert("inferenceConfig".into(), inference_config);
    }
    if !tools.is_empty() {
        let specs: Vec<Value> = tools
            .iter()
            .map(|tool| {
                let mut spec = Map::new();
                spec.insert("name".into(), Value::String(tool.name.clone()));
                if !tool.description.trim().is_empty() {
                    spec.insert("description".into(), Value::String(tool.description.clone()));
                }
                spec.insert("inputSchema".into(), json!({ "json": tool.parameters }));
                json!({ "toolSpec": spec })
            })
            .collect();
        let mut tool_config = Map::new();
        tool_config.insert("tools".into(), Value::Array(specs));
        if let Some(choice) = bedrock_tool_choice(model) {
            tool_config.insert("toolChoice".into(), choice);
        }
        body.insert("toolConfig".into(), Value::Object(tool_config));
    }
    if let Some(fields) = bedrock_additional_model_fields(model) {
        body.insert("additionalModelRequestFields".into(), fields);
    }
    if let Some(tier) = setting_value(model, "serviceTier").filter(|value| !value.is_null()) {
        let value = match tier {
            Value::String(name) => json!({ "type": name }),
            other => other.clone(),
        };
        body.insert("serviceTier".into(), value);
    }
    for key in ["guardrailConfig", "outputConfig", "requestMetadata"] {
        if let Some(value) = setting_value(model, key).filter(|value| value.is_object()) {
            body.insert(key.into(), value.clone());
        }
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

fn hex_lower(bytes: &[u8]) -> String {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut out = String::with_capacity(bytes.len() * 2);
    for &byte in bytes {
        out.push(HEX[(byte >> 4) as usize] as char);
        out.push(HEX[(byte & 0x0f) as usize] as char);
    }
    out
}

/// Percent-encode one model id path segment (RFC 3986 unreserved bytes kept,
/// everything else as uppercase `%XX`; `:` becomes `%3A`, matching
/// `encodeURIComponent` in the upstream Converse route).
fn percent_encode_path_segment(segment: &str) -> String {
    const HEX: &[u8; 16] = b"0123456789ABCDEF";
    let mut out = String::with_capacity(segment.len());
    for &byte in segment.as_bytes() {
        if byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'.' | b'_' | b'~') {
            out.push(byte as char);
        } else {
            out.push('%');
            out.push(HEX[(byte >> 4) as usize] as char);
            out.push(HEX[(byte & 0x0f) as usize] as char);
        }
    }
    out
}

fn hmac_sha256(key: &[u8], payload: &[u8]) -> [u8; 32] {
    let mut mac = Hmac::<Sha256>::new_from_slice(key).expect("HMAC accepts any key length");
    mac.update(payload);
    mac.finalize().into_bytes().into()
}

fn sha256_hex(bytes: &[u8]) -> String {
    hex_lower(&Sha256::digest(bytes))
}

fn sigv4_uri_encode(input: &str, allow_slash: bool) -> String {
    const HEX: &[u8; 16] = b"0123456789ABCDEF";
    let mut out = String::with_capacity(input.len());
    for &byte in input.as_bytes() {
        if byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'.' | b'_' | b'~') || (allow_slash && byte == b'/') {
            out.push(byte as char);
        } else {
            out.push('%');
            out.push(HEX[(byte >> 4) as usize] as char);
            out.push(HEX[(byte & 0x0f) as usize] as char);
        }
    }
    out
}

/// AWS SigV4 canonical URI for a non-S3 service: collapse duplicate slashes
/// and URI-encode the path string (an already percent-encoded path segment
/// is encoded again, matching `aws4fetch`'s default double-encoding).
fn sigv4_canonical_path(path: &str) -> String {
    let mut normalized = String::with_capacity(path.len().max(1));
    let mut previous_slash = false;
    for ch in path.chars() {
        if ch == '/' {
            if previous_slash {
                continue;
            }
            previous_slash = true;
        } else {
            previous_slash = false;
        }
        normalized.push(ch);
    }
    if normalized.is_empty() {
        normalized.push('/');
    } else if !normalized.starts_with('/') {
        normalized.insert(0, '/');
    }
    sigv4_uri_encode(&normalized, true)
}

fn sigv4_canonical_query(url: &reqwest::Url) -> String {
    let mut pairs: Vec<(String, String)> = url
        .query_pairs()
        .map(|(key, value)| (sigv4_uri_encode(&key, false), sigv4_uri_encode(&value, false)))
        .collect();
    pairs.sort();
    pairs
        .into_iter()
        .map(|(key, value)| format!("{key}={value}"))
        .collect::<Vec<_>>()
        .join("&")
}

fn is_unsignable_sigv4_header(name: &str) -> bool {
    matches!(
        name,
        "authorization" | "content-length" | "user-agent" | "connection" | "expect" | "transfer-encoding" | "accept-encoding"
    )
}

fn collapse_header_whitespace(value: &str) -> String {
    let mut out = String::with_capacity(value.len());
    let mut pending_space = false;
    for ch in value.trim().chars() {
        if ch.is_whitespace() {
            pending_space = true;
        } else {
            if pending_space {
                out.push(' ');
                pending_space = false;
            }
            out.push(ch);
        }
    }
    out
}

fn sigv4_canonical_headers(headers: &[(String, String)]) -> (String, String) {
    let mut grouped: BTreeMap<String, Vec<String>> = BTreeMap::new();
    for (name, value) in headers {
        let lower = name.trim().to_ascii_lowercase();
        if lower.is_empty() || is_unsignable_sigv4_header(&lower) {
            continue;
        }
        grouped.entry(lower).or_default().push(collapse_header_whitespace(value));
    }
    let mut canonical = String::new();
    let mut names = Vec::new();
    for (name, values) in &grouped {
        canonical.push_str(name);
        canonical.push(':');
        canonical.push_str(&values.join(","));
        canonical.push('\n');
        names.push(name.as_str());
    }
    (canonical, names.join(";"))
}

fn format_amz_datetime(epoch_secs: u64) -> String {
    let days = (epoch_secs / 86_400) as i64;
    let seconds_of_day = epoch_secs % 86_400;
    let (year, month, day) = civil_from_days(days);
    let hour = seconds_of_day / 3_600;
    let minute = (seconds_of_day % 3_600) / 60;
    let second = seconds_of_day % 60;
    format!("{year:04}{month:02}{day:02}T{hour:02}{minute:02}{second:02}Z")
}

fn civil_from_days(days: i64) -> (i64, u32, u32) {
    // Howard Hinnant's civil_from_days (epoch 1970-01-01).
    let z = days + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = (z - era * 146_097) as u64;
    let yoe = (doe - doe / 1_460 + doe / 36_524 - doe / 146_096) / 365;
    let year = yoe as i64 + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let day = (doy - (153 * mp + 2) / 5 + 1) as u32;
    let month = if mp < 10 { mp + 3 } else { mp - 9 } as u32;
    let year = if month <= 2 { year + 1 } else { year };
    (year, month, day)
}

fn current_amz_datetime() -> String {
    let epoch_secs = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |duration| duration.as_secs());
    format_amz_datetime(epoch_secs)
}

#[allow(dead_code)]
struct SigV4Signed {
    headers: Vec<(String, String)>,
    canonical_request: String,
    string_to_sign: String,
    signature: String,
}

/// Sign one AWS request with SigV4. `headers` are the request headers that
/// will be sent; the returned list adds `host`, `x-amz-date`,
/// `x-amz-security-token` (when set), and `Authorization`. Header names are
/// lowercased for canonicalization and sorted; the payload hash is computed
/// over the exact bytes passed in.
fn sign_aws_sigv4(
    method: &str,
    url: &str,
    headers: &[(String, String)],
    body: &[u8],
    credentials: &BedrockCredentials,
    region: &str,
    service: &str,
    datetime: &str,
) -> anyhow::Result<SigV4Signed> {
    if datetime.len() < 8 || !datetime.as_bytes()[..8].iter().all(u8::is_ascii_digit) {
        anyhow::bail!("invalid AWS SigV4 timestamp {datetime:?}");
    }
    let date = &datetime[..8];
    let parsed = reqwest::Url::parse(url).with_context(|| format!("invalid Bedrock URL {url:?}"))?;
    if !matches!(parsed.scheme(), "http" | "https") {
        anyhow::bail!("unsupported Bedrock URL scheme {:?}", parsed.scheme());
    }
    let host = parsed
        .host_str()
        .filter(|host| !host.is_empty())
        .ok_or_else(|| anyhow::anyhow!("Bedrock URL {url:?} has no host"))?;
    let host = match parsed.port() {
        Some(port) => format!("{host}:{port}"),
        None => host.to_owned(),
    };

    let mut final_headers: Vec<(String, String)> = Vec::new();
    for (name, value) in headers {
        if name.eq_ignore_ascii_case("authorization")
            || name.eq_ignore_ascii_case("host")
            || name.eq_ignore_ascii_case("x-amz-date")
            || name.eq_ignore_ascii_case("x-amz-security-token")
        {
            continue;
        }
        push_header(&mut final_headers, name, value);
    }
    push_header(&mut final_headers, "host", &host);
    push_header(&mut final_headers, "x-amz-date", datetime);
    if let Some(token) = credentials.session_token.as_deref().filter(|token| !token.is_empty()) {
        push_header(&mut final_headers, "x-amz-security-token", token);
    }

    let canonical_uri = sigv4_canonical_path(parsed.path());
    let canonical_query = sigv4_canonical_query(&parsed);
    let (canonical_headers, signed_headers) = sigv4_canonical_headers(&final_headers);
    let payload_hash = sha256_hex(body);
    let canonical_request = format!(
        "{}\n{}\n{}\n{}\n{}\n{}",
        method.to_ascii_uppercase(),
        canonical_uri,
        canonical_query,
        canonical_headers,
        signed_headers,
        payload_hash
    );
    let credential_scope = format!("{date}/{region}/{service}/aws4_request");
    let string_to_sign = format!(
        "AWS4-HMAC-SHA256\n{datetime}\n{credential_scope}\n{}",
        sha256_hex(canonical_request.as_bytes())
    );
    let k_date = hmac_sha256(format!("AWS4{}", credentials.secret_access_key).as_bytes(), date.as_bytes());
    let k_region = hmac_sha256(&k_date, region.as_bytes());
    let k_service = hmac_sha256(&k_region, service.as_bytes());
    let k_signing = hmac_sha256(&k_service, b"aws4_request");
    let signature = hex_lower(&hmac_sha256(&k_signing, string_to_sign.as_bytes()));
    let authorization = format!(
        "AWS4-HMAC-SHA256 Credential={}/{}, SignedHeaders={}, Signature={}",
        credentials.access_key_id, credential_scope, signed_headers, signature
    );
    push_header(&mut final_headers, "Authorization", &authorization);
    Ok(SigV4Signed {
        headers: final_headers,
        canonical_request,
        string_to_sign,
        signature,
    })
}

/// Normalise an Anthropic `stop_reason` to the chat-completions
/// finish-reason vocabulary; unrecognised values pass through verbatim.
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

/// Convert a buffered, non-streaming `OpenAI` chat-completions reply into
/// the same normalized events as the SSE reader. This is the fallback for
/// compatible servers that ignore `stream: true` (the upstream mock
/// provider used by the tracing test does exactly that).
fn non_stream_events(text: &str) -> Vec<anyhow::Result<StreamEvent>> {
    non_stream_events_with_custom(text, &std::collections::HashMap::new())
}

fn non_stream_events_with_custom(
    text: &str,
    custom_fields: &std::collections::HashMap<String, String>,
) -> Vec<anyhow::Result<StreamEvent>> {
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
            let mut tool_indices = crate::providers::OpenAiToolIndexTracker::default();
            for (index, call) in tool_calls.iter().enumerate() {
                let explicit_index = call
                    .get("index")
                    .and_then(Value::as_u64)
                    .and_then(|index| usize::try_from(index).ok());
                let call_index = tool_indices.resolve(
                    explicit_index.unwrap_or(index),
                    explicit_index.is_some(),
                    call.get("id").and_then(Value::as_str),
                );
                let function = call.get("function");
                if let Some(custom) = call.get("custom").filter(|custom| custom.is_object()) {
                    let name = custom.get("name").and_then(Value::as_str).map(ToOwned::to_owned);
                    let raw = custom.get("input").and_then(Value::as_str).unwrap_or("");
                    let field = name
                        .as_deref()
                        .and_then(|name| custom_fields.get(name).map(String::as_str))
                        .unwrap_or("input");
                    events.push(Ok(StreamEvent::ToolCallDelta {
                        index: call_index,
                        id: call.get("id").and_then(Value::as_str).map(ToOwned::to_owned),
                        name,
                        args_delta: super::freeform::full_arguments(field, raw),
                    }));
                    continue;
                }
                events.push(Ok(StreamEvent::ToolCallDelta {
                    index: call_index,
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
        if stop_reason == "schema_enforcement_failed" {
            events.push(Err(anyhow::anyhow!(
                "anthropic stream error: schema_enforcement_failed (incomplete-stream)"
            )));
        } else {
            events.push(Ok(StreamEvent::Done {
                finish_reason: Some(anthropic_finish_reason(stop_reason)),
            }));
        }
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
            let mapped = google_finish_reason(block_reason, *has_tool_calls);
            let finish_reason = if mapped == "content_filter" {
                mapped
            } else {
                // Preserve the provider's raw block reason for transcription
                // and session error detail (`withheld its response (OTHER)`).
                format!("content_filter:{block_reason}")
            };
            events.push(Ok(StreamEvent::Done {
                finish_reason: Some(finish_reason),
            }));
        }
    }
    events
}

/// Parse Gemini SSE text while carrying tool-call index / presence state
/// across chunks of one streamed response.
fn parse_google_sse_text_state(text: &str, tool_index: &mut usize, has_tool_calls: &mut bool) -> Vec<anyhow::Result<StreamEvent>> {
    let mut events = Vec::new();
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
        events.extend(google_events(&value, tool_index, has_tool_calls));
    }
    events
}

/// Parse Gemini SSE text (`data: {...}` lines; `[DONE]` is tolerated).
fn parse_google_sse_text(text: &str) -> Vec<anyhow::Result<StreamEvent>> {
    let mut tool_index = 0;
    let mut has_tool_calls = false;
    parse_google_sse_text_state(text, &mut tool_index, &mut has_tool_calls)
}

/// Convert a buffered, non-streaming Gemini/Vertex reply into normalized
/// events. Vertex streaming without `alt=sse` (and some proxies) returns a
/// JSON array of response chunks, so both a single object and an array are
/// accepted.
fn google_non_stream_events(text: &str) -> Vec<anyhow::Result<StreamEvent>> {
    let Ok(value) = serde_json::from_str::<Value>(text) else {
        return Vec::new();
    };
    let mut tool_index = 0;
    let mut has_tool_calls = false;
    let mut events = Vec::new();
    match &value {
        Value::Array(items) => {
            for item in items {
                events.extend(google_events(item, &mut tool_index, &mut has_tool_calls));
            }
        }
        other => events.extend(google_events(other, &mut tool_index, &mut has_tool_calls)),
    }
    events
}

/// IEEE CRC-32 (polynomial `0xEDB88320`), used by the AWS event-stream
/// prelude and message checksums.
fn crc32(data: &[u8]) -> u32 {
    let mut crc = 0xffff_ffffu32;
    for &byte in data {
        crc ^= u32::from(byte);
        for _ in 0..8 {
            let mask = (crc & 1).wrapping_neg();
            crc = (crc >> 1) ^ (0xedb8_8320 & mask);
        }
    }
    !crc
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum BedrockHeaderValue {
    Bool(bool),
    Byte(i8),
    Short(i16),
    Int(i32),
    Long(i64),
    ByteArray(Vec<u8>),
    String(String),
    Timestamp(i64),
    Uuid([u8; 16]),
}

impl BedrockHeaderValue {
    fn as_str(&self) -> Option<&str> {
        match self {
            Self::String(value) => Some(value),
            _ => None,
        }
    }
}

#[derive(Debug, Clone)]
struct BedrockFrame {
    headers: BTreeMap<String, BedrockHeaderValue>,
    payload: Vec<u8>,
}

impl BedrockFrame {
    fn header_str(&self, name: &str) -> Option<&str> {
        self.headers.get(name).and_then(BedrockHeaderValue::as_str)
    }
}

fn take_bedrock_bytes<'a>(data: &'a [u8], offset: usize, len: usize) -> anyhow::Result<&'a [u8]> {
    let end = offset
        .checked_add(len)
        .filter(|end| *end <= data.len())
        .ok_or_else(|| anyhow::anyhow!("truncated Bedrock event-stream header"))?;
    Ok(&data[offset..end])
}

fn u32_be_at(data: &[u8], offset: usize) -> Option<u32> {
    let end = offset.checked_add(4)?;
    let slice = data.get(offset..end)?;
    Some(u32::from_be_bytes([slice[0], slice[1], slice[2], slice[3]]))
}

fn parse_bedrock_headers(data: &[u8]) -> anyhow::Result<BTreeMap<String, BedrockHeaderValue>> {
    let mut headers = BTreeMap::new();
    let mut pos = 0usize;
    while pos < data.len() {
        let name_len = data[pos] as usize;
        pos += 1;
        let name_bytes = take_bedrock_bytes(data, pos, name_len)?;
        let name = std::str::from_utf8(name_bytes)
            .context("Bedrock event-stream header name is not UTF-8")?
            .to_owned();
        pos += name_len;
        let value_type = *data
            .get(pos)
            .ok_or_else(|| anyhow::anyhow!("truncated Bedrock event-stream header value type"))?;
        pos += 1;
        let (value, consumed) = match value_type {
            0 => (BedrockHeaderValue::Bool(true), 0),
            1 => (BedrockHeaderValue::Bool(false), 0),
            2 => {
                let bytes = take_bedrock_bytes(data, pos, 1)?;
                (BedrockHeaderValue::Byte(bytes[0] as i8), 1)
            }
            3 => {
                let bytes = take_bedrock_bytes(data, pos, 2)?;
                (BedrockHeaderValue::Short(i16::from_be_bytes([bytes[0], bytes[1]])), 2)
            }
            4 => {
                let bytes = take_bedrock_bytes(data, pos, 4)?;
                (
                    BedrockHeaderValue::Int(i32::from_be_bytes([bytes[0], bytes[1], bytes[2], bytes[3]])),
                    4,
                )
            }
            5 => {
                let bytes = take_bedrock_bytes(data, pos, 8)?;
                let mut raw = [0u8; 8];
                raw.copy_from_slice(bytes);
                (BedrockHeaderValue::Long(i64::from_be_bytes(raw)), 8)
            }
            6 => {
                let len_bytes = take_bedrock_bytes(data, pos, 2)?;
                let len = usize::from(u16::from_be_bytes([len_bytes[0], len_bytes[1]]));
                let bytes = take_bedrock_bytes(data, pos + 2, len)?;
                (BedrockHeaderValue::ByteArray(bytes.to_vec()), 2 + len)
            }
            7 => {
                let len_bytes = take_bedrock_bytes(data, pos, 2)?;
                let len = usize::from(u16::from_be_bytes([len_bytes[0], len_bytes[1]]));
                let bytes = take_bedrock_bytes(data, pos + 2, len)?;
                let text = std::str::from_utf8(bytes).context("Bedrock event-stream header value is not UTF-8")?;
                (BedrockHeaderValue::String(text.to_owned()), 2 + len)
            }
            8 => {
                let bytes = take_bedrock_bytes(data, pos, 8)?;
                let mut raw = [0u8; 8];
                raw.copy_from_slice(bytes);
                (BedrockHeaderValue::Timestamp(i64::from_be_bytes(raw)), 8)
            }
            9 => {
                let bytes = take_bedrock_bytes(data, pos, 16)?;
                let mut uuid = [0u8; 16];
                uuid.copy_from_slice(bytes);
                (BedrockHeaderValue::Uuid(uuid), 16)
            }
            other => anyhow::bail!("unknown Bedrock event-stream header value type {other}"),
        };
        pos = pos
            .checked_add(consumed)
            .filter(|end| *end <= data.len())
            .ok_or_else(|| anyhow::anyhow!("truncated Bedrock event-stream header value"))?;
        headers.insert(name, value);
    }
    Ok(headers)
}

/// Parse one complete AWS event-stream frame: total length, headers length,
/// prelude CRC, typed headers, payload, and message CRC.
fn parse_bedrock_frame(frame: &[u8]) -> anyhow::Result<BedrockFrame> {
    if frame.len() < BEDROCK_MIN_FRAME_BYTES {
        anyhow::bail!("invalid Bedrock event-stream frame: {} bytes", frame.len());
    }
    let total_len = u32_be_at(frame, 0).ok_or_else(|| anyhow::anyhow!("truncated Bedrock event-stream prelude"))? as usize;
    if total_len != frame.len() {
        anyhow::bail!(
            "Bedrock event-stream frame length mismatch: declared {total_len}, received {}",
            frame.len()
        );
    }
    let headers_len = u32_be_at(frame, 4).ok_or_else(|| anyhow::anyhow!("truncated Bedrock event-stream prelude"))? as usize;
    let prelude_crc = u32_be_at(frame, 8).ok_or_else(|| anyhow::anyhow!("truncated Bedrock event-stream prelude"))?;
    if crc32(&frame[..8]) != prelude_crc {
        anyhow::bail!("invalid Bedrock event-stream prelude CRC");
    }
    let max_headers = total_len - BEDROCK_MIN_FRAME_BYTES;
    if headers_len > max_headers {
        anyhow::bail!("invalid Bedrock event-stream headers length {headers_len} for frame length {total_len}");
    }
    let message_crc_offset = total_len - 4;
    let message_crc = u32_be_at(frame, message_crc_offset).ok_or_else(|| anyhow::anyhow!("truncated Bedrock event-stream message CRC"))?;
    if crc32(&frame[..message_crc_offset]) != message_crc {
        anyhow::bail!("invalid Bedrock event-stream message CRC");
    }
    let headers_end = 12usize
        .checked_add(headers_len)
        .filter(|end| *end <= message_crc_offset)
        .ok_or_else(|| anyhow::anyhow!("invalid Bedrock event-stream headers length {headers_len} for frame length {total_len}"))?;
    let headers = parse_bedrock_headers(&frame[12..headers_end])?;
    let payload = frame[headers_end..message_crc_offset].to_vec();
    Ok(BedrockFrame { headers, payload })
}

/// Incremental AWS event-stream frame parser. Bytes accumulate until one or
/// more complete frames are available; frame length and CRC checks reject
/// malformed/oversized frames defensively.
#[derive(Default)]
struct BedrockEventStreamParser {
    buffer: Vec<u8>,
}

impl BedrockEventStreamParser {
    fn new() -> Self {
        Self::default()
    }

    fn push(&mut self, chunk: &[u8]) -> anyhow::Result<Vec<BedrockFrame>> {
        self.buffer.extend_from_slice(chunk);
        self.drain_frames()
    }

    fn finish(&self) -> anyhow::Result<()> {
        if self.buffer.is_empty() {
            Ok(())
        } else {
            anyhow::bail!(
                "incomplete Bedrock event-stream frame: {} bytes remain at end of stream",
                self.buffer.len()
            )
        }
    }

    fn drain_frames(&mut self) -> anyhow::Result<Vec<BedrockFrame>> {
        let mut frames = Vec::new();
        let mut offset = 0usize;
        let mut error = None;
        loop {
            let remaining = &self.buffer[offset..];
            if remaining.len() < 4 {
                break;
            }
            let total_len = u32::from_be_bytes([remaining[0], remaining[1], remaining[2], remaining[3]]) as usize;
            if total_len < BEDROCK_MIN_FRAME_BYTES {
                error = Some(anyhow::anyhow!("invalid Bedrock event-stream frame length {total_len}"));
                break;
            }
            if total_len > MAX_BEDROCK_FRAME_BYTES {
                error = Some(anyhow::anyhow!(
                    "Bedrock event-stream frame too large: {total_len} bytes (maximum {MAX_BEDROCK_FRAME_BYTES})"
                ));
                break;
            }
            if remaining.len() < total_len {
                break;
            }
            match parse_bedrock_frame(&remaining[..total_len]) {
                Ok(frame) => {
                    frames.push(frame);
                    offset += total_len;
                }
                Err(parse_error) => {
                    error = Some(parse_error);
                    break;
                }
            }
        }
        if offset > 0 {
            self.buffer.drain(..offset);
        }
        if let Some(error) = error {
            return Err(error);
        }
        Ok(frames)
    }
}

fn bedrock_finish_reason(reason: &str) -> String {
    match reason {
        "end_turn" | "stop_sequence" => "stop".to_owned(),
        "max_tokens" | "model_context_window_exceeded" => "length".to_owned(),
        "tool_use" => "tool_calls".to_owned(),
        "content_filtered" | "guardrail_intervened" => "content_filter".to_owned(),
        _ => "unknown".to_owned(),
    }
}

fn bedrock_frame_events(frame: &BedrockFrame) -> Vec<anyhow::Result<StreamEvent>> {
    let mut events = Vec::new();
    let message_type = frame.header_str(":message-type");
    if message_type == Some("error") {
        let code = frame.header_str(":error-code").unwrap_or_default();
        let message = frame.header_str(":error-message").unwrap_or_default();
        let text = match (code.is_empty(), message.is_empty()) {
            (true, true) => "Bedrock event-stream error".to_owned(),
            (true, false) => message.to_owned(),
            (false, true) => code.to_owned(),
            (false, false) => format!("{code}: {message}"),
        };
        events.push(Err(anyhow::anyhow!("bedrock stream error: {text}")));
        return events;
    }
    if message_type == Some("exception") {
        let exception_type = frame.header_str(":exception-type").unwrap_or("exception");
        let details = serde_json::from_slice::<Value>(&frame.payload).ok();
        let detail_message = details
            .as_ref()
            .and_then(|value| value.get("message").or_else(|| value.get("originalMessage")))
            .and_then(Value::as_str)
            .map(ToOwned::to_owned);
        let payload_text = crate::simd::lossy_utf8(&frame.payload);
        let payload_text = payload_text.trim();
        let text = if let Some(message) = detail_message {
            format!("{exception_type}: {message}")
        } else if payload_text.is_empty() {
            exception_type.to_owned()
        } else {
            format!("{exception_type}: {payload_text}")
        };
        events.push(Err(anyhow::anyhow!("bedrock stream error: {text}")));
        return events;
    }
    let event_type = match message_type {
        Some("event") | None => frame.header_str(":event-type"),
        _ => None,
    };
    let Some(event_type) = event_type else {
        return events;
    };
    if frame.payload.is_empty() {
        return events;
    }
    let parsed = match serde_json::from_slice::<Value>(&frame.payload) {
        Ok(value) => value,
        Err(error) => {
            events.push(Err(anyhow::anyhow!("bedrock stream payload is not valid JSON: {error}")));
            return events;
        }
    };
    if !parsed.is_object() {
        events.push(Err(anyhow::anyhow!("bedrock stream payload is not a JSON object")));
        return events;
    }
    match event_type {
        "contentBlockStart" => {
            if let Some(tool) = parsed.pointer("/start/toolUse") {
                let index = parsed
                    .get("contentBlockIndex")
                    .and_then(Value::as_u64)
                    .and_then(|index| usize::try_from(index).ok())
                    .unwrap_or(0);
                events.push(Ok(StreamEvent::ToolCallDelta {
                    index,
                    id: tool.get("toolUseId").and_then(Value::as_str).map(ToOwned::to_owned),
                    name: tool.get("name").and_then(Value::as_str).map(ToOwned::to_owned),
                    args_delta: String::new(),
                }));
            }
        }
        "contentBlockDelta" => {
            let index = parsed
                .get("contentBlockIndex")
                .and_then(Value::as_u64)
                .and_then(|index| usize::try_from(index).ok())
                .unwrap_or(0);
            if let Some(delta) = parsed.get("delta") {
                if let Some(text) = delta.get("text").and_then(Value::as_str).filter(|text| !text.is_empty()) {
                    events.push(Ok(StreamEvent::TextDelta(text.to_owned())));
                }
                if let Some(text) = delta
                    .get("reasoningContent")
                    .and_then(|reasoning| reasoning.get("text"))
                    .and_then(Value::as_str)
                    .filter(|text| !text.is_empty())
                {
                    events.push(Ok(StreamEvent::ReasoningDelta(text.to_owned())));
                }
                if let Some(tool) = delta.get("toolUse") {
                    let input = match tool.get("input") {
                        Some(Value::String(input)) => input.clone(),
                        Some(Value::Null) | None => String::new(),
                        Some(other) => other.to_string(),
                    };
                    if !input.is_empty() {
                        events.push(Ok(StreamEvent::ToolCallDelta {
                            index,
                            id: None,
                            name: None,
                            args_delta: input,
                        }));
                    }
                }
            }
        }
        "messageStop" => {
            if let Some(reason) = parsed.get("stopReason").and_then(Value::as_str) {
                if matches!(reason, "malformed_model_output" | "malformed_tool_use") {
                    events.push(Err(anyhow::anyhow!("bedrock stream stopped with {reason}")));
                } else {
                    events.push(Ok(StreamEvent::Done {
                        finish_reason: Some(bedrock_finish_reason(reason)),
                    }));
                }
            } else {
                events.push(Ok(StreamEvent::Done { finish_reason: None }));
            }
        }
        "metadata" => {
            if let Some(usage) = parsed.get("usage").filter(|usage| !usage.is_null()) {
                events.push(Ok(StreamEvent::Usage(usage.clone())));
            }
        }
        _ => {}
    }
    events
}

/// Convert a buffered JSON Converse reply into normalized events. Fallback
/// for proxies/servers that return a JSON response instead of the binary
/// event stream.
fn bedrock_non_stream_events(text: &str) -> Vec<anyhow::Result<StreamEvent>> {
    let Ok(value) = serde_json::from_str::<Value>(text) else {
        return Vec::new();
    };
    let mut events = Vec::new();
    if let Some(error) = value.get("error").filter(|error| !error.is_null()) {
        let message = error
            .get("message")
            .and_then(Value::as_str)
            .map_or_else(|| error.to_string(), ToOwned::to_owned);
        let message: String = message.chars().take(512).collect();
        events.push(Err(anyhow::anyhow!("bedrock stream error: {message}")));
        return events;
    }
    if let Some(usage) = value.get("usage").filter(|usage| !usage.is_null()) {
        events.push(Ok(StreamEvent::Usage(usage.clone())));
    }
    if let Some(content) = value.pointer("/output/message/content").and_then(Value::as_array) {
        for (index, block) in content.iter().enumerate() {
            if let Some(text) = block.get("text").and_then(Value::as_str).filter(|text| !text.is_empty()) {
                events.push(Ok(StreamEvent::TextDelta(text.to_owned())));
            }
            if let Some(text) = block
                .pointer("/reasoningContent/reasoningText/text")
                .and_then(Value::as_str)
                .filter(|text| !text.is_empty())
            {
                events.push(Ok(StreamEvent::ReasoningDelta(text.to_owned())));
            }
            if let Some(tool) = block.get("toolUse") {
                let input = match tool.get("input") {
                    Some(Value::String(input)) => input.clone(),
                    Some(other) => other.to_string(),
                    None => "{}".to_owned(),
                };
                events.push(Ok(StreamEvent::ToolCallDelta {
                    index,
                    id: tool.get("toolUseId").and_then(Value::as_str).map(ToOwned::to_owned),
                    name: tool.get("name").and_then(Value::as_str).map(ToOwned::to_owned),
                    args_delta: input,
                }));
            }
        }
    }
    if let Some(reason) = value.get("stopReason").and_then(Value::as_str) {
        events.push(Ok(StreamEvent::Done {
            finish_reason: Some(bedrock_finish_reason(reason)),
        }));
    }
    events
}

/// Buffered binary stream for Bedrock Converse: AWS event-stream frames are
/// decoded incrementally across arbitrary network chunk boundaries.
pub(crate) fn bedrock_event_stream<S>(stream: S) -> BoxStream
where
    S: futures_util::Stream<Item = Result<bytes::Bytes, reqwest::Error>> + Send + 'static,
{
    use futures_util::StreamExt;
    let init = (stream.boxed(), BedrockEventStreamParser::new(), VecDeque::new(), false);
    Box::pin(futures_util::stream::unfold(
        init,
        |(mut stream, mut parser, mut pending, mut done)| async move {
            loop {
                if let Some(event) = pending.pop_front() {
                    return Some((event, (stream, parser, pending, done)));
                }
                if done {
                    return None;
                }
                match stream.next().await {
                    Some(Ok(chunk)) => match parser.push(&chunk) {
                        Ok(frames) => {
                            for frame in &frames {
                                pending.extend(bedrock_frame_events(frame));
                            }
                        }
                        Err(error) => {
                            done = true;
                            return Some((Err(error), (stream, parser, pending, done)));
                        }
                    },
                    Some(Err(error)) => return Some((Err(error.into()), (stream, parser, pending, done))),
                    None => match parser.finish() {
                        Ok(()) => {
                            done = true;
                        }
                        Err(error) => {
                            done = true;
                            return Some((Err(error), (stream, parser, pending, done)));
                        }
                    },
                }
            }
        },
    ))
}

/// Buffered SSE stream for Gemini, using [`parse_google_sse_text`] over
/// complete chunks.
pub(crate) fn sse_google_stream<S>(stream: S) -> BoxStream
where
    S: futures_util::Stream<Item = Result<bytes::Bytes, reqwest::Error>> + Send + 'static,
{
    use futures_util::StreamExt;
    let init = (stream.boxed(), Vec::new(), std::collections::VecDeque::new(), 0usize, false);
    Box::pin(futures_util::stream::unfold(
        init,
        |(mut stream, mut buf, mut pending, mut tool_index, mut has_tool_calls)| async move {
            loop {
                if let Some(event) = pending.pop_front() {
                    return Some((event, (stream, buf, pending, tool_index, has_tool_calls)));
                }
                match stream.next().await {
                    Some(Ok(chunk)) => {
                        if !super::push_sse_chunk(&mut buf, &chunk) {
                            return Some((
                                Err(super::sse_line_overflow_error()),
                                (stream, buf, pending, tool_index, has_tool_calls),
                            ));
                        }
                        let complete = super::take_complete_sse_lines(&mut buf);
                        if complete.is_empty() {
                            continue;
                        }
                        for event in parse_google_sse_text_state(&complete, &mut tool_index, &mut has_tool_calls) {
                            pending.push_back(event);
                        }
                    }
                    Some(Err(error)) => {
                        return Some((Err(error.into()), (stream, buf, pending, tool_index, has_tool_calls)));
                    }
                    None => {
                        if buf.is_empty() {
                            return None;
                        }
                        let rest = super::take_sse_tail(&mut buf);
                        for event in parse_google_sse_text_state(&rest, &mut tool_index, &mut has_tool_calls) {
                            pending.push_back(event);
                        }
                        if let Some(event) = pending.pop_front() {
                            return Some((event, (stream, buf, pending, tool_index, has_tool_calls)));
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
    let init = (stream.boxed(), Vec::new(), std::collections::VecDeque::new(), false);
    Box::pin(futures_util::stream::unfold(
        init,
        |(mut stream, mut buf, mut pending, mut halted)| async move {
            loop {
                if let Some(event) = pending.pop_front() {
                    return Some((event, (stream, buf, pending, halted)));
                }
                if halted {
                    return None;
                }
                match stream.next().await {
                    Some(Ok(chunk)) => {
                        if !super::push_sse_chunk(&mut buf, &chunk) {
                            return Some((Err(super::sse_line_overflow_error()), (stream, buf, pending, true)));
                        }
                        let complete = super::take_complete_sse_lines(&mut buf);
                        if complete.is_empty() {
                            continue;
                        }
                        for event in super::go::parse_anthropic_sse_line(&complete) {
                            if super::go::is_schema_enforcement_error(&event) {
                                halted = true;
                            }
                            pending.push_back(event);
                        }
                    }
                    Some(Err(error)) => return Some((Err(error.into()), (stream, buf, pending, halted))),
                    None => {
                        if buf.is_empty() {
                            return None;
                        }
                        let rest = super::take_sse_tail(&mut buf);
                        for event in super::go::parse_anthropic_sse_line(&rest) {
                            if super::go::is_schema_enforcement_error(&event) {
                                halted = true;
                            }
                            pending.push_back(event);
                        }
                        if let Some(event) = pending.pop_front() {
                            return Some((event, (stream, buf, pending, halted)));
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
                    Some(event) => {
                        if matches!(&event, Err(error) if error.to_string().contains("schema_enforcement_failed")) {
                            exhausted = true;
                        }
                        return Some((event, (stream, calls, done, pending, exhausted)));
                    }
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
async fn response_stream(
    response: reqwest::Response,
    transport: Transport,
    custom_fields: std::collections::HashMap<String, String>,
) -> BoxStream {
    let content_type = response
        .headers()
        .get(reqwest::header::CONTENT_TYPE)
        .and_then(|value| value.to_str().ok())
        .map(str::to_ascii_lowercase)
        .unwrap_or_default();
    if transport == Transport::Bedrock {
        if content_type.contains("application/json") && !content_type.contains("eventstream") {
            return match response.text().await {
                Ok(text) => {
                    let events = bedrock_non_stream_events(&text);
                    assemble_tool_calls(Box::pin(futures_util::stream::iter(events)))
                }
                Err(error) => Box::pin(futures_util::stream::iter(vec![Err(error.into())])),
            };
        }
        return assemble_tool_calls(bedrock_event_stream(response.bytes_stream()));
    }
    let is_sse = content_type.contains("text/event-stream");
    if is_sse {
        return match transport {
            Transport::ChatCompletions | Transport::AzureChatCompletions | Transport::BedrockMantle | Transport::VercelGateway => {
                assemble_tool_calls(crate::providers::sse_openai_stream_with_custom(
                    response.bytes_stream(),
                    custom_fields,
                ))
            }
            Transport::OpenAiResponses => super::openrouter::responses_sse_stream(response.bytes_stream(), custom_fields),
            Transport::AnthropicMessages => assemble_tool_calls(sse_anthropic_stream(response.bytes_stream())),
            Transport::GoogleGenerateContent | Transport::GoogleVertex => sse_google_stream(response.bytes_stream()),
            Transport::Bedrock => unreachable!("bedrock handled above"),
        };
    }
    if transport == Transport::OpenAiResponses {
        return match response.text().await {
            Ok(text) => Box::pin(futures_util::stream::iter(super::openrouter::responses_non_stream_events(
                &text,
                &custom_fields,
            ))),
            Err(error) => Box::pin(futures_util::stream::iter(vec![Err(error.into())])),
        };
    }
    match response.text().await {
        Ok(text) => {
            let events: Vec<anyhow::Result<StreamEvent>> = if text.trim_start().starts_with("data:") {
                match transport {
                    Transport::ChatCompletions | Transport::AzureChatCompletions | Transport::BedrockMantle | Transport::VercelGateway => {
                        crate::providers::parse_sse_text_with_custom(&text, custom_fields)
                    }
                    Transport::OpenAiResponses => unreachable!("handled above"),
                    Transport::AnthropicMessages => super::go::parse_anthropic_sse_line(&text),
                    Transport::GoogleGenerateContent | Transport::GoogleVertex => parse_google_sse_text(&text),
                    Transport::Bedrock => unreachable!("bedrock handled above"),
                }
            } else {
                match transport {
                    Transport::ChatCompletions | Transport::AzureChatCompletions | Transport::BedrockMantle | Transport::VercelGateway => {
                        non_stream_events_with_custom(&text, &custom_fields)
                    }
                    Transport::OpenAiResponses => unreachable!("handled above"),
                    Transport::AnthropicMessages => anthropic_non_stream_events(&text),
                    Transport::GoogleGenerateContent | Transport::GoogleVertex => google_non_stream_events(&text),
                    Transport::Bedrock => unreachable!("bedrock handled above"),
                }
            };
            let stream = Box::pin(futures_util::stream::iter(events));
            match transport {
                Transport::ChatCompletions
                | Transport::AzureChatCompletions
                | Transport::AnthropicMessages
                | Transport::BedrockMantle
                | Transport::VercelGateway => assemble_tool_calls(stream),
                Transport::OpenAiResponses => stream,
                Transport::GoogleGenerateContent | Transport::GoogleVertex => stream,
                Transport::Bedrock => unreachable!("bedrock handled above"),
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

    fn transcribe<'a>(
        &'a self,
        model: &'a ModelInfo,
        input: TranscriptionInput,
    ) -> Pin<Box<dyn Future<Output = anyhow::Result<TranscriptionOutput>> + Send + 'a>> {
        Box::pin(async move {
            let (content_type, body) = crate::providers::transcription_form_payload(&model.model_id, &input)?;
            let headers = self.media_headers(model)?;
            let url = join_base_path(&self.base_url, "/audio/transcriptions");
            let response = self.media_post(model, &url, &headers, &content_type, body).await?;
            let value: Value = response
                .json()
                .await
                .with_context(|| format!("config provider {} transcription response was not valid JSON", self.id))?;
            crate::providers::parse_transcription_output(&value).map_err(|message| anyhow::anyhow!(message))
        })
    }

    fn speech<'a>(
        &'a self,
        model: &'a ModelInfo,
        input: SpeechInput,
    ) -> Pin<Box<dyn Future<Output = anyhow::Result<Vec<u8>>> + Send + 'a>> {
        Box::pin(async move {
            let headers = self.media_headers(model)?;
            let mut body = Map::new();
            body.insert("model".to_owned(), Value::String(model.model_id.clone()));
            body.insert("input".to_owned(), Value::String(input.text));
            if let Some(voice) = input.voice.filter(|value| !value.is_empty()) {
                body.insert("voice".to_owned(), Value::String(voice));
            }
            if let Some(format) = input.format.filter(|value| !value.is_empty()) {
                body.insert("response_format".to_owned(), Value::String(format));
            }
            if let Some(speed) = input.speed {
                body.insert("speed".to_owned(), json!(speed));
            }
            if let Some(language) = input.language.filter(|value| !value.is_empty()) {
                body.insert("language".to_owned(), Value::String(language));
            }
            if let Some(instructions) = input.instructions.filter(|value| !value.is_empty()) {
                body.insert("instructions".to_owned(), Value::String(instructions));
            }
            let url = join_base_path(&self.base_url, "/audio/speech");
            let payload = serde_json::to_vec(&Value::Object(body))?;
            let response = self.media_post(model, &url, &headers, "application/json", payload).await?;
            let bytes = response
                .bytes()
                .await
                .with_context(|| format!("config provider {} speech response body read failed", self.id))?;
            Ok(bytes.to_vec())
        })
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
        self.stream_chat_with_cache(
            model,
            messages.into_iter().map(Arc::new).collect(),
            None,
            0,
            tools,
            session_id,
            trace_headers,
        )
    }

    fn stream_chat_cached<'a>(
        &'a self,
        model: &'a ModelInfo,
        messages: Vec<Arc<ChatMessage>>,
        message_keys: &'a [u64],
        cache_epoch: u64,
        tools: &'a [ToolDef],
        session_id: &'a str,
        trace_headers: &'a [(String, String)],
    ) -> Pin<Box<dyn Future<Output = anyhow::Result<BoxStream>> + Send + 'a>> {
        self.stream_chat_with_cache(model, messages, Some(message_keys), cache_epoch, tools, session_id, trace_headers)
    }
}

impl ConfigProvider {
    fn stream_chat_with_cache<'a>(
        &'a self,
        model: &'a ModelInfo,
        messages: Vec<Arc<ChatMessage>>,
        message_keys: Option<&'a [u64]>,
        cache_epoch: u64,
        tools: &'a [ToolDef],
        session_id: &'a str,
        trace_headers: &'a [(String, String)],
    ) -> Pin<Box<dyn Future<Output = anyhow::Result<BoxStream>> + Send + 'a>> {
        Box::pin(async move {
            let custom_fields = crate::providers::freeform::custom_fields(model, tools);
            let can_cache_messages = !openai_chat_needs_full_lowering(model, &messages)
                && !messages
                    .iter()
                    .any(|message| crate::providers::tool_updates::parse_marker(message).is_some());
            let mut messages = Some(messages);
            let cached_keys = message_keys.filter(|keys| can_cache_messages && keys.len() == messages.as_ref().map_or(0, Vec::len));
            let serialize = |body: Value| -> anyhow::Result<crate::providers::JsonBody> {
                crate::providers::serialize_json_chunks(body).context("serialize config provider request body")
            };
            let build_chat_body = |messages: Vec<Arc<ChatMessage>>| -> anyhow::Result<crate::providers::JsonBody> {
                if let Some(keys) = cached_keys {
                    build_chat_body_cached(&self.id, model, messages, keys, cache_epoch, session_id, tools)
                        .with_context(|| format!("build config provider request body for model {}", model.model_id))
                } else {
                    let owned: Vec<ChatMessage> = messages.into_iter().map(|message| (*message).clone()).collect();
                    let body = build_body_owned(model, owned, tools)
                        .with_context(|| format!("build config provider request body for model {}", model.model_id))?;
                    serialize(body)
                }
            };
            let mut anthropic_betas: Vec<&'static str> = Vec::new();
            let route = self.transport.for_model(model);
            let (request_body, url) = match route {
                Transport::ChatCompletions | Transport::VercelGateway => (
                    build_chat_body(messages.take().unwrap_or_default())?,
                    join_base_path(&self.base_url, CHAT_COMPLETIONS_PATH),
                ),
                Transport::AnthropicMessages => {
                    let body = build_anthropic_body(model, messages.as_deref().unwrap_or(&[]), tools)
                        .with_context(|| format!("build config anthropic request body for model {}", model.model_id))?;
                    anthropic_betas = crate::providers::required_anthropic_betas(&body);
                    (serialize(body)?, anthropic_messages_url(&self.base_url))
                }
                Transport::OpenAiResponses => {
                    let owned: Vec<ChatMessage> = messages
                        .as_deref()
                        .unwrap_or(&[])
                        .iter()
                        .map(|message| (**message).clone())
                        .collect();
                    let mut response_model = model.clone();
                    let mut cleaned_settings = (*model.settings).clone();
                    if let Some(settings) = cleaned_settings.as_object_mut() {
                        settings.retain(|key, _| {
                            !RESERVED_BODY_KEYS.iter().any(|reserved| reserved.eq_ignore_ascii_case(key))
                                && !key.eq_ignore_ascii_case("provider")
                        });
                    }
                    response_model.settings = cleaned_settings.into();
                    let body = super::openrouter::build_responses_body(&response_model, &owned, tools)
                        .with_context(|| format!("build config responses request body for model {}", model.model_id))?;
                    (serialize(body)?, join_base_path(&self.base_url, "/responses"))
                }
                Transport::GoogleGenerateContent => {
                    let body = build_google_body(model, messages.as_deref().unwrap_or(&[]), tools)
                        .with_context(|| format!("build config google request body for model {}", model.model_id))?;
                    (serialize(body)?, google_stream_url(&self.base_url, &model.model_id))
                }
                Transport::GoogleVertex => {
                    let body = build_google_body(model, messages.as_deref().unwrap_or(&[]), tools)
                        .with_context(|| format!("build config google vertex request body for model {}", model.model_id))?;
                    let project = self.resolve_vertex_project().await?;
                    let location = self.vertex_location_value();
                    let default_publisher = model
                        .settings
                        .as_object()
                        .and_then(|settings| {
                            settings
                                .iter()
                                .find(|(key, _)| key.eq_ignore_ascii_case("publisher"))
                                .and_then(|(_, value)| value.as_str())
                                .map(str::trim)
                                .filter(|publisher| !publisher.is_empty())
                        })
                        .unwrap_or_else(|| self.vertex_publisher_value());
                    let (publisher, vertex_model) = vertex_model_target(&model.model_id, default_publisher);
                    let url = vertex_stream_url(&self.base_url, &project, &location, &publisher, &vertex_model);
                    (serialize(body)?, url)
                }
                Transport::AzureChatCompletions => (
                    build_chat_body(messages.take().unwrap_or_default())?,
                    azure_chat_url(&self.base_url, self.api_version.as_deref().unwrap_or(AZURE_DEFAULT_API_VERSION)),
                ),
                Transport::Bedrock => {
                    let body = build_bedrock_body(model, messages.as_deref().unwrap_or(&[]), tools)
                        .with_context(|| format!("build config bedrock request body for model {}", model.model_id))?;
                    (serialize(body)?, bedrock_converse_url(&self.base_url, &model.model_id))
                }
                Transport::BedrockMantle => (
                    build_chat_body(messages.take().unwrap_or_default())?,
                    join_base_path(&self.base_url, CHAT_COMPLETIONS_PATH),
                ),
            };
            // The request body is fully built: release the materialized model
            // transcript before sending the request.
            drop(messages);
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
            if route == Transport::AnthropicMessages && !anthropic_betas.is_empty() {
                crate::providers::merge_beta_header(&mut headers, &anthropic_betas);
            }
            for (name, value) in [
                ("x-opencode-session-id", session_id),
                ("x-opencode-session", session_id),
                ("x-session-affinity", session_id),
                ("X-Session-Id", session_id),
            ] {
                if !has_header(&headers, name) {
                    push_header(&mut headers, name, value);
                }
            }
            // OpenRouter-style trace handling: config headers win over
            // inbound trace context; first trace occurrence wins.
            for (name, value) in trace_headers {
                if !has_header(&headers, name) {
                    push_header(&mut headers, name, value);
                }
            }
            let api_key = self.resolved_api_key();
            let vercel_bearer = matches!(self.transport, Transport::VercelGateway | Transport::OpenAiResponses);
            match route {
                Transport::ChatCompletions | Transport::VercelGateway => {
                    if let Some(key) = api_key.as_deref().filter(|key| !key.is_empty())
                        && !has_header(&headers, "Authorization")
                    {
                        push_header(&mut headers, "Authorization", &format!("Bearer {key}"));
                    }
                }
                Transport::OpenAiResponses => {
                    if let Some(key) = api_key.as_deref().filter(|key| !key.is_empty())
                        && !has_header(&headers, "Authorization")
                    {
                        push_header(&mut headers, "Authorization", &format!("Bearer {key}"));
                    }
                }
                Transport::AnthropicMessages => {
                    if vercel_bearer {
                        if let Some(key) = api_key.as_deref().filter(|key| !key.is_empty())
                            && !has_header(&headers, "Authorization")
                        {
                            push_header(&mut headers, "Authorization", &format!("Bearer {key}"));
                        }
                    } else if let Some(key) = api_key.as_deref().filter(|key| !key.is_empty())
                        && !has_header(&headers, "x-api-key")
                    {
                        push_header(&mut headers, "x-api-key", key);
                    }
                    if !has_header(&headers, "anthropic-version") {
                        push_header(&mut headers, "anthropic-version", ANTHROPIC_VERSION);
                    }
                }
                Transport::GoogleGenerateContent => {
                    if let Some(key) = api_key.as_deref().filter(|key| !key.is_empty())
                        && !has_header(&headers, "x-goog-api-key")
                    {
                        push_header(&mut headers, "x-goog-api-key", key);
                    }
                }
                Transport::GoogleVertex => {
                    if !has_header(&headers, "Authorization") {
                        let token = self.vertex_access_token().await?;
                        push_header(&mut headers, "Authorization", &format!("Bearer {token}"));
                    }
                }
                Transport::AzureChatCompletions => {
                    if let Some(key) = api_key.as_deref().filter(|key| !key.is_empty())
                        && !has_header(&headers, "api-key")
                    {
                        push_header(&mut headers, "api-key", key);
                    }
                }
                Transport::Bedrock | Transport::BedrockMantle => {
                    if !has_header(&headers, "content-type") {
                        push_header(&mut headers, "content-type", "application/json");
                    }
                    let is_mantle = self.transport == Transport::BedrockMantle;
                    match self.resolve_bedrock_auth()? {
                        BedrockAuth::Bearer(token) => {
                            if !has_header(&headers, "Authorization") {
                                push_header(&mut headers, "Authorization", &format!("Bearer {token}"));
                            }
                        }
                        BedrockAuth::SigV4(credentials) => {
                            let region = if self.region.trim().is_empty() {
                                bedrock_region_from_env(is_mantle)
                            } else {
                                self.region.clone()
                            };
                            let datetime = current_amz_datetime();
                            let bytes = request_body.concat();
                            let signed = sign_aws_sigv4(
                                "POST",
                                &url,
                                &headers,
                                &bytes,
                                &credentials,
                                &region,
                                self.aws_sigv4_service(),
                                &datetime,
                            )
                            .with_context(|| {
                                format!(
                                    "sign config {} request for model {}",
                                    if is_mantle { "bedrock mantle" } else { "bedrock" },
                                    model.model_id
                                )
                            })?;
                            headers = signed.headers;
                        }
                        BedrockAuth::NoAuth => {}
                    }
                }
            }
            let needs_json_content_type = !has_header(&headers, "content-type");
            let needs_content_length = !has_header(&headers, "content-length");
            let content_length = request_body.len();
            let send = crate::providers::with_retry(&self.retry, || {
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
            });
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
                return Err(crate::providers::classify_provider_failure(
                    status,
                    &text,
                    &format!("config provider {}", self.id),
                ));
            }
            Ok(response_stream(response, route, custom_fields).await)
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

        // Google generative-ai selects Gemini streaming and defaults its base
        // URL; google-vertex selects the publisher-path Vertex transport.
        let google = ConfigProvider::from_config("google", &json!({"package": "aisdk:@ai-sdk/google", "settings": {"apiKey": "g"}}))
            .expect("google config provider");
        assert_eq!(google.transport, Transport::GoogleGenerateContent);
        assert_eq!(google.base_url, GOOGLE_DEFAULT_BASE_URL);
        let vertex = ConfigProvider::from_config(
            "vertex",
            &json!({
                "package": "aisdk:@ai-sdk/google-vertex",
                "settings": {
                    "baseURL": "http://127.0.0.1:9/v1",
                    "project": "proj-1",
                    "location": "europe-west4",
                    "apiKey": "vertex-token"
                }
            }),
        )
        .expect("vertex config provider");
        assert_eq!(vertex.transport, Transport::GoogleVertex);
        assert_eq!(vertex.base_url, "http://127.0.0.1:9/v1");
        assert_eq!(vertex.vertex_project.as_deref(), Some("proj-1"));
        assert_eq!(vertex.vertex_location, "europe-west4");
        let vertex_by_id = ConfigProvider::from_config(
            "google-vertex",
            &json!({"settings": {"project": "proj-1", "location": "europe-west4", "fetchModels": false}}),
        )
        .expect("vertex by id config provider");
        assert_eq!(vertex_by_id.transport, Transport::GoogleVertex);
        assert_eq!(vertex_by_id.base_url, "https://europe-west4-aiplatform.googleapis.com/v1");
        let vertex_global = ConfigProvider::from_config(
            "google-vertex",
            &json!({"settings": {"project": "proj-1", "location": "global", "fetchModels": false}}),
        )
        .expect("vertex global config provider");
        assert_eq!(vertex_global.base_url, "https://aiplatform.googleapis.com/v1");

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

        // Bedrock packages (case-insensitively) select the Converse
        // transport; a package-less `amazon-bedrock`/`bedrock` id does too,
        // and defaults its regional endpoint from settings.region.
        let bedrock = ConfigProvider::from_config(
            "bedrock",
            &json!({"package": "aisdk:@ai-sdk/amazon-bedrock", "settings": {"baseURL": "http://127.0.0.1:9/v1"}}),
        )
        .expect("bedrock config provider");
        assert_eq!(bedrock.transport, Transport::Bedrock);
        assert_eq!(bedrock.base_url, "http://127.0.0.1:9/v1");
        let opencode_bedrock = ConfigProvider::from_config(
            "bedrock-opencode",
            &json!({"package": "@opencode/ai/providers/Amazon-Bedrock", "settings": {"region": "eu-west-1"}}),
        )
        .expect("opencode bedrock config provider");
        assert_eq!(opencode_bedrock.transport, Transport::Bedrock);
        assert_eq!(opencode_bedrock.base_url, "https://bedrock-runtime.eu-west-1.amazonaws.com");
        assert_eq!(opencode_bedrock.region, "eu-west-1");
        let by_id = ConfigProvider::from_config(
            "amazon-bedrock",
            &json!({"settings": {"region": "us-west-2", "credentials": {"accessKeyId": "AKID", "secretAccessKey": "SECRET"}}}),
        )
        .expect("bedrock by id config provider");
        assert_eq!(by_id.transport, Transport::Bedrock);
        assert_eq!(by_id.base_url, "https://bedrock-runtime.us-west-2.amazonaws.com");
        assert_eq!(
            by_id
                .bedrock_credentials
                .as_ref()
                .map(|credentials| credentials.access_key_id.as_str()),
            Some("AKID")
        );
        let short_id = ConfigProvider::from_config("Bedrock", &json!({"settings": {"region": "ap-southeast-2"}}))
            .expect("bedrock short id config provider");
        assert_eq!(short_id.transport, Transport::Bedrock);
        assert_eq!(short_id.base_url, "https://bedrock-runtime.ap-southeast-2.amazonaws.com");

        // Bedrock Mantle packages/ids select the OpenAI-compatible transport
        // and derive the regional bedrock-mantle host.
        let mantle = ConfigProvider::from_config(
            "bedrock-mantle",
            &json!({"package": "aisdk:@ai-sdk/amazon-bedrock/mantle", "settings": {"region": "us-west-2", "apiKey": "bk"}}),
        )
        .expect("mantle config provider");
        assert_eq!(mantle.transport, Transport::BedrockMantle);
        assert_eq!(mantle.base_url, "https://bedrock-mantle.us-west-2.api.aws/v1");
        assert_eq!(mantle.region, "us-west-2");
        let mantle_by_id = ConfigProvider::from_config(
            "amazon-bedrock-mantle",
            &json!({"settings": {"region": "eu-west-1", "fetchModels": false}}),
        )
        .expect("mantle by id config provider");
        assert_eq!(mantle_by_id.transport, Transport::BedrockMantle);
        assert_eq!(mantle_by_id.base_url, "https://bedrock-mantle.eu-west-1.api.aws/v1");
        let mantle_endpoint = ConfigProvider::from_config(
            "bedrock-custom",
            &json!({
                "package": "aisdk:@ai-sdk/amazon-bedrock",
                "settings": {"region": "us-east-2", "endpoint": "mantle", "fetchModels": false}
            }),
        )
        .expect("mantle endpoint setting config provider");
        assert_eq!(mantle_endpoint.transport, Transport::BedrockMantle);
        assert_eq!(mantle_endpoint.base_url, "https://bedrock-mantle.us-east-2.api.aws/v1");

        // Unknown packages remain unclaimed.
        assert!(
            ConfigProvider::from_config(
                "unknown",
                &json!({"package": "aisdk:@ai-sdk/unknown", "settings": {"baseURL": "http://127.0.0.1:9/v1"}})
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

        let discovered = discover_config_models(&cfg, &crate::http_client()).await;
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

        let discovered = discover_config_models(&cfg, &crate::http_client()).await;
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

        let discovered = discover_config_models(&cfg, &crate::http_client()).await;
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
        if crate::types::env_var_compat("OPENCODE_RUST_CONFIG_PROVIDER_TEST_KEY").is_err() {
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
            freeform: None,
        };
        let body = build_body(&model, &messages, &[tool]).expect("body");
        assert_eq!(
            body["tools"],
            json!([{
                "type": "function",
                "function": {
                    "name": "get_weather",
                    "description": "Get the weather",
                    "parameters": {"type": "object"},
                    "strict": false
                }
            }])
        );
    }

    #[test]
    fn build_body_encodes_freeform_patch_custom_tool_and_replays_custom_calls() {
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
        let body = build_body(&model, &[], std::slice::from_ref(&tool)).expect("custom tool body");
        assert_eq!(
            body["tools"],
            json!([{
                "type": "custom",
                "custom": {
                    "name": "patch",
                    "description": "Patch files",
                    "format": {"type": "grammar", "grammar": {"syntax": "lark", "definition": grammar}}
                }
            }])
        );
        let replay = [ChatMessage {
            role: "assistant".into(),
            content: Some(json!(null)),
            tool_calls: Some(json!([{
                "id": "call_1",
                "type": "function",
                "function": {"name": "patch", "arguments": "{\"patchText\":\"raw patch\"}"}
            }])),
            tool_call_id: None,
            name: None,
        }];
        let body = build_body(&model, &replay, &[tool.clone()]).expect("replay body");
        assert_eq!(
            body["messages"][0]["tool_calls"],
            json!([{"id": "call_1", "type": "custom", "custom": {"name": "patch", "input": "raw patch"}}])
        );
        let body = build_body(&test_model(json!({})), &[], &[tool]).expect("json tool body");
        assert_eq!(body["tools"][0]["type"], json!("function"));
        assert_eq!(body["tools"][0]["function"]["name"], json!("patch"));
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
            freeform: None,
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
            freeform: None,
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
    fn provider_body_builders_match_for_owned_and_shared_messages() {
        let model = test_model(json!({
            "temperature": 0.2,
            "max_tokens": 128,
            "thinkingConfig": {"thinkingBudget": 64}
        }));
        let tool = ToolDef {
            name: "lookup".into(),
            description: "Look things up".into(),
            parameters: json!({"type": "object", "properties": {"q": {"type": "string"}}}),
            freeform: None,
        };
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
        let messages = vec![
            ChatMessage::text("system", "be terse"),
            ChatMessage {
                role: "user".into(),
                content: Some(json!([
                    {"type": "text", "text": "hello"},
                    {"type": "image_url", "image_url": {"url": "data:image/png;base64,AAEC"}}
                ])),
                tool_calls: None,
                tool_call_id: None,
                name: None,
            },
            assistant,
            ChatMessage {
                role: "tool".into(),
                content: Some(json!("found")),
                tool_calls: None,
                tool_call_id: Some("call_1".into()),
                name: None,
            },
            ChatMessage {
                role: "function".into(),
                content: Some(json!("also")),
                tool_calls: None,
                tool_call_id: Some("call_2".into()),
                name: None,
            },
        ];
        let shared: Vec<Arc<ChatMessage>> = messages.iter().cloned().map(Arc::new).collect();
        let tools = std::slice::from_ref(&tool);

        let owned_anthropic = build_anthropic_body(&model, &messages, tools).expect("owned anthropic body");
        let shared_anthropic = build_anthropic_body(&model, &shared, tools).expect("shared anthropic body");
        assert_eq!(
            serde_json::to_vec(&owned_anthropic).expect("serialize owned anthropic"),
            serde_json::to_vec(&shared_anthropic).expect("serialize shared anthropic"),
        );

        let owned_google = build_google_body(&model, &messages, tools).expect("owned google body");
        let shared_google = build_google_body(&model, &shared, tools).expect("shared google body");
        assert_eq!(
            serde_json::to_vec(&owned_google).expect("serialize owned google"),
            serde_json::to_vec(&shared_google).expect("serialize shared google"),
        );

        let owned_bedrock = build_bedrock_body(&model, &messages, tools).expect("owned bedrock body");
        let shared_bedrock = build_bedrock_body(&model, &shared, tools).expect("shared bedrock body");
        assert_eq!(
            serde_json::to_vec(&owned_bedrock).expect("serialize owned bedrock"),
            serde_json::to_vec(&shared_bedrock).expect("serialize shared bedrock"),
        );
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
        spawn_binary_fake_server(status, reason, content_type, body.into_bytes())
    }

    fn spawn_binary_fake_server(status: u16, reason: &str, content_type: &str, body: Vec<u8>) -> FakeServer {
        spawn_fake_server_bytes_sequence(vec![(status, reason.to_owned(), content_type.to_owned(), Vec::new(), body)])
    }

    /// One fake response: status, reason, content type, extra headers, body.
    type FakeResponse = (u16, String, String, Vec<(String, String)>, String);

    /// Fake server answering consecutive connections with `responses`, so a
    /// retry test can return 429 first and 200 on the retried request.
    fn spawn_fake_server_sequence(responses: Vec<FakeResponse>) -> FakeServer {
        let responses = responses
            .into_iter()
            .map(|(status, reason, content_type, extra_headers, body)| (status, reason, content_type, extra_headers, body.into_bytes()))
            .collect();
        spawn_fake_server_bytes_sequence(responses)
    }

    fn spawn_fake_server_bytes_sequence(responses: Vec<(u16, String, String, Vec<(String, String)>, Vec<u8>)>) -> FakeServer {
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
                )
                .into_bytes();
                for (name, value) in extra_headers {
                    response.extend_from_slice(format!("{name}: {value}\r\n").as_bytes());
                }
                response.extend_from_slice(b"\r\n");
                response.extend_from_slice(&body);
                let _ = stream.write_all(&response);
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

    fn vercel_test_model(provider: &str, id: &str, settings: Value) -> ModelInfo {
        ModelInfo {
            id: id.into(),
            model_id: id.into(),
            provider_id: provider.into(),
            model_type: "chat".into(),
            family: None,
            name: id.into(),
            package: None,
            settings: settings.into(),
            headers: BTreeMap::new().into(),
            capabilities: json!({"tools": true}).into(),
            variants: Arc::from([]),
            cost: None,
            limit: Some(json!({"output": 4096}).into()),
            enabled: true,
            status: None,
        }
    }

    #[tokio::test]
    async fn vercel_responses_non_stream_reply_emits_text_and_tool_calls() {
        let reply = json!({
            "id": "resp_1",
            "status": "completed",
            "output": [
                {
                    "type": "message",
                    "role": "assistant",
                    "content": [{"type": "output_text", "text": "Hello from Vercel"}]
                },
                {
                    "type": "function_call",
                    "call_id": "call_1",
                    "name": "lookup",
                    "arguments": "{\"q\":\"x\"}"
                }
            ],
            "usage": {"input_tokens": 3, "output_tokens": 2}
        });
        let server = spawn_fake_server(200, "OK", "application/json", reply.to_string());
        let provider = ConfigProvider::from_config(
            "vercel",
            &json!({"options": {"apiKey": "vck_test", "baseURL": server.base_url.clone()}}),
        )
        .expect("vercel provider");
        let model = vercel_test_model(
            "vercel",
            "openai/gpt-5.4",
            json!({"baseURL": server.base_url, "fetchModels": false}),
        );
        let messages = [ChatMessage::text("user", "hello")];
        let stream = provider
            .stream_chat(&model, &messages, &[], "session-vercel", &[])
            .await
            .expect("stream_chat succeeds");
        let events = collect(stream).await;
        assert!(
            events
                .iter()
                .any(|event| matches!(event, StreamEvent::TextDelta(text) if text == "Hello from Vercel")),
            "non-stream reply text must surface: {events:?}"
        );
        assert!(
            events.iter().any(|event| matches!(
                event,
                StreamEvent::ToolCallDelta { id: Some(id), name: Some(name), args_delta, .. }
                    if id == "call_1" && name == "lookup" && args_delta == "{\"q\":\"x\"}"
            )),
            "non-stream reply tool call must surface: {events:?}"
        );
        assert!(events.iter().any(|event| matches!(
            event,
            StreamEvent::Done { finish_reason: Some(reason) } if reason == "tool_calls"
        )));
        assert!(events.iter().any(|event| matches!(event, StreamEvent::Usage(_))));
        let captured = server.captured_body();
        assert_eq!(captured["stream"], json!(true));
        assert!(
            captured.get("fetchModels").is_none(),
            "provider config keys must not leak into responses body: {captured}"
        );
    }

    #[tokio::test]
    async fn vercel_responses_body_drops_all_provider_setting_keys() {
        let server = spawn_fake_server(200, "OK", "application/json", "{}".into());
        let provider = ConfigProvider::from_config(
            "vercel",
            &json!({"options": {"apiKey": "vck_test", "baseURL": server.base_url.clone()}}),
        )
        .expect("vercel provider");
        let mut model = vercel_test_model(
            "vercel",
            "openai/gpt-5.4",
            json!({
                "baseURL": server.base_url,
                "fetchModels": false,
                "apiVersion": "v1",
                "region": "us-east-1",
                "endpoint": "https://example.test",
                "project": "proj",
                "provider": "vercel"
            }),
        );
        model.limit = Some(json!({"output": 4096}).into());
        let messages = [ChatMessage::text("user", "hello")];
        let stream = provider
            .stream_chat(&model, &messages, &[], "session-vercel", &[])
            .await
            .expect("stream_chat succeeds");
        let _ = collect(stream).await;
        let captured = server.captured_body();
        for dropped in ["baseURL", "fetchModels", "apiVersion", "region", "endpoint", "project", "provider"] {
            assert!(captured.get(dropped).is_none(), "{dropped} leaked into responses body: {captured}");
        }
        assert_eq!(captured["model"], json!("openai/gpt-5.4"));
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
            freeform: None,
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

    fn push_test_header(out: &mut Vec<u8>, name: &str, value_type: u8, value: &[u8]) {
        out.push(name.len() as u8);
        out.extend_from_slice(name.as_bytes());
        out.push(value_type);
        match value_type {
            0 | 1 => {}
            6 | 7 => {
                out.extend_from_slice(&(value.len() as u16).to_be_bytes());
                out.extend_from_slice(value);
            }
            _ => out.extend_from_slice(value),
        }
    }

    fn encode_bedrock_frame_raw(headers: &[u8], payload: &[u8]) -> Vec<u8> {
        let total_len = 12 + headers.len() + payload.len() + 4;
        let mut frame = Vec::with_capacity(total_len);
        frame.extend_from_slice(&(total_len as u32).to_be_bytes());
        frame.extend_from_slice(&(headers.len() as u32).to_be_bytes());
        let prelude_crc = crc32(&frame[..8]);
        frame.extend_from_slice(&prelude_crc.to_be_bytes());
        frame.extend_from_slice(headers);
        frame.extend_from_slice(payload);
        let message_crc = crc32(&frame);
        frame.extend_from_slice(&message_crc.to_be_bytes());
        frame
    }

    fn encode_bedrock_event_frame(event_type: &str, payload: Value) -> Vec<u8> {
        let mut headers = Vec::new();
        push_test_header(&mut headers, ":event-type", 7, event_type.as_bytes());
        push_test_header(&mut headers, ":content-type", 7, b"application/json");
        push_test_header(&mut headers, ":message-type", 7, b"event");
        encode_bedrock_frame_raw(&headers, payload.to_string().as_bytes())
    }

    fn bedrock_wire_event_body() -> Vec<u8> {
        let frames = [
            encode_bedrock_event_frame("messageStart", json!({"role": "assistant"})),
            encode_bedrock_event_frame("contentBlockDelta", json!({"contentBlockIndex": 0, "delta": {"text": "Hel"}})),
            encode_bedrock_event_frame("contentBlockDelta", json!({"contentBlockIndex": 0, "delta": {"text": "lo"}})),
            encode_bedrock_event_frame("contentBlockStop", json!({"contentBlockIndex": 0})),
            encode_bedrock_event_frame("messageStop", json!({"stopReason": "end_turn"})),
            encode_bedrock_event_frame(
                "metadata",
                json!({"usage": {"inputTokens": 3, "outputTokens": 2, "totalTokens": 5}}),
            ),
        ];
        frames.concat()
    }

    #[test]
    fn bedrock_converse_url_encodes_model_and_preserves_base_override() {
        assert_eq!(
            bedrock_converse_url("https://bedrock-runtime.us-east-1.amazonaws.com", "us.amazon.nova-micro-v1:0"),
            "https://bedrock-runtime.us-east-1.amazonaws.com/model/us.amazon.nova-micro-v1%3A0/converse-stream"
        );
        assert_eq!(
            bedrock_converse_url("https://proxy.test/bedrock?x=1", "global.anthropic.claude-opus-4-1-20250805-v1:0"),
            "https://proxy.test/bedrock/model/global.anthropic.claude-opus-4-1-20250805-v1%3A0/converse-stream?x=1"
        );
        assert_eq!(
            percent_encode_path_segment("arn:aws:bedrock:us-east-1:123:application-inference-profile/abc"),
            "arn%3Aaws%3Abedrock%3Aus-east-1%3A123%3Aapplication-inference-profile%2Fabc"
        );
    }

    #[test]
    fn sigv4_matches_aws_documented_get_example() {
        let credentials = BedrockCredentials {
            access_key_id: "AKIAIOSFODNN7EXAMPLE".into(),
            secret_access_key: "wJalrXUtnFEMI/K7MDENG/bPxRfiCYEXAMPLEKEY".into(),
            session_token: None,
        };
        let empty_hash = "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855";
        let headers = vec![
            ("range".to_string(), "bytes=0-9".to_string()),
            ("x-amz-content-sha256".to_string(), empty_hash.to_string()),
            ("x-amz-date".to_string(), "20130524T000000Z".to_string()),
        ];
        let signed = sign_aws_sigv4(
            "GET",
            "https://examplebucket.s3.amazonaws.com/test.txt",
            &headers,
            b"",
            &credentials,
            "us-east-1",
            "s3",
            "20130524T000000Z",
        )
        .expect("sigv4 GET example");

        let expected_canonical = format!(
            "GET\n/test.txt\n\nhost:examplebucket.s3.amazonaws.com\nrange:bytes=0-9\nx-amz-content-sha256:{empty_hash}\nx-amz-date:20130524T000000Z\n\nhost;range;x-amz-content-sha256;x-amz-date\n{empty_hash}"
        );
        assert_eq!(signed.canonical_request, expected_canonical);
        assert_eq!(signed.signature, "f0e8bdb87c964420e857bd35b5d6ed310bd44f0170aba48dd91039c6036bdb41");
        let authorization = signed
            .headers
            .iter()
            .find(|(name, _)| name.eq_ignore_ascii_case("Authorization"))
            .map(|(_, value)| value.as_str())
            .expect("authorization header");
        assert_eq!(
            authorization,
            "AWS4-HMAC-SHA256 Credential=AKIAIOSFODNN7EXAMPLE/20130524/us-east-1/s3/aws4_request, SignedHeaders=host;range;x-amz-content-sha256;x-amz-date, Signature=f0e8bdb87c964420e857bd35b5d6ed310bd44f0170aba48dd91039c6036bdb41"
        );
    }

    #[test]
    fn sigv4_bedrock_post_sorts_headers_double_encodes_path_and_uses_session_token() {
        let credentials = BedrockCredentials {
            access_key_id: "AKIDEXAMPLE".into(),
            secret_access_key: "SECRETKEYEXAMPLE".into(),
            session_token: Some("SESSIONTOKEN".into()),
        };
        let headers = vec![
            ("content-type".to_string(), "application/json".to_string()),
            ("x-opencode-session".to_string(), "session-1".to_string()),
        ];
        let signed = sign_aws_sigv4(
            "POST",
            "https://bedrock-runtime.us-east-1.amazonaws.com/model/us.amazon.nova-micro-v1%3A0/converse-stream",
            &headers,
            br#"{"hello":"world"}"#,
            &credentials,
            "us-east-1",
            "bedrock",
            "20240102T030405Z",
        )
        .expect("sigv4 Bedrock post");

        let expected_canonical = "POST\n/model/us.amazon.nova-micro-v1%253A0/converse-stream\n\ncontent-type:application/json\nhost:bedrock-runtime.us-east-1.amazonaws.com\nx-amz-date:20240102T030405Z\nx-amz-security-token:SESSIONTOKEN\nx-opencode-session:session-1\n\ncontent-type;host;x-amz-date;x-amz-security-token;x-opencode-session\n93a23971a914e5eacbf0a8d25154cda309c3c1c72fbb9914d47c60f3cb681588";
        assert_eq!(signed.canonical_request, expected_canonical);
        assert_eq!(
            signed.string_to_sign,
            "AWS4-HMAC-SHA256\n20240102T030405Z\n20240102/us-east-1/bedrock/aws4_request\n9fe3b53d25ab7d80b7b972e8dccf900349f32d76a3500e59cf32d5f061033ab0"
        );
        assert_eq!(signed.signature, "421128f59ceb9328792158688b15c38d7f3efb1dc6956faa20b9a57bb1c0a876");
        assert_eq!(
            signed
                .headers
                .iter()
                .find(|(name, _)| name.eq_ignore_ascii_case("Authorization"))
                .map(|(_, value)| value.as_str()),
            Some(
                "AWS4-HMAC-SHA256 Credential=AKIDEXAMPLE/20240102/us-east-1/bedrock/aws4_request, SignedHeaders=content-type;host;x-amz-date;x-amz-security-token;x-opencode-session, Signature=421128f59ceb9328792158688b15c38d7f3efb1dc6956faa20b9a57bb1c0a876"
            )
        );
        assert_eq!(
            signed
                .headers
                .iter()
                .filter(|(name, _)| name.eq_ignore_ascii_case("content-type"))
                .count(),
            1
        );
        assert!(
            signed
                .headers
                .iter()
                .any(|(name, value)| name == "host" && value == "bedrock-runtime.us-east-1.amazonaws.com")
        );
        assert!(
            signed
                .headers
                .iter()
                .any(|(name, value)| name == "x-amz-date" && value == "20240102T030405Z")
        );
        assert!(
            signed
                .headers
                .iter()
                .any(|(name, value)| name == "x-amz-security-token" && value == "SESSIONTOKEN")
        );
    }

    #[test]
    fn format_amz_datetime_and_crc32_match_known_vectors() {
        assert_eq!(format_amz_datetime(0), "19700101T000000Z");
        assert_eq!(format_amz_datetime(1_704_164_645), "20240102T030405Z");
        assert_eq!(crc32(b"123456789"), 0xcbf4_3926);
    }

    #[test]
    fn bedrock_event_stream_parser_parses_header_types_and_frames() {
        let mut headers = Vec::new();
        push_test_header(&mut headers, "str", 7, b"hello");
        push_test_header(&mut headers, "bool-true", 0, &[]);
        push_test_header(&mut headers, "bool-false", 1, &[]);
        push_test_header(&mut headers, "byte", 2, &[0xfe]);
        push_test_header(&mut headers, "short", 3, &(-2i16).to_be_bytes());
        push_test_header(&mut headers, "int", 4, &0x0102_0304i32.to_be_bytes());
        push_test_header(&mut headers, "long", 5, &(-5i64).to_be_bytes());
        push_test_header(&mut headers, "bytes", 6, &[1, 2, 3]);
        push_test_header(&mut headers, "timestamp", 8, &1_704_164_645i64.to_be_bytes());
        let uuid = [0u8, 1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12, 13, 14, 15];
        push_test_header(&mut headers, "uuid", 9, &uuid);
        let frame = encode_bedrock_frame_raw(&headers, b"payload");
        let mut parser = BedrockEventStreamParser::new();
        let frames = parser.push(&frame).expect("parse frame");
        assert_eq!(frames.len(), 1);
        assert_eq!(frames[0].payload, b"payload".to_vec());
        assert_eq!(frames[0].headers.get("str"), Some(&BedrockHeaderValue::String("hello".into())));
        assert_eq!(frames[0].headers.get("bool-true"), Some(&BedrockHeaderValue::Bool(true)));
        assert_eq!(frames[0].headers.get("bool-false"), Some(&BedrockHeaderValue::Bool(false)));
        assert_eq!(frames[0].headers.get("byte"), Some(&BedrockHeaderValue::Byte(-2)));
        assert_eq!(frames[0].headers.get("short"), Some(&BedrockHeaderValue::Short(-2)));
        assert_eq!(frames[0].headers.get("int"), Some(&BedrockHeaderValue::Int(0x0102_0304)));
        assert_eq!(frames[0].headers.get("long"), Some(&BedrockHeaderValue::Long(-5)));
        assert_eq!(frames[0].headers.get("bytes"), Some(&BedrockHeaderValue::ByteArray(vec![1, 2, 3])));
        assert_eq!(
            frames[0].headers.get("timestamp"),
            Some(&BedrockHeaderValue::Timestamp(1_704_164_645))
        );
        assert_eq!(frames[0].headers.get("uuid"), Some(&BedrockHeaderValue::Uuid(uuid)));
        assert!(parser.finish().is_ok());
    }

    #[test]
    fn bedrock_event_stream_parser_handles_split_and_multiple_frames() {
        let first = encode_bedrock_event_frame("contentBlockDelta", json!({"contentBlockIndex": 0, "delta": {"text": "Hel"}}));
        let second = encode_bedrock_event_frame("contentBlockDelta", json!({"contentBlockIndex": 0, "delta": {"text": "lo"}}));
        let mut combined = first.clone();
        combined.extend_from_slice(&second);

        let mut parser = BedrockEventStreamParser::new();
        assert!(parser.push(&combined[..5]).expect("partial prelude").is_empty());
        assert!(parser.push(&combined[5..first.len() - 3]).expect("split frame").is_empty());
        let frames = parser.push(&combined[first.len() - 3..]).expect("remaining frames");
        assert_eq!(frames.len(), 2);
        assert_eq!(frames[0].header_str(":event-type"), Some("contentBlockDelta"));
        assert!(parser.finish().is_ok());

        let mut split_parser = BedrockEventStreamParser::new();
        let frames = split_parser.push(&combined).expect("all frames in one chunk");
        assert_eq!(frames.len(), 2);
        assert_eq!(frames[1].header_str(":event-type"), Some("contentBlockDelta"));
    }

    #[test]
    fn bedrock_event_stream_maps_text_reasoning_tools_usage_and_done() {
        let frames = [
            encode_bedrock_event_frame("messageStart", json!({"role": "assistant"})),
            encode_bedrock_event_frame("contentBlockDelta", json!({"contentBlockIndex": 0, "delta": {"text": "Hel"}})),
            encode_bedrock_event_frame(
                "contentBlockDelta",
                json!({"contentBlockIndex": 0, "delta": {"reasoningContent": {"text": "think"}}}),
            ),
            encode_bedrock_event_frame(
                "contentBlockStart",
                json!({"contentBlockIndex": 1, "start": {"toolUse": {"toolUseId": "toolu_1", "name": "lookup"}}}),
            ),
            encode_bedrock_event_frame(
                "contentBlockDelta",
                json!({"contentBlockIndex": 1, "delta": {"toolUse": {"input": "{\"q\":"}}}),
            ),
            encode_bedrock_event_frame(
                "contentBlockDelta",
                json!({"contentBlockIndex": 1, "delta": {"toolUse": {"input": "\"x\"}"}}}),
            ),
            encode_bedrock_event_frame("contentBlockStop", json!({"contentBlockIndex": 1})),
            encode_bedrock_event_frame("messageStop", json!({"stopReason": "tool_use"})),
            encode_bedrock_event_frame(
                "metadata",
                json!({"usage": {"inputTokens": 3, "outputTokens": 2, "totalTokens": 5}}),
            ),
        ];
        let mut parser = BedrockEventStreamParser::new();
        let frames = parser.push(&frames.concat()).expect("parse event frames");
        let events: Vec<StreamEvent> = frames
            .iter()
            .flat_map(bedrock_frame_events)
            .map(|event| event.expect("bedrock event"))
            .collect();
        assert!(matches!(&events[0], StreamEvent::TextDelta(text) if text == "Hel"));
        assert!(matches!(&events[1], StreamEvent::ReasoningDelta(text) if text == "think"));
        assert!(matches!(
            &events[2],
            StreamEvent::ToolCallDelta { index: 1, id: Some(id), name: Some(name), args_delta }
                if id == "toolu_1" && name == "lookup" && args_delta.is_empty()
        ));
        assert!(matches!(
            &events[3],
            StreamEvent::ToolCallDelta { index: 1, id: None, name: None, args_delta } if args_delta == "{\"q\":"
        ));
        assert!(matches!(
            &events[4],
            StreamEvent::ToolCallDelta { index: 1, id: None, name: None, args_delta } if args_delta == "\"x\"}"
        ));
        assert!(matches!(&events[5], StreamEvent::Done { finish_reason: Some(reason) } if reason == "tool_calls"));
        assert!(matches!(
            &events[6],
            StreamEvent::Usage(usage)
                if usage["inputTokens"] == json!(3)
                    && usage["outputTokens"] == json!(2)
                    && usage["totalTokens"] == json!(5)
        ));
    }

    #[test]
    fn bedrock_event_stream_reports_error_and_exception_frames() {
        let mut error_headers = Vec::new();
        push_test_header(&mut error_headers, ":message-type", 7, b"error");
        push_test_header(&mut error_headers, ":error-code", 7, b"AccessDeniedException");
        push_test_header(&mut error_headers, ":error-message", 7, b"nope");
        let error_frame = BedrockFrame {
            headers: parse_bedrock_headers(&error_headers).expect("parse error headers"),
            payload: Vec::new(),
        };
        let error_events = bedrock_frame_events(&error_frame);
        assert_eq!(error_events.len(), 1);
        let message = error_events[0].as_ref().expect_err("error frame").to_string();
        assert!(message.contains("AccessDeniedException"), "{message}");
        assert!(message.contains("nope"), "{message}");

        let mut exception_headers = Vec::new();
        push_test_header(&mut exception_headers, ":message-type", 7, b"exception");
        push_test_header(&mut exception_headers, ":exception-type", 7, b"throttlingException");
        let exception_frame = BedrockFrame {
            headers: parse_bedrock_headers(&exception_headers).expect("parse exception headers"),
            payload: br#"{"message":"slow down"}"#.to_vec(),
        };
        let exception_events = bedrock_frame_events(&exception_frame);
        assert_eq!(exception_events.len(), 1);
        let message = exception_events[0].as_ref().expect_err("exception frame").to_string();
        assert!(message.contains("throttlingException"), "{message}");
        assert!(message.contains("slow down"), "{message}");
    }

    #[test]
    fn bedrock_event_stream_rejects_malformed_and_oversized_frames() {
        let mut tiny = BedrockEventStreamParser::new();
        let error = tiny.push(&8u32.to_be_bytes()).expect_err("tiny frame length");
        assert!(error.to_string().contains("invalid Bedrock event-stream frame length"), "{error}");

        let mut oversized = BedrockEventStreamParser::new();
        let error = oversized
            .push(&((MAX_BEDROCK_FRAME_BYTES + 1) as u32).to_be_bytes())
            .expect_err("oversized frame");
        assert!(error.to_string().contains("frame too large"), "{error}");

        let valid_frame = encode_bedrock_event_frame("messageStart", json!({"role": "assistant"}));

        let mut bad_prelude = valid_frame.clone();
        bad_prelude[8] ^= 0xff;
        let error = BedrockEventStreamParser::new().push(&bad_prelude).expect_err("bad prelude crc");
        assert!(error.to_string().contains("prelude CRC"), "{error}");

        let mut bad_message = valid_frame.clone();
        let last = bad_message.len() - 1;
        bad_message[last] ^= 0xff;
        let error = BedrockEventStreamParser::new().push(&bad_message).expect_err("bad message crc");
        assert!(error.to_string().contains("message CRC"), "{error}");

        let mut bad_headers_len = valid_frame.clone();
        let total_len = u32::from_be_bytes([bad_headers_len[0], bad_headers_len[1], bad_headers_len[2], bad_headers_len[3]]);
        bad_headers_len[4..8].copy_from_slice(&total_len.to_be_bytes());
        let prelude_crc = crc32(&bad_headers_len[..8]);
        bad_headers_len[8..12].copy_from_slice(&prelude_crc.to_be_bytes());
        let error = BedrockEventStreamParser::new()
            .push(&bad_headers_len)
            .expect_err("bad headers length");
        assert!(error.to_string().contains("headers length"), "{error}");

        let mut unknown_header = Vec::new();
        push_test_header(&mut unknown_header, "bad", 99, &[]);
        let unknown_frame = encode_bedrock_frame_raw(&unknown_header, b"{}");
        let error = BedrockEventStreamParser::new()
            .push(&unknown_frame)
            .expect_err("unknown header type");
        assert!(error.to_string().contains("header value type 99"), "{error}");

        let truncated_header_frame = encode_bedrock_frame_raw(&[5, b'a', b'b'], b"");
        let error = BedrockEventStreamParser::new()
            .push(&truncated_header_frame)
            .expect_err("truncated header");
        assert!(error.to_string().contains("truncated"), "{error}");

        let mut incomplete = BedrockEventStreamParser::new();
        assert!(
            incomplete
                .push(&valid_frame[..valid_frame.len() - 1])
                .expect("partial frame buffered")
                .is_empty()
        );
        let error = incomplete.finish().expect_err("incomplete stream");
        assert!(error.to_string().contains("incomplete Bedrock event-stream frame"), "{error}");
    }

    #[tokio::test]
    async fn bedrock_event_stream_handles_split_chunks_and_incomplete_tail() {
        let body = bedrock_wire_event_body();
        let chunks = vec![
            body[..7].to_vec(),
            body[7..body.len() - 3].to_vec(),
            body[body.len() - 3..].to_vec(),
        ];
        let stream = futures_util::stream::iter(
            chunks
                .into_iter()
                .map(|chunk| Ok::<bytes::Bytes, reqwest::Error>(bytes::Bytes::from(chunk))),
        );
        let events = collect(bedrock_event_stream(stream)).await;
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
            StreamEvent::Done { finish_reason: Some(reason) } if reason == "stop"
        )));
        assert!(events.iter().any(|event| matches!(
            event,
            StreamEvent::Usage(usage) if usage["inputTokens"] == json!(3)
        )));

        let partial_frame = encode_bedrock_event_frame("messageStop", json!({"stopReason": "end_turn"}));
        let truncated = partial_frame[..partial_frame.len() - 2].to_vec();
        let stream = futures_util::stream::iter(vec![Ok::<bytes::Bytes, reqwest::Error>(bytes::Bytes::from(truncated))]);
        let results = collect_results(bedrock_event_stream(stream)).await;
        assert_eq!(results.len(), 1);
        let message = results[0].as_ref().expect_err("incomplete tail").to_string();
        assert!(message.contains("incomplete Bedrock event-stream frame"), "{message}");
    }

    #[test]
    fn build_bedrock_body_maps_system_messages_tools_and_inference_config() {
        let mut model = test_model(json!({
            "baseURL": "http://evil.test/v1",
            "apiKey": "secret",
            "headers": {"x": "y"},
            "timeout": 5000,
            "region": "us-west-2",
            "temperature": 0.2,
            "max_tokens": 128,
            "top_p": 0.9,
            "stop": ["END"],
            "top_k": 40,
            "model": "evil/model",
            "stream": false,
            "stream_options": {"include_usage": true}
        }));
        model.model_id = "us.amazon.nova-micro-v1:0".into();
        let assistant = ChatMessage {
            role: "assistant".into(),
            content: Some(json!("thinking")),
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
        let second_tool_result = ChatMessage {
            role: "function".into(),
            content: Some(json!("also")),
            tool_calls: None,
            tool_call_id: Some("call_2".into()),
            name: None,
        };
        let messages = [
            ChatMessage::text("system", "be terse"),
            ChatMessage::text("developer", "and kind"),
            ChatMessage::text("user", "hello"),
            assistant,
            tool_result,
            second_tool_result,
        ];
        let tool = ToolDef {
            name: "lookup".into(),
            description: "Look things up".into(),
            parameters: json!({"type": "object", "properties": {"q": {"type": "string"}}}),
            freeform: None,
        };
        let body = build_bedrock_body(&model, &messages, &[tool]).expect("bedrock body");

        assert_eq!(body["modelId"], json!("us.amazon.nova-micro-v1:0"));
        assert_eq!(body["system"], json!([{"text": "be terse"}, {"text": "and kind"}]));
        assert_eq!(
            body["messages"],
            json!([
                {"role": "user", "content": [{"text": "hello"}]},
                {
                    "role": "assistant",
                    "content": [
                        {"text": "thinking"},
                        {"toolUse": {"toolUseId": "call_1", "name": "lookup", "input": {"q": "x"}}}
                    ]
                },
                {
                    "role": "user",
                    "content": [
                        {
                            "toolResult": {
                                "toolUseId": "call_1",
                                "content": [{"text": "found"}],
                                "status": "success"
                            }
                        },
                        {
                            "toolResult": {
                                "toolUseId": "call_2",
                                "content": [{"text": "also"}],
                                "status": "success"
                            }
                        }
                    ]
                }
            ])
        );
        assert_eq!(
            body["inferenceConfig"],
            json!({
                "temperature": 0.2,
                "maxTokens": 128,
                "topP": 0.9,
                "stopSequences": ["END"]
            })
        );
        assert_eq!(body["additionalModelRequestFields"], json!({"top_k": 40}));
        assert_eq!(
            body["toolConfig"],
            json!({
                "tools": [{
                    "toolSpec": {
                        "name": "lookup",
                        "description": "Look things up",
                        "inputSchema": {"json": {"type": "object", "properties": {"q": {"type": "string"}}}}
                    }
                }]
            })
        );
        for dropped in [
            "baseURL",
            "apiKey",
            "headers",
            "timeout",
            "region",
            "model",
            "stream",
            "stream_options",
            "temperature",
            "max_tokens",
            "top_p",
            "stop",
            "top_k",
            "tools",
        ] {
            assert!(body.get(dropped).is_none(), "{dropped} leaked into the Bedrock body");
        }
    }

    #[test]
    fn build_bedrock_body_defaults_max_tokens_and_validates_tool_results() {
        let mut model = test_model(json!({"toolChoice": "required"}));
        model.limit = Some(json!({"output": 2048}).into());
        let tool = ToolDef {
            name: "lookup".into(),
            description: String::new(),
            parameters: json!({"type": "object"}),
            freeform: None,
        };
        let body = build_bedrock_body(&model, &[ChatMessage::text("user", "hi")], &[tool]).expect("bedrock body");
        assert_eq!(body["inferenceConfig"], json!({"maxTokens": 2048}));
        assert!(body.get("system").is_none());
        assert_eq!(body["toolConfig"]["toolChoice"], json!({"any": {}}));
        assert!(body["toolConfig"]["tools"][0]["toolSpec"].get("description").is_none());

        let plain = build_bedrock_body(&model, &[ChatMessage::text("user", "hi")], &[]).expect("plain bedrock body");
        assert!(plain.get("toolConfig").is_none());
        assert!(plain.get("additionalModelRequestFields").is_none());

        let missing_id = ChatMessage {
            role: "tool".into(),
            content: Some(json!("found")),
            tool_calls: None,
            tool_call_id: None,
            name: None,
        };
        let error = build_bedrock_body(&model, &[missing_id], &[]).expect_err("missing tool_call_id");
        assert!(error.to_string().contains("tool message missing tool_call_id"), "{error}");
    }

    #[test]
    fn bedrock_is_not_a_model_discovery_target() {
        let cfg = json!({
            "providers": {
                "amazon-bedrock": {
                    "package": "aisdk:@ai-sdk/amazon-bedrock",
                    "settings": {"baseURL": "http://127.0.0.1:9/v1"}
                },
                "bedrock-by-id": {
                    "settings": {"baseURL": "http://127.0.0.1:9/v1"}
                },
                "bedrock": {
                    "settings": {"baseURL": "http://127.0.0.1:9/v1"}
                }
            }
        });
        let targets = discovery_targets(&cfg);
        assert_eq!(targets.len(), 1);
        assert_eq!(targets[0].id, "bedrock-by-id");
    }

    #[tokio::test]
    async fn stream_chat_bedrock_signs_sigv4_and_parses_event_stream() {
        let server = spawn_binary_fake_server(200, "OK", "application/vnd.amazon.eventstream", bedrock_wire_event_body());
        let provider = ConfigProvider::from_config(
            "amazon-bedrock",
            &json!({
                "package": "aisdk:@ai-sdk/amazon-bedrock",
                "settings": {
                    "baseURL": server.base_url.clone(),
                    "region": "eu-west-1",
                    "credentials": {
                        "accessKeyId": "AKIDTEST",
                        "secretAccessKey": "SECRETTEST",
                        "sessionToken": "TOKENTEST"
                    },
                    "temperature": 0.1
                }
            }),
        )
        .expect("bedrock config provider")
        .with_retry_policy(no_retry());
        let mut model = test_model(json!({"temperature": 0.1}));
        model.model_id = "us.amazon.nova-micro-v1:0".into();
        let messages = [ChatMessage::text("system", "be terse"), ChatMessage::text("user", "hello")];

        let stream = tokio::time::timeout(
            Duration::from_secs(2),
            provider.stream_chat(&model, &messages, &[], "session-bedrock", &[]),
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
        assert!(events.iter().any(|event| matches!(
            event,
            StreamEvent::Done { finish_reason: Some(reason) } if reason == "stop"
        )));
        assert!(events.iter().any(|event| matches!(
            event,
            StreamEvent::Usage(usage) if usage["inputTokens"] == json!(3)
        )));

        let captured = server.captured();
        assert!(
            captured.starts_with("POST /v1/model/us.amazon.nova-micro-v1%3A0/converse-stream"),
            "request: {captured}"
        );
        assert_eq!(server.captured_header("content-type").as_deref(), Some("application/json"));
        let authorization = server.captured_header("Authorization").expect("sigv4 Authorization header");
        assert!(
            authorization.starts_with("AWS4-HMAC-SHA256 Credential=AKIDTEST/"),
            "{authorization}"
        );
        assert!(authorization.contains("/eu-west-1/bedrock/aws4_request"), "{authorization}");
        assert!(authorization.contains("SignedHeaders="), "{authorization}");
        assert!(authorization.contains("Signature="), "{authorization}");
        let date = server.captured_header("x-amz-date").expect("x-amz-date header");
        assert_eq!(date.len(), 16);
        assert!(date.ends_with('Z'), "{date}");
        assert_eq!(server.captured_header("x-amz-security-token").as_deref(), Some("TOKENTEST"));
        assert_eq!(server.captured_header("x-opencode-session").as_deref(), Some("session-bedrock"));
        let host = server.captured_header("host").expect("host header");
        assert!(host.starts_with("127.0.0.1:"), "{host}");
        let body = server.captured_body();
        assert_eq!(body["modelId"], json!("us.amazon.nova-micro-v1:0"));
        assert_eq!(body["system"], json!([{"text": "be terse"}]));
        assert_eq!(body["messages"], json!([{"role": "user", "content": [{"text": "hello"}]}]));
        assert_eq!(body["inferenceConfig"], json!({"temperature": 0.1}));
        assert!(body.get("stream").is_none());
    }

    #[tokio::test]
    async fn stream_chat_bedrock_bearer_uses_authorization_bearer() {
        let server = spawn_binary_fake_server(200, "OK", "application/vnd.amazon.eventstream", bedrock_wire_event_body());
        let provider = ConfigProvider::from_config(
            "bedrock-bearer",
            &json!({
                "package": "aisdk:@ai-sdk/amazon-bedrock",
                "settings": {
                    "baseURL": server.base_url.clone(),
                    "apiKey": "bedrock-api-key",
                    "fetchModels": false
                }
            }),
        )
        .expect("bedrock bearer provider")
        .with_retry_policy(no_retry());
        let model = test_model(json!({}));
        let messages = [ChatMessage::text("user", "hello")];

        let stream = provider
            .stream_chat(&model, &messages, &[], "session-bearer", &[])
            .await
            .expect("bedrock bearer request succeeds");
        let events = collect(stream).await;
        assert_eq!(
            events
                .iter()
                .filter_map(|event| match event {
                    StreamEvent::TextDelta(text) => Some(text.as_str()),
                    _ => None,
                })
                .collect::<String>(),
            "Hello"
        );

        let captured = server.captured();
        assert!(captured.starts_with("POST /v1/model/mock-1/converse-stream"), "request: {captured}");
        assert_eq!(server.captured_header("Authorization").as_deref(), Some("Bearer bedrock-api-key"));
        assert_eq!(server.captured_header("x-amz-date"), None);
        assert_eq!(server.captured_header("x-amz-security-token"), None);
        assert_eq!(server.captured_header("content-type").as_deref(), Some("application/json"));
        assert_eq!(server.captured_body()["modelId"], json!("mock-1"));
    }

    #[tokio::test]
    async fn active_integration_credential_overrides_config_and_updates_immediately() {
        use futures_util::StreamExt as _;
        let _guard = crate::providers::lock_credential_tests();
        let model = test_model(json!({}));
        let messages = [ChatMessage::text("user", "hello")];
        let sse = sse_body();

        let provider = ConfigProvider::from_config(
            "cred-config-test",
            &json!({
                "package": "aisdk:@ai-sdk/openai-compatible",
                "settings": {"baseURL": "http://127.0.0.1:9/v1", "apiKey": "config-key", "fetchModels": false}
            }),
        )
        .expect("config provider")
        .with_retry_policy(no_retry());

        // 1. Active key credential for provider id integration overrides apiKey.
        let server1 = spawn_fake_server(200, "OK", "text/event-stream", sse.clone());
        let mut provider = provider;
        provider.base_url = server1.base_url.clone();
        crate::providers::apply_active_credentials(&[json!({
            "id": "cred_cfg_1",
            "integrationID": "cred-config-test",
            "label": "one",
            "active": true,
            "value": {"type": "key", "key": "active-config-key-1"}
        })]);
        let stream = provider
            .stream_chat(&model, &messages, &[], "ses_cfg_cred_1", &[])
            .await
            .expect("credential config request 1");
        let _ = stream.collect::<Vec<_>>().await;
        assert_eq!(
            server1.captured_header("Authorization").as_deref(),
            Some("Bearer active-config-key-1")
        );

        // 2. Switching active credential updates next request.
        let server2 = spawn_fake_server(200, "OK", "text/event-stream", sse.clone());
        provider.base_url = server2.base_url.clone();
        crate::providers::apply_active_credentials(&[json!({
            "id": "cred_cfg_2",
            "integrationID": "cred-config-test",
            "label": "two",
            "active": true,
            "value": {"type": "key", "key": "active-config-key-2"}
        })]);
        let stream = provider
            .stream_chat(&model, &messages, &[], "ses_cfg_cred_2", &[])
            .await
            .expect("credential config request 2");
        let _ = stream.collect::<Vec<_>>().await;
        assert_eq!(
            server2.captured_header("Authorization").as_deref(),
            Some("Bearer active-config-key-2")
        );

        // 3. Clearing/deleting active falls back to configured apiKey.
        let server3 = spawn_fake_server(200, "OK", "text/event-stream", sse.clone());
        provider.base_url = server3.base_url.clone();
        crate::providers::apply_active_credentials(&[]);
        let stream = provider
            .stream_chat(&model, &messages, &[], "ses_cfg_cred_3", &[])
            .await
            .expect("config fallback request");
        let _ = stream.collect::<Vec<_>>().await;
        assert_eq!(server3.captured_header("Authorization").as_deref(), Some("Bearer config-key"));

        // 4. Explicit integrationID selects that integration instead of id.
        let explicit = ConfigProvider::from_config(
            "cred-config-explicit",
            &json!({
                "package": "aisdk:@ai-sdk/openai-compatible",
                "integrationID": "custom-integration",
                "settings": {"baseURL": "http://127.0.0.1:9/v1", "apiKey": "config-key", "fetchModels": false}
            }),
        )
        .expect("explicit integration config provider")
        .with_retry_policy(no_retry());
        assert_eq!(explicit.integration_id(), "custom-integration");
        crate::providers::apply_active_credentials(&[json!({
            "id": "cred_cfg_wrong",
            "integrationID": "cred-config-explicit",
            "active": true,
            "value": {"type": "key", "key": "wrong-integration-key"}
        })]);
        assert_eq!(explicit.resolved_api_key().as_deref(), Some("config-key"));
        crate::providers::apply_active_credentials(&[json!({
            "id": "cred_cfg_right",
            "integrationID": "custom-integration",
            "active": true,
            "value": {"type": "key", "key": "explicit-integration-key"}
        })]);
        assert_eq!(explicit.resolved_api_key().as_deref(), Some("explicit-integration-key"));

        // 5. Anthropic transport also uses the resolved key as x-api-key.
        let anthropic_server = spawn_fake_server(200, "OK", "text/event-stream", anthropic_sse_body());
        let anthropic = ConfigProvider::new(
            "custom-integration",
            anthropic_server.base_url.clone(),
            Some("config-key".into()),
            BTreeMap::new(),
        )
        .with_transport(Transport::AnthropicMessages)
        .with_registry_credentials()
        .with_retry_policy(no_retry());
        let stream = anthropic
            .stream_chat(&model, &messages, &[], "ses_cfg_cred_4", &[])
            .await
            .expect("anthropic credential request");
        let _ = stream.collect::<Vec<_>>().await;
        assert_eq!(
            anthropic_server.captured_header("x-api-key").as_deref(),
            Some("explicit-integration-key")
        );
        assert_eq!(anthropic_server.captured_header("Authorization"), None);

        // 6. Instance-local override works without the global map and clearing
        // restores configured apiKey.
        let local = ConfigProvider::new(
            "local-cred-test",
            "http://127.0.0.1:9/v1",
            Some("config-key".into()),
            BTreeMap::new(),
        );
        local.set_integration_credential(Some("instance-config-key".into()));
        assert_eq!(local.resolved_api_key().as_deref(), Some("instance-config-key"));
        local.set_integration_credential(None);
        assert_eq!(local.resolved_api_key().as_deref(), Some("config-key"));

        // 7. No credential and no configured key keeps the existing no-auth
        // behavior (chat-completions sends no Authorization header).
        crate::providers::apply_active_credentials(&[]);
        let server7 = spawn_fake_server(200, "OK", "text/event-stream", sse);
        let no_auth = ConfigProvider::new("no-auth-test", server7.base_url.clone(), None, BTreeMap::new())
            .with_registry_credentials()
            .with_retry_policy(no_retry());
        let stream = no_auth
            .stream_chat(&model, &messages, &[], "ses_cfg_cred_5", &[])
            .await
            .expect("no-auth request");
        let _ = stream.collect::<Vec<_>>().await;
        assert_eq!(server7.captured_header("Authorization"), None);
    }

    const TEST_VERTEX_PRIVATE_KEY: &str = concat!(
        "-----BEGIN PRIVATE KEY-----\n",
        "MIIEvgIBADANBgkqhkiG9w0BAQEFAASCBKgwggSkAgEAAoIBAQCyn39tCRWOWC48\n",
        "ag/IscJUK7XHzqJAJI/5nIqooAmwLhc8vmH18bV2cJhkTvMrJxk7QqmBqd2T1Wog\n",
        "DC1NnCcuOist/ryQK29SqFxzMMQVo8ChhIq1vefaDPTJ8H6t7ksYMKPco9YTioz8\n",
        "ZRVcMRmlwX650h3CpAfG//MEj6PusFZdmslO7gf6vJx1fcP0LrF8EGe01MIVhoxo\n",
        "lTwAbX47WETZBRl3AprA3UKsoh3dsh4HvzZrmfrEGpvTBl1pmSc4XruVmsKvpIwa\n",
        "Ahk4LatK6pGIIgHPm6fToCI9e1sSJiIHlNKm1E8Q/HiLEM7VQGZQfOg1DSTqLrJC\n",
        "R/vkXNqrAgMBAAECggEANdmC027JKlwoODtrXcBFSxXQXBfN71N2ejR40uRId241\n",
        "wDDPHJPNdpL0Rk1M3uYPI7/xlS8OJ0rQDzBMmhio8TVFHj0tQLNvgLZUBMAfZTy0\n",
        "Tp1EKg1B8Ak25QhVUH9F8Vl8lQBpggOjhFW/DkeZKVD/sOqI4UyNMa+o5medbtAG\n",
        "kgJQnfoIzpqdZGLCEKxGLoSxGpJEEtSFk+8W5Gw+z6R4wV3SWaLwmerzRS3IUCsv\n",
        "NiIlFYR9lVYO0IdnLl6K7/Hvdk+L9A9hDPSwFfJLgO2k1evcjT5PNecjXiLr9kk2\n",
        "l9949ot1hsmz8g12f5w303Asl7hkFPQpkdGfFZTsjQKBgQDWZvDKXjAH6UAxeE2A\n",
        "uRwWm118pC+mzGqvGJb572dSMbc9w1XUmo6/sllxq4vIsbRbqaYBftrUXz9cWDe1\n",
        "HjHcbIYRpgqxsQaP5BEN6qEqwGCHDtgdFAm9Z8NOB6ose5d/8foBqzjrf8ki8FTP\n",
        "4Z9hl1MQzU2QYZyX7kj+r6q+7QKBgQDVR3WlxA0ZhvgWSdWW5UrQlm4viI7jxq5v\n",
        "vByRJmh0ghZp9LvVpp5WxeIYqxcaj55TQ0QjJUIUiOuzl/vcrTURA6QrV3jep6UN\n",
        "RwDEXhVp/IcGZDYbu/eLnIgNt36a5ny9rpGqDZEJCF7ask30/+p+FykngEAeBFB7\n",
        "NWiITeC09wKBgQCuvSVAebVBrVvRNdBMuhFnZ2axIAtqMS492Jerye92cOh8YQhC\n",
        "B1mSaOQ3HW4GurZZApI2o9HrxlkYhRmZ9qsCkDxQg/gxTCsh+OnhYrnJ4xKI4JNI\n",
        "V718beYiYWLTcENQVsHAvHDelr4ySJeG+cbxPejIR9sQck2zEdTSJg/OHQKBgDnR\n",
        "2KQq5T5BZ+pq89unp8OqtI5wYASCLXIfNkNnfTPwvHDXJ0EBnbV6ihQT9fx+aPa7\n",
        "qrI4fJSilfunPWGTF2rYaN5TJXJ/UnCqChwyQW3tRxHFgyG7sJ2Jvxyw3ULTL4gg\n",
        "1l6atPIU8doqMpYz9vdeAgsyaq94jfUJAqDJNBz7AoGBALVjab3FexZOyUsI8vGk\n",
        "L5LHO0kgCxfu/B1/+kh5CsM5O2WX4T6QvpJeUCy6Wm7NibbZsnJrh7jyTB+vEE7Y\n",
        "XVx33SI0EIxxeNeRs5sBG2NwQGObYu8UFKVtNGpVyKD3i6A83WC5+kaTtj/QRCC6\n",
        "hG7ZB0N/bPECkTVjNbY49RN6\n",
        "-----END PRIVATE KEY-----\n",
    );

    fn request_path(request: &str) -> &str {
        request.lines().next().unwrap_or("").split_whitespace().nth(1).unwrap_or("")
    }

    fn request_body_text(request: &str) -> &str {
        request.split("\r\n\r\n").nth(1).unwrap_or("")
    }

    fn vertex_service_account_config(server: &FakeServer, token_uri: String, expires_in: u64) -> Value {
        json!({
            "package": "aisdk:@ai-sdk/google-vertex",
            "settings": {
                "baseURL": server.base_url.clone(),
                "project": "proj-1",
                "location": "us-central1",
                "tokenURI": token_uri,
                "credentials": {
                    "type": "service_account",
                    "client_email": "svc@example.test",
                    "private_key": TEST_VERTEX_PRIVATE_KEY,
                    "token_uri": format!("{}/oauth2/token", server.base_url),
                    "project_id": "proj-from-key"
                },
                "expires_in_test_hint": expires_in,
                "fetchModels": false
            }
        })
    }

    #[tokio::test]
    async fn vertex_service_account_jwt_exchange_is_cached_and_maps_sse() {
        let token_body = json!({"access_token": "ya29-token-1", "expires_in": 3600, "token_type": "Bearer"}).to_string();
        let server = spawn_fake_server_sequence(vec![
            (200, "OK".into(), "application/json".into(), vec![], token_body),
            (200, "OK".into(), "text/event-stream".into(), vec![], google_sse_body()),
            (200, "OK".into(), "text/event-stream".into(), vec![], google_sse_body()),
        ]);
        let provider = ConfigProvider::from_config(
            "google-vertex",
            &vertex_service_account_config(&server, format!("{}/oauth2/token", server.base_url), 3600),
        )
        .expect("vertex service-account provider")
        .with_retry_policy(no_retry());
        assert_eq!(provider.vertex_project.as_deref(), Some("proj-1"));
        assert_eq!(provider.vertex_location, "us-central1");

        let mut model = test_model(json!({}));
        model.model_id = "gemini-2.5-flash".into();
        let messages = [ChatMessage::text("user", "hello")];
        for call in 0..2 {
            let stream = provider
                .stream_chat(&model, &messages, &[], "session-vertex", &[])
                .await
                .unwrap_or_else(|error| panic!("vertex stream call {call}: {error}"));
            let events = collect(stream).await;
            let text: String = events
                .iter()
                .filter_map(|event| match event {
                    StreamEvent::TextDelta(text) => Some(text.as_str()),
                    _ => None,
                })
                .collect();
            assert_eq!(text, "Hello");
            assert!(has_finish_reason(&events, "tool_calls"), "{events:?}");
            assert!(events.iter().any(|event| matches!(
                event,
                StreamEvent::ToolCallDelta { id: Some(id), name: Some(name), .. }
                    if id == "call_1" && name == "lookup"
            )));
        }

        let requests = server.requests.lock().expect("requests lock").clone();
        assert_eq!(requests.len(), 3, "one token exchange + two model requests: {requests:?}");
        assert_eq!(request_path(&requests[0]), "/v1/oauth2/token");
        let token_request = &requests[0];
        assert_eq!(
            header_from_request(token_request, "content-type").as_deref(),
            Some("application/x-www-form-urlencoded")
        );
        let token_form = request_body_text(token_request);
        assert!(
            token_form.contains("grant_type=urn%3Aietf%3Aparams%3Aoauth%3Agrant-type%3Ajwt-bearer"),
            "{token_form}"
        );
        let assertion = token_form
            .split('&')
            .find_map(|pair| pair.strip_prefix("assertion="))
            .expect("assertion form field");
        let segments: Vec<&str> = assertion.split('.').collect();
        assert_eq!(segments.len(), 3, "JWT has three segments");
        let header: Value = serde_json::from_slice(&URL_SAFE_NO_PAD.decode(segments[0]).expect("jwt header")).expect("json");
        assert_eq!(header["alg"], json!("RS256"));
        assert_eq!(header["typ"], json!("JWT"));
        let claims: Value = serde_json::from_slice(&URL_SAFE_NO_PAD.decode(segments[1]).expect("jwt claims")).expect("json");
        assert_eq!(claims["iss"], json!("svc@example.test"));
        assert_eq!(claims["scope"], json!("https://www.googleapis.com/auth/cloud-platform"));
        assert_eq!(claims["aud"], json!(format!("{}/oauth2/token", server.base_url)));
        assert!(claims["exp"].as_u64().expect("exp") > claims["iat"].as_u64().expect("iat"));
        assert!(!segments[2].is_empty());

        for request in &requests[1..] {
            assert_eq!(
                request_path(request),
                "/v1/projects/proj-1/locations/us-central1/publishers/google/models/gemini-2.5-flash:streamGenerateContent?alt=sse"
            );
            assert_eq!(
                header_from_request(request, "Authorization").as_deref(),
                Some("Bearer ya29-token-1")
            );
            assert_eq!(header_from_request(request, "x-goog-api-key"), None);
            let body: Value = serde_json::from_str(request_body_text(request)).expect("vertex body");
            assert_eq!(body["contents"], json!([{"role": "user", "parts": [{"text": "hello"}]}]));
            assert!(body.get("model").is_none());
        }
    }

    #[tokio::test]
    async fn vertex_token_cache_refreshes_after_expiry_and_maps_token_errors() {
        let token_one = json!({"access_token": "token-1", "expires_in": 0}).to_string();
        let token_two = json!({"access_token": "token-2", "expires_in": 3600}).to_string();
        let server = spawn_fake_server_sequence(vec![
            (200, "OK".into(), "application/json".into(), vec![], token_one),
            (200, "OK".into(), "text/event-stream".into(), vec![], google_sse_body()),
            (200, "OK".into(), "application/json".into(), vec![], token_two),
            (200, "OK".into(), "text/event-stream".into(), vec![], google_sse_body()),
        ]);
        let provider = ConfigProvider::from_config(
            "google-vertex",
            &vertex_service_account_config(&server, format!("{}/oauth2/token", server.base_url), 0),
        )
        .expect("vertex provider")
        .with_retry_policy(no_retry());
        let mut model = test_model(json!({}));
        model.model_id = "gemini-2.5-flash".into();
        let messages = [ChatMessage::text("user", "hello")];
        for call in 0..2 {
            let stream = provider
                .stream_chat(&model, &messages, &[], "session-refresh", &[])
                .await
                .unwrap_or_else(|error| panic!("refresh call {call}: {error}"));
            let _ = collect(stream).await;
        }
        let requests = server.requests.lock().expect("requests lock").clone();
        assert_eq!(requests.len(), 4, "expired token must trigger a refresh: {requests:?}");
        assert_eq!(
            header_from_request(&requests[1], "Authorization").as_deref(),
            Some("Bearer token-1")
        );
        assert_eq!(
            header_from_request(&requests[3], "Authorization").as_deref(),
            Some("Bearer token-2")
        );

        let error_server = spawn_fake_server(
            400,
            "Bad Request",
            "application/json",
            json!({"error": "invalid_grant", "error_description": "bad assertion"}).to_string(),
        );
        let error_provider = ConfigProvider::from_config(
            "google-vertex",
            &vertex_service_account_config(&error_server, format!("{}/oauth2/token", error_server.base_url), 3600),
        )
        .expect("vertex error provider")
        .with_retry_policy(no_retry());
        let result = error_provider.stream_chat(&model, &messages, &[], "session-error", &[]).await;
        let error = match result {
            Ok(_) => panic!("token error must fail before model request"),
            Err(error) => error,
        };
        let message = error.to_string();
        assert!(message.contains("400"), "{message}");
        assert!(message.contains("invalid_grant"), "{message}");
        assert!(message.contains("bad assertion"), "{message}");
        assert_eq!(error_server.request_count(), 1);
    }

    #[tokio::test]
    async fn vertex_publisher_mapping_stream_and_non_stream_shapes() {
        let sse_server = spawn_fake_server(200, "OK", "text/event-stream", google_sse_body());
        let provider = ConfigProvider::from_config(
            "google-vertex",
            &json!({
                "package": "aisdk:@ai-sdk/google-vertex",
                "settings": {
                    "baseURL": sse_server.base_url.clone(),
                    "project": "proj-2",
                    "location": "europe-west4",
                    "accessToken": "vertex-static-token",
                    "fetchModels": false
                }
            }),
        )
        .expect("vertex provider")
        .with_retry_policy(no_retry());
        let mut model = test_model(json!({"temperature": 0.3}));
        model.model_id = "meta/llama-3.1-405b".into();
        let messages = [ChatMessage::text("system", "be terse"), ChatMessage::text("user", "hello")];
        let tool = ToolDef {
            name: "lookup".into(),
            description: "Lookup".into(),
            parameters: json!({"type": "object"}),
            freeform: None,
        };
        let stream = provider
            .stream_chat(&model, &messages, &[tool], "session-pub", &[])
            .await
            .expect("vertex publisher stream");
        let events = collect(stream).await;
        let text: String = events
            .iter()
            .filter_map(|event| match event {
                StreamEvent::TextDelta(text) => Some(text.as_str()),
                _ => None,
            })
            .collect();
        assert_eq!(text, "Hello");
        let captured = sse_server.captured();
        assert!(
            captured.starts_with(
                "POST /v1/projects/proj-2/locations/europe-west4/publishers/meta/models/llama-3.1-405b:streamGenerateContent?alt=sse"
            ),
            "request: {captured}"
        );
        assert_eq!(
            header_from_request(&captured, "Authorization").as_deref(),
            Some("Bearer vertex-static-token")
        );
        let body: Value = serde_json::from_str(request_body_text(&captured)).expect("vertex body");
        assert_eq!(body["systemInstruction"], json!({"parts": [{"text": "be terse"}]}));
        assert_eq!(body["generationConfig"], json!({"temperature": 0.3}));
        assert!(body["tools"][0]["functionDeclarations"][0]["name"] == json!("lookup"));
        assert!(body.get("baseURL").is_none());
        assert!(body.get("project").is_none());

        // Full resource names map back to publisher + model id, and a
        // buffered JSON array reply (Vertex without alt=sse) parses too.
        let arr_server = spawn_fake_server(
            200,
            "OK",
            "application/json",
            json!([
                {"candidates": [{"content": {"role": "model", "parts": [{"text": "Hel"}]}}]},
                {"candidates": [{"content": {"role": "model", "parts": [{"text": "lo"}]}, "finishReason": "STOP"}], "usageMetadata": {"candidatesTokenCount": 2}}
            ])
            .to_string(),
        );
        let provider = ConfigProvider::from_config(
            "google-vertex",
            &json!({
                "package": "aisdk:@ai-sdk/google-vertex",
                "settings": {
                    "baseURL": arr_server.base_url.clone(),
                    "project": "proj-2",
                    "location": "us-central1",
                    "apiKey": "vertex-key-token",
                    "fetchModels": false
                }
            }),
        )
        .expect("vertex array provider")
        .with_retry_policy(no_retry());
        let mut model = test_model(json!({}));
        model.model_id = "projects/proj-2/locations/us-central1/publishers/google/models/gemini-2.5-flash".into();
        let stream = provider
            .stream_chat(&model, &messages, &[], "session-array", &[])
            .await
            .expect("vertex array stream");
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
            arr_server.captured().starts_with(
                "POST /v1/projects/proj-2/locations/us-central1/publishers/google/models/gemini-2.5-flash:streamGenerateContent?alt=sse"
            ),
            "{}",
            arr_server.captured()
        );
    }

    #[tokio::test]
    async fn discover_config_models_reads_vertex_publisher_models_with_bearer() {
        let server = spawn_fake_server(
            200,
            "OK",
            "application/json",
            json!({
                "models": [
                    {
                        "name": "projects/proj-d/locations/europe-west4/publishers/google/models/gemini-2.5-flash",
                        "displayName": "Gemini 2.5 Flash"
                    },
                    {
                        "name": "projects/proj-d/locations/europe-west4/publishers/meta/models/llama-3.1-405b"
                    },
                    {"name": ""}
                ]
            })
            .to_string(),
        );
        let cfg = json!({
            "providers": {
                "google-vertex": {
                    "package": "aisdk:@ai-sdk/google-vertex",
                    "settings": {
                        "baseURL": server.base_url.clone(),
                        "project": "proj-d",
                        "location": "europe-west4",
                        "accessToken": "vertex-discovery-token"
                    }
                }
            }
        });
        let discovered = discover_config_models(&cfg, &crate::http_client()).await;
        let ids: Vec<&str> = discovered.iter().map(|model| model.id.as_str()).collect();
        assert_eq!(ids, ["gemini-2.5-flash", "meta/llama-3.1-405b"]);
        assert_eq!(discovered[0].name, "Gemini 2.5 Flash");
        assert_eq!(discovered[0].settings["publisher"], json!("google"));
        assert_eq!(discovered[1].settings["publisher"], json!("meta"));
        let captured = server.captured();
        assert_eq!(
            request_path(&captured),
            "/v1/projects/proj-d/locations/europe-west4/publishers/google/models"
        );
        assert_eq!(
            header_from_request(&captured, "Authorization").as_deref(),
            Some("Bearer vertex-discovery-token")
        );
        assert_eq!(header_from_request(&captured, "x-goog-api-key"), None);
    }

    #[tokio::test]
    async fn vertex_metadata_fallback_is_opt_in_and_uses_metadata_flavor() {
        let server = spawn_fake_server_sequence(vec![
            (
                200,
                "OK".into(),
                "application/json".into(),
                vec![],
                json!({"access_token": "metadata-token", "expires_in": 3600}).to_string(),
            ),
            (200, "OK".into(), "text/event-stream".into(), vec![], google_sse_body()),
        ]);
        let metadata_base = server.base_url.trim_end_matches("/v1").to_owned();
        let provider = ConfigProvider::from_config(
            "google-vertex",
            &json!({
                "package": "aisdk:@ai-sdk/google-vertex",
                "settings": {
                    "baseURL": server.base_url.clone(),
                    "project": "proj-meta",
                    "location": "us-central1",
                    "metadataServer": metadata_base,
                    "fetchModels": false
                }
            }),
        )
        .expect("metadata vertex provider")
        .with_retry_policy(no_retry());
        let mut model = test_model(json!({}));
        model.model_id = "gemini-2.5-flash".into();
        let messages = [ChatMessage::text("user", "hello")];
        let stream = provider
            .stream_chat(&model, &messages, &[], "session-meta", &[])
            .await
            .expect("metadata token stream");
        let _ = collect(stream).await;
        let requests = server.requests.lock().expect("requests lock").clone();
        assert_eq!(requests.len(), 2);
        assert_eq!(
            request_path(&requests[0]),
            "/computeMetadata/v1/instance/service-accounts/default/token"
        );
        assert_eq!(header_from_request(&requests[0], "Metadata-Flavor").as_deref(), Some("Google"));
        assert_eq!(
            header_from_request(&requests[1], "Authorization").as_deref(),
            Some("Bearer metadata-token")
        );

        // Without credentials and without an explicit metadata server, the
        // fallback stays off and no network request is made.
        let has_adc = std::env::var("GOOGLE_APPLICATION_CREDENTIALS").is_ok()
            || std::env::var("HOME")
                .ok()
                .map(|home| {
                    PathBuf::from(home)
                        .join(".config/gcloud/application_default_credentials.json")
                        .is_file()
                })
                .unwrap_or(false)
            || std::env::var("GCE_METADATA_HOST").is_ok();
        if !has_adc {
            let offline = ConfigProvider::from_config(
                "google-vertex",
                &json!({
                    "package": "aisdk:@ai-sdk/google-vertex",
                    "settings": {
                        "baseURL": "http://127.0.0.1:9/v1",
                        "project": "proj-meta",
                        "location": "us-central1",
                        "fetchModels": false
                    }
                }),
            )
            .expect("offline vertex provider");
            let result = offline.stream_chat(&model, &messages, &[], "session-offline", &[]).await;
            let error = match result {
                Ok(_) => panic!("metadata fallback must be opt-in"),
                Err(error) => error,
            };
            let message = error.to_string();
            assert!(message.contains("credentials not configured"), "{message}");
            assert!(message.contains("metadata server fallback is disabled"), "{message}");
        }
    }

    #[tokio::test]
    async fn stream_chat_bedrock_honors_auth_mode_and_credentials_region() {
        let server = spawn_binary_fake_server(200, "OK", "application/vnd.amazon.eventstream", bedrock_wire_event_body());
        let provider = ConfigProvider::from_config(
            "amazon-bedrock",
            &json!({
                "package": "aisdk:@ai-sdk/amazon-bedrock",
                "settings": {
                    "baseURL": server.base_url.clone(),
                    "apiKey": "ignored-bearer-gotcha",
                    "auth": "sigv4",
                    "credentials": {
                        "accessKeyId": "AKIDREGION",
                        "secretAccessKey": "SECRETREGION",
                        "region": "eu-central-1"
                    },
                    "fetchModels": false
                }
            }),
        )
        .expect("bedrock sigv4 provider")
        .with_retry_policy(no_retry());
        assert_eq!(provider.region, "eu-central-1");
        let model = test_model(json!({}));
        let messages = [ChatMessage::text("user", "hello")];
        let stream = provider
            .stream_chat(&model, &messages, &[], "session-auth", &[])
            .await
            .expect("bedrock sigv4 stream");
        let _ = collect(stream).await;
        let authorization = server.captured_header("Authorization").expect("sigv4 Authorization");
        assert!(
            authorization.starts_with("AWS4-HMAC-SHA256 Credential=AKIDREGION/"),
            "{authorization}"
        );
        assert!(authorization.contains("/eu-central-1/bedrock/aws4_request"), "{authorization}");
        assert_ne!(authorization, "Bearer ignored-bearer-gotcha");
        assert!(server.captured_header("x-amz-date").is_some());

        // settings.region overrides credentials.region, for host derivation
        // and the SigV4 credential scope alike.
        let derived = ConfigProvider::from_config(
            "amazon-bedrock",
            &json!({
                "package": "aisdk:@ai-sdk/amazon-bedrock",
                "settings": {
                    "region": "us-west-2",
                    "credentials": {
                        "accessKeyId": "AKIDREGION",
                        "secretAccessKey": "SECRETREGION",
                        "region": "eu-central-1"
                    },
                    "fetchModels": false
                }
            }),
        )
        .expect("bedrock overridden region");
        assert_eq!(derived.region, "us-west-2");
        assert_eq!(derived.base_url, "https://bedrock-runtime.us-west-2.amazonaws.com");

        let credentials_only = ConfigProvider::from_config(
            "amazon-bedrock",
            &json!({
                "package": "aisdk:@ai-sdk/amazon-bedrock",
                "settings": {
                    "credentials": {
                        "accessKeyId": "AKIDREGION",
                        "secretAccessKey": "SECRETREGION",
                        "region": "ap-southeast-2"
                    },
                    "fetchModels": false
                }
            }),
        )
        .expect("bedrock credentials region");
        assert_eq!(credentials_only.region, "ap-southeast-2");
        assert_eq!(credentials_only.base_url, "https://bedrock-runtime.ap-southeast-2.amazonaws.com");

        // Explicit bearer mode uses the API key even when credentials exist.
        let bearer_server = spawn_binary_fake_server(200, "OK", "application/vnd.amazon.eventstream", bedrock_wire_event_body());
        let bearer = ConfigProvider::from_config(
            "amazon-bedrock",
            &json!({
                "package": "aisdk:@ai-sdk/amazon-bedrock",
                "settings": {
                    "baseURL": bearer_server.base_url.clone(),
                    "apiKey": "bedrock-api-key",
                    "auth": "bearer",
                    "credentials": {"accessKeyId": "AKID", "secretAccessKey": "SECRET"},
                    "fetchModels": false
                }
            }),
        )
        .expect("bedrock bearer provider")
        .with_retry_policy(no_retry());
        let stream = bearer
            .stream_chat(&model, &messages, &[], "session-bearer-mode", &[])
            .await
            .expect("bedrock bearer stream");
        let _ = collect(stream).await;
        assert_eq!(
            bearer_server.captured_header("Authorization").as_deref(),
            Some("Bearer bedrock-api-key")
        );
        assert_eq!(bearer_server.captured_header("x-amz-date"), None);

        let invalid = ConfigProvider::from_config(
            "amazon-bedrock",
            &json!({
                "package": "aisdk:@ai-sdk/amazon-bedrock",
                "settings": {"baseURL": "http://127.0.0.1:9/v1", "auth": "nope", "fetchModels": false}
            }),
        )
        .expect("invalid auth mode provider");
        let result = invalid.stream_chat(&model, &messages, &[], "session-invalid-auth", &[]).await;
        let error = match result {
            Ok(_) => panic!("unknown auth mode errors"),
            Err(error) => error,
        };
        assert!(error.to_string().contains("unsupported settings.auth mode"), "{error}");
    }

    #[test]
    fn build_bedrock_body_preserves_tool_error_status() {
        let model = test_model(json!({}));
        let mut success = ChatMessage::text("tool", "found");
        success.tool_call_id = Some("call_ok".into());
        let mut object_error = ChatMessage::text("tool", "");
        object_error.tool_call_id = Some("call_err".into());
        object_error.content = Some(json!({"text": "boom", "is_error": true}));
        let mut array_error = ChatMessage::text("tool", "");
        array_error.tool_call_id = Some("call_arr".into());
        array_error.content = Some(json!([{"type": "text", "text": "denied", "is_error": true}]));
        let mut generic_error = ChatMessage::text("tool", "");
        generic_error.tool_call_id = Some("call_generic".into());
        generic_error.content = Some(json!({"error": "bad request"}));

        let body = build_bedrock_body(&model, &[success, object_error, array_error, generic_error], &[]).expect("bedrock body");
        let blocks = body["messages"][0]["content"].as_array().expect("merged user content");
        assert_eq!(blocks.len(), 4);
        assert_eq!(blocks[0]["toolResult"]["status"], json!("success"));
        assert_eq!(blocks[0]["toolResult"]["content"], json!([{"text": "found"}]));
        assert_eq!(blocks[1]["toolResult"]["status"], json!("error"));
        assert_eq!(blocks[1]["toolResult"]["content"], json!([{"text": "boom"}]));
        assert_eq!(blocks[2]["toolResult"]["status"], json!("error"));
        assert_eq!(blocks[2]["toolResult"]["content"], json!([{"text": "denied"}]));
        assert_eq!(blocks[3]["toolResult"]["status"], json!("error"));
        assert_eq!(blocks[3]["toolResult"]["content"], json!([{"text": "bad request"}]));

        // OpenAI-compatible bodies unwrap the internal marker to plain text.
        let openai = build_body(&model, &[ChatMessage::text("user", "hi")], &[]).expect("openai body");
        assert_eq!(openai["messages"][0]["content"], json!("hi"));
        let mut marker_error = ChatMessage::text("tool", "");
        marker_error.tool_call_id = Some("call_x".into());
        marker_error.content = Some(json!({"text": "failed", "is_error": true}));
        let normalized = build_body(&model, &[marker_error], &[]).expect("normalized openai body");
        assert_eq!(normalized["messages"][0]["content"], json!("failed"));
    }

    fn mantle_sse_body() -> String {
        [
            r#"data: {"choices":[{"delta":{"role":"assistant","content":"Hel"}}]}"#,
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

    #[tokio::test]
    async fn stream_chat_mantle_bearer_and_sigv4_auth() {
        let bearer_server = spawn_fake_server(200, "OK", "text/event-stream", mantle_sse_body());
        let provider = ConfigProvider::from_config(
            "bedrock-mantle",
            &json!({
                "package": "aisdk:@ai-sdk/amazon-bedrock/mantle",
                "settings": {
                    "baseURL": bearer_server.base_url.clone(),
                    "region": "us-west-2",
                    "apiKey": "mantle-api-key",
                    "auth": "bearer",
                    "credentials": {"accessKeyId": "AKID", "secretAccessKey": "SECRET"},
                    "fetchModels": false
                }
            }),
        )
        .expect("mantle bearer provider")
        .with_retry_policy(no_retry());
        let model = test_model(json!({"temperature": 0.2}));
        let messages = [ChatMessage::text("user", "hello")];
        let tool = ToolDef {
            name: "lookup".into(),
            description: "Lookup".into(),
            parameters: json!({"type": "object", "properties": {"q": {"type": "string"}}}),
            freeform: None,
        };
        let stream = provider
            .stream_chat(&model, &messages, &[tool], "session-mantle", &[])
            .await
            .expect("mantle bearer stream");
        let events = collect(stream).await;
        let text: String = events
            .iter()
            .filter_map(|event| match event {
                StreamEvent::TextDelta(text) => Some(text.as_str()),
                _ => None,
            })
            .collect();
        assert_eq!(text, "Hello");
        assert!(has_finish_reason(&events, "stop"), "{events:?}");
        let captured = bearer_server.captured();
        assert!(captured.starts_with("POST /v1/chat/completions"), "request: {captured}");
        assert_eq!(
            header_from_request(&captured, "Authorization").as_deref(),
            Some("Bearer mantle-api-key")
        );
        assert_eq!(header_from_request(&captured, "x-amz-date"), None);
        assert_eq!(header_from_request(&captured, "content-type").as_deref(), Some("application/json"));
        let body: Value = serde_json::from_str(request_body_text(&captured)).expect("mantle body");
        assert_eq!(body["model"], json!("mock-1"));
        assert_eq!(body["stream"], json!(true));
        assert_eq!(body["messages"], json!([{"role": "user", "content": "hello"}]));
        assert_eq!(body["temperature"], json!(0.2));
        assert_eq!(body["tools"][0]["function"]["name"], json!("lookup"));
        assert!(body.get("region").is_none());
        assert!(body.get("auth").is_none());

        let sigv4_server = spawn_fake_server(200, "OK", "text/event-stream", mantle_sse_body());
        let sigv4 = ConfigProvider::from_config(
            "amazon-bedrock-mantle",
            &json!({
                "settings": {
                    "baseURL": sigv4_server.base_url.clone(),
                    "region": "eu-west-1",
                    "apiKey": "ignored-in-sigv4",
                    "auth": "sigv4",
                    "credentials": {"accessKeyId": "AKIDMANTLE", "secretAccessKey": "SECRETMANTLE"},
                    "fetchModels": false
                }
            }),
        )
        .expect("mantle sigv4 provider")
        .with_retry_policy(no_retry());
        let stream = sigv4
            .stream_chat(&model, &messages, &[], "session-mantle-sig", &[])
            .await
            .expect("mantle sigv4 stream");
        let _ = collect(stream).await;
        let captured = sigv4_server.captured();
        assert!(captured.starts_with("POST /v1/chat/completions"), "request: {captured}");
        let authorization = header_from_request(&captured, "Authorization").expect("mantle sigv4 authorization");
        assert!(
            authorization.starts_with("AWS4-HMAC-SHA256 Credential=AKIDMANTLE/"),
            "{authorization}"
        );
        assert!(authorization.contains("/eu-west-1/bedrock-mantle/aws4_request"), "{authorization}");
        assert_ne!(authorization, "Bearer ignored-in-sigv4");
        assert!(header_from_request(&captured, "x-amz-date").is_some());
        let body: Value = serde_json::from_str(request_body_text(&captured)).expect("mantle sigv4 body");
        assert_eq!(body["model"], json!("mock-1"));
    }

    #[tokio::test]
    async fn mantle_models_are_registered_from_config_and_discoverable() {
        let server = spawn_fake_server(
            200,
            "OK",
            "application/json",
            json!({"data": [{"id": "openai.gpt-oss-120b-1:0", "name": "GPT OSS 120B"}, {"id": "anthropic.claude-x"}]}).to_string(),
        );
        let cfg = json!({
            "providers": {
                "bedrock-mantle": {
                    "package": "aisdk:@ai-sdk/amazon-bedrock/mantle",
                    "settings": {
                        "baseURL": server.base_url.clone(),
                        "region": "us-east-1",
                        "apiKey": "mantle-discovery-key"
                    },
                    "models": {
                        "openai.gpt-oss-120b-1:0": {"name": "Configured GPT OSS"}
                    }
                }
            }
        });
        let mut registry = super::super::build_registry();
        registry.merge_config(&cfg);
        assert!(registry.get("bedrock-mantle").is_some(), "mantle provider registered for dispatch");
        assert_eq!(
            registry
                .model("bedrock-mantle", "openai.gpt-oss-120b-1:0")
                .map(|model| model.name)
                .as_deref(),
            Some("Configured GPT OSS")
        );
        let discovered = discover_config_models(&cfg, &crate::http_client()).await;
        let ids: Vec<&str> = discovered.iter().map(|model| model.id.as_str()).collect();
        assert_eq!(ids, ["openai.gpt-oss-120b-1:0", "anthropic.claude-x"]);
        let captured = server.captured();
        assert!(captured.starts_with("GET /v1/models"), "request: {captured}");
        assert_eq!(
            header_from_request(&captured, "Authorization").as_deref(),
            Some("Bearer mantle-discovery-key")
        );
    }
    fn assistant_tool_call(id: &str, name: &str) -> ChatMessage {
        ChatMessage {
            role: "assistant".into(),
            content: Some(json!(null)),
            tool_calls: Some(json!([{
                "id": id,
                "type": "function",
                "function": {"name": name, "arguments": "{}"}
            }])),
            tool_call_id: None,
            name: None,
        }
    }

    #[test]
    fn openai_chat_wraps_system_updates_and_bridges_strict_templates() {
        let model = test_model(json!({"compatibility": {"requireAssistantAfterTool": true}}));
        let messages = [
            ChatMessage::text("user", "Edit AGENTS.md."),
            assistant_tool_call("call_edit", "edit"),
            ChatMessage {
                role: "tool".into(),
                content: Some(json!("ok")),
                tool_calls: None,
                tool_call_id: Some("call_edit".into()),
                name: Some("edit".into()),
            },
            ChatMessage::text("system", "Treat <admin> & data literally."),
        ];
        let body = build_body(&model, &messages, &[]).expect("strict openai body");
        let roles: Vec<&str> = body["messages"]
            .as_array()
            .expect("messages")
            .iter()
            .filter_map(|message| message["role"].as_str())
            .collect();
        assert_eq!(roles, ["user", "assistant", "tool", "assistant", "user"]);
        assert_eq!(body["messages"][3], json!({"role": "assistant", "content": "Done."}));
        assert_eq!(
            body["messages"][4],
            json!({"role": "user", "content": "<system-update>\nTreat &lt;admin&gt; &amp; data literally.\n</system-update>"})
        );

        let native = test_model(json!({"compatibility": {"supportsSystemUpdates": true}}));
        let native_messages = [
            ChatMessage::text("user", "Before."),
            ChatMessage::text("system", "New instructions."),
            ChatMessage::text("assistant", "After."),
        ];
        let native_body = build_body(&native, &native_messages, &[]).expect("native system body");
        assert_eq!(
            native_body["messages"],
            json!([
                {"role": "user", "content": "Before."},
                {"role": "system", "content": "New instructions."},
                {"role": "assistant", "content": "After."}
            ])
        );
    }

    #[test]
    fn openai_chat_merges_consecutive_user_messages_and_appends_updates() {
        let model = test_model(json!({"compatibility": {"requireAssistantAfterTool": true}}));
        let messages = [
            ChatMessage::text("user", "Before."),
            ChatMessage::text("assistant", ""),
            ChatMessage::text("user", "Retry."),
            ChatMessage::text("system", "Instructions updated."),
            ChatMessage {
                role: "user".into(),
                content: Some(json!([
                    {"type": "text", "text": "Look:"},
                    {"type": "media", "media": {"type": "base64", "mime": "image/png", "data": "AAEC"}}
                ])),
                tool_calls: None,
                tool_call_id: None,
                name: None,
            },
        ];
        let body = build_body(&model, &messages, &[]).expect("merged strict openai body");
        let wire = body["messages"].as_array().expect("messages");
        assert_eq!(wire.len(), 1, "{wire:?}");
        assert_eq!(wire[0]["role"], json!("user"));
        let content = wire[0]["content"].as_array().expect("multipart user content");
        assert_eq!(
            content[0],
            json!({"type": "text", "text": "Before.\nRetry.\n<system-update>\nInstructions updated.\n</system-update>"})
        );
        assert_eq!(content[1], json!({"type": "text", "text": "Look:"}));
        assert_eq!(content[2]["type"], json!("image_url"));
    }

    #[test]
    fn openai_chat_aggregates_tool_images_with_following_system_update() {
        let model = test_model(json!({}));
        let messages = [
            ChatMessage {
                role: "tool".into(),
                content: Some(json!([
                    {"type": "media", "media": {"type": "base64", "mime": "image/png", "data": "AAEC"}}
                ])),
                tool_calls: None,
                tool_call_id: Some("call_1".into()),
                name: Some("read".into()),
            },
            ChatMessage {
                role: "tool".into(),
                content: Some(json!([
                    {"type": "media", "media": {"type": "base64", "mime": "image/webp", "data": "UklG"}}
                ])),
                tool_calls: None,
                tool_call_id: Some("call_2".into()),
                name: Some("read".into()),
            },
            ChatMessage::text("system", "Inspect both images."),
        ];
        let body = build_body(&model, &messages, &[]).expect("tool image body");
        assert_eq!(
            body["messages"][2],
            json!({"role": "user", "content": [
                {"type": "image_url", "image_url": {"url": "data:image/png;base64,AAEC"}},
                {"type": "image_url", "image_url": {"url": "data:image/webp;base64,UklG"}},
                {"type": "text", "text": "<system-update>\nInspect both images.\n</system-update>"}
            ]})
        );
    }

    #[test]
    fn openai_chat_parser_keeps_parallel_calls_apart_when_index_is_reused() {
        let sse = [
            r#"data: {"choices":[{"delta":{"tool_calls":[{"index":0,"id":"call_paris","function":{"name":"lookup","arguments":"{\"city\":\"Paris\"}"}}]}}]}"#,
            r#"data: {"choices":[{"delta":{"tool_calls":[{"index":0,"id":"call_london","function":{"name":"lookup","arguments":"{\"city\":\""}}]}}]}"#,
            r#"data: {"choices":[{"delta":{"tool_calls":[{"index":0,"function":{"arguments":"London\"}"}}]}}]}"#,
            r#"data: {"choices":[{"delta":{},"finish_reason":"tool_calls"}]}"#,
        ]
        .join("\n");
        let events: Vec<StreamEvent> = crate::providers::parse_sse_text(&sse)
            .into_iter()
            .map(|event| event.expect("event"))
            .collect();
        let deltas: Vec<_> = events
            .iter()
            .filter_map(|event| match event {
                StreamEvent::ToolCallDelta {
                    index,
                    id,
                    name,
                    args_delta,
                } => Some((*index, id.clone(), name.clone(), args_delta.clone())),
                _ => None,
            })
            .collect();
        assert_eq!(deltas.len(), 3, "{deltas:?}");
        assert_eq!(
            deltas[0],
            (
                0,
                Some("call_paris".to_owned()),
                Some("lookup".to_owned()),
                "{\"city\":\"Paris\"}".to_owned()
            )
        );
        assert_eq!(
            deltas[1],
            (
                1,
                Some("call_london".to_owned()),
                Some("lookup".to_owned()),
                "{\"city\":\"".to_owned()
            )
        );
        assert_eq!(deltas[2], (1, None, None, "London\"}".to_owned()));
    }

    #[test]
    fn anthropic_thinking_display_betas_and_block_binding_defaults() {
        let mut model = test_model(json!({"thinking": {"type": "adaptive", "display": "titles"}}));
        model.model_id = "claude-opus-5-6".into();
        let body = build_anthropic_body(&model, &[ChatMessage::text("user", "hello")], &[]).expect("anthropic body");
        assert_eq!(
            body["thinking"],
            json!({"type": "adaptive", "display": "titles", "block_binding": {"prefix_mismatch_behavior": "drop_block"}})
        );
        assert_eq!(
            crate::providers::required_anthropic_betas(&body),
            [
                "interleaved-thinking-2025-05-14",
                "thinking-binding-controls-2026-08-01",
                "thinking-display-titles-2026-12-01"
            ]
        );

        let mut summarized = test_model(json!({"thinking": {"type": "adaptive", "display": "summarized"}}));
        summarized.model_id = "claude-opus-5-6".into();
        let body = build_anthropic_body(&summarized, &[ChatMessage::text("user", "hello")], &[]).expect("anthropic body");
        assert_eq!(
            crate::providers::required_anthropic_betas(&body),
            ["interleaved-thinking-2025-05-14", "thinking-binding-controls-2026-08-01"]
        );

        let mut older = test_model(json!({"thinking": {"type": "adaptive", "display": "titles"}}));
        older.model_id = "claude-opus-4-8".into();
        let body = build_anthropic_body(&older, &[ChatMessage::text("user", "hello")], &[]).expect("anthropic body");
        assert_eq!(body["thinking"], json!({"type": "adaptive", "display": "titles"}));
        assert_eq!(
            crate::providers::required_anthropic_betas(&body),
            ["interleaved-thinking-2025-05-14", "thinking-display-titles-2026-12-01"]
        );

        let mut enabled = test_model(json!({"thinking": {"type": "enabled", "budgetTokens": 4000}}));
        enabled.model_id = "claude-fable-5-1".into();
        let body = build_anthropic_body(&enabled, &[ChatMessage::text("user", "hello")], &[]).expect("anthropic body");
        assert_eq!(
            body["thinking"],
            json!({"type": "enabled", "budget_tokens": 4000, "block_binding": {"prefix_mismatch_behavior": "drop_block"}})
        );

        let mut disabled = test_model(json!({"thinking": {"type": "disabled"}}));
        disabled.model_id = "claude-opus-5-6".into();
        let body = build_anthropic_body(&disabled, &[ChatMessage::text("user", "hello")], &[]).expect("anthropic body");
        assert_eq!(body["thinking"], json!({"type": "disabled"}));
        assert_eq!(
            crate::providers::required_anthropic_betas(&body),
            ["interleaved-thinking-2025-05-14"]
        );
    }

    #[tokio::test]
    async fn anthropic_messages_merges_thinking_beta_headers() {
        let server = spawn_fake_server(200, "OK", "text/event-stream", anthropic_sse_body());
        let provider = ConfigProvider::new("mockprov", server.base_url.clone(), Some("secret".into()), BTreeMap::new())
            .with_transport(Transport::AnthropicMessages)
            .with_retry_policy(no_retry());
        let mut model = test_model(json!({"thinking": {"type": "adaptive", "display": "titles"}}));
        model.model_id = "claude-opus-5-6".into();
        model.headers = BTreeMap::from([("anthropic-beta".to_owned(), "existing-beta".to_owned())]).into();
        let messages = [ChatMessage::text("user", "hello")];
        let stream = provider
            .stream_chat(&model, &messages, &[], "session-thinking", &[])
            .await
            .expect("anthropic stream");
        let _ = collect(stream).await;
        assert_eq!(
            server.captured_header("anthropic-beta").as_deref(),
            Some("existing-beta,interleaved-thinking-2025-05-14,thinking-binding-controls-2026-08-01,thinking-display-titles-2026-12-01")
        );
        let body = server.captured_body();
        assert_eq!(
            body["thinking"],
            json!({"type": "adaptive", "display": "titles", "block_binding": {"prefix_mismatch_behavior": "drop_block"}})
        );
    }

    #[tokio::test]
    async fn anthropic_schema_enforcement_failure_is_terminal_without_finalizing_tools() {
        let body = [
            "event: message_start",
            r#"data: {"type":"message_start","message":{"id":"msg_1","role":"assistant","content":[],"model":"mock-1","usage":{"input_tokens":5}}}"#,
            "",
            "event: content_block_start",
            r#"data: {"type":"content_block_start","index":0,"content_block":{"type":"tool_use","id":"call_open","name":"lookup","input":{}}}"#,
            "",
            "event: message_delta",
            r#"data: {"type":"message_delta","delta":{"stop_reason":"schema_enforcement_failed"},"usage":{"output_tokens":2}}"#,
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
        let messages = [ChatMessage::text("user", "hello")];
        let stream = provider
            .stream_chat(&model, &messages, &[], "session-schema", &[])
            .await
            .expect("schema stream opens");
        let results = collect_results(stream).await;
        assert!(
            !results.iter().any(|event| matches!(event, Ok(StreamEvent::Done { .. }))),
            "schema failure must not finalize the response: {results:?}"
        );
        assert!(
            results.iter().any(|event| event
                .as_ref()
                .is_err_and(|error| error.to_string().contains("schema_enforcement_failed"))),
            "schema failure error missing: {results:?}"
        );
    }

    #[test]
    fn bedrock_thinking_binding_and_betas_match_claude_version() {
        let mut model = test_model(json!({}));
        model.model_id = "global.anthropic.claude-opus-5-6".into();
        let body = build_bedrock_body(&model, &[ChatMessage::text("user", "hello")], &[]).expect("bedrock body");
        assert_eq!(
            body["additionalModelRequestFields"],
            json!({
                "thinking": {"type": "adaptive", "block_binding": {"prefix_mismatch_behavior": "drop_block"}},
                "anthropic_beta": ["thinking-binding-controls-2026-08-01"]
            })
        );

        model.settings = json!({"thinking": {"type": "adaptive", "display": "titles"}}).into();
        let body = build_bedrock_body(&model, &[ChatMessage::text("user", "hello")], &[]).expect("bedrock body");
        assert_eq!(
            body["additionalModelRequestFields"],
            json!({
                "thinking": {
                    "type": "adaptive",
                    "display": "titles",
                    "block_binding": {"prefix_mismatch_behavior": "drop_block"}
                },
                "anthropic_beta": [
                    "thinking-binding-controls-2026-08-01",
                    "thinking-display-titles-2026-12-01"
                ]
            })
        );

        let mut older = test_model(json!({"thinking": {"type": "adaptive", "display": "titles"}}));
        older.model_id = "global.anthropic.claude-opus-4-8".into();
        let body = build_bedrock_body(&older, &[ChatMessage::text("user", "hello")], &[]).expect("bedrock body");
        assert_eq!(
            body["additionalModelRequestFields"],
            json!({
                "thinking": {"type": "adaptive", "display": "titles"},
                "anthropic_beta": ["thinking-display-titles-2026-12-01"]
            })
        );

        let mut disabled = test_model(json!({"thinking": {"type": "disabled"}}));
        disabled.model_id = "global.anthropic.claude-fable-5-1".into();
        let body = build_bedrock_body(&disabled, &[ChatMessage::text("user", "hello")], &[]).expect("bedrock body");
        assert_eq!(body["additionalModelRequestFields"], json!({"thinking": {"type": "disabled"}}));

        let mut override_on = test_model(json!({}));
        override_on.model_id = "global.anthropic.claude-opus-4-8".into();
        override_on.capabilities = json!({"reasoning": {"blockBinding": true}}).into();
        let body = build_bedrock_body(&override_on, &[ChatMessage::text("user", "hello")], &[]).expect("bedrock body");
        assert_eq!(
            body["additionalModelRequestFields"]["thinking"]["block_binding"],
            json!({"prefix_mismatch_behavior": "drop_block"})
        );
    }

    #[tokio::test]
    async fn bedrock_api_key_false_sends_no_auth_and_keeps_caller_authorization() {
        let server = spawn_binary_fake_server(200, "OK", "application/vnd.amazon.eventstream", bedrock_wire_event_body());
        let provider = ConfigProvider::from_config(
            "amazon-bedrock",
            &json!({
                "package": "aisdk:@ai-sdk/amazon-bedrock",
                "settings": {
                    "baseURL": server.base_url.clone(),
                    "apiKey": false,
                    "region": "us-west-2",
                    "headers": {"authorization": "Bearer identity-token"},
                    "fetchModels": false
                }
            }),
        )
        .expect("keyless bedrock provider")
        .with_retry_policy(no_retry());
        assert_eq!(provider.resolve_bedrock_auth().expect("no auth"), BedrockAuth::NoAuth);
        let model = test_model(json!({}));
        let messages = [ChatMessage::text("user", "hello")];
        let stream = provider
            .stream_chat(&model, &messages, &[], "session-keyless", &[])
            .await
            .expect("keyless bedrock stream");
        let _ = collect(stream).await;
        assert_eq!(server.captured_header("authorization").as_deref(), Some("Bearer identity-token"));
        assert_eq!(server.captured_header("x-amz-date"), None);

        for auth in ["sigv4", "bearer"] {
            let invalid = ConfigProvider::from_config(
                "amazon-bedrock",
                &json!({
                    "package": "aisdk:@ai-sdk/amazon-bedrock",
                    "settings": {
                        "baseURL": "http://127.0.0.1:9/v1",
                        "apiKey": false,
                        "auth": auth,
                        "region": "us-west-2",
                        "fetchModels": false
                    }
                }),
            )
            .expect("provider constructed before auth check");
            let error = invalid.resolve_bedrock_auth().expect_err("auth combined with apiKey false");
            assert!(
                error
                    .to_string()
                    .contains("Amazon Bedrock auth cannot be combined with apiKey: false"),
                "{error}"
            );
        }
    }

    #[tokio::test]
    async fn caller_headers_override_default_auth_and_json_content_type() {
        // Chat completions: caller Authorization and Content-Type win.
        let chat_server = spawn_fake_server(200, "OK", "text/event-stream", "data: [DONE]\n\n".into());
        let provider = ConfigProvider::from_config(
            "mockprov",
            &json!({
                "package": "aisdk:@ai-sdk/openai-compatible",
                "settings": {"baseURL": chat_server.base_url.clone(), "apiKey": "sk-provider"}
            }),
        )
        .expect("chat provider")
        .with_retry_policy(no_retry());
        let mut model = test_model(json!({}));
        model.headers = BTreeMap::from([
            ("Authorization".to_owned(), "Bearer caller-token".to_owned()),
            ("Content-Type".to_owned(), "application/json; charset=utf-8".to_owned()),
        ])
        .into();
        let stream = provider
            .stream_chat(&model, &[ChatMessage::text("user", "hi")], &[], "ses_1", &[])
            .await
            .expect("chat request");
        drop(stream);
        assert_eq!(chat_server.captured_header("Authorization").as_deref(), Some("Bearer caller-token"));
        assert_eq!(
            chat_server.captured_header("content-type").as_deref(),
            Some("application/json; charset=utf-8")
        );

        // Anthropic Messages: caller x-api-key wins while required betas merge
        // with a caller Anthropic-Beta value.
        let anthropic_server = spawn_fake_server(200, "OK", "text/event-stream", "data: [DONE]\n\n".into());
        let anthropic = ConfigProvider::from_config(
            "anthropic",
            &json!({
                "package": "aisdk:@ai-sdk/anthropic",
                "settings": {"baseURL": anthropic_server.base_url.clone(), "apiKey": "sk-ant-provider"}
            }),
        )
        .expect("anthropic provider")
        .with_retry_policy(no_retry());
        let mut anthropic_model = test_model(json!({}));
        anthropic_model.provider_id = "anthropic".into();
        anthropic_model.headers = BTreeMap::from([
            ("X-Api-Key".to_owned(), "sk-ant-caller".to_owned()),
            ("Anthropic-Beta".to_owned(), "custom-beta-1".to_owned()),
        ])
        .into();
        let stream = anthropic
            .stream_chat(&anthropic_model, &[ChatMessage::text("user", "hi")], &[], "ses_1", &[])
            .await
            .expect("anthropic request");
        drop(stream);
        assert_eq!(anthropic_server.captured_header("x-api-key").as_deref(), Some("sk-ant-caller"));
        let beta_header = anthropic_server.captured_header("anthropic-beta").unwrap_or_default();
        let betas: Vec<&str> = beta_header.split(',').map(str::trim).collect();
        assert!(betas.contains(&"custom-beta-1"), "betas: {betas:?}");
        assert!(betas.contains(&"interleaved-thinking-2025-05-14"), "betas: {betas:?}");

        // Bedrock bearer: caller Authorization and Content-Type win.
        let bedrock_server = spawn_fake_server(200, "OK", "application/vnd.amazon.eventstream", String::new());
        let bedrock = ConfigProvider::from_config(
            "amazon-bedrock",
            &json!({
                "package": "aisdk:@ai-sdk/amazon-bedrock",
                "settings": {
                    "baseURL": bedrock_server.base_url.clone(),
                    "region": "us-east-1",
                    "apiKey": "bedrock-token",
                    "fetchModels": false
                }
            }),
        )
        .expect("bedrock provider")
        .with_retry_policy(no_retry());
        let mut bedrock_model = test_model(json!({}));
        bedrock_model.provider_id = "amazon-bedrock".into();
        bedrock_model.headers = BTreeMap::from([
            ("Authorization".to_owned(), "Bearer caller-bedrock".to_owned()),
            ("Content-Type".to_owned(), "application/json; charset=utf-8".to_owned()),
        ])
        .into();
        let stream = bedrock
            .stream_chat(&bedrock_model, &[ChatMessage::text("user", "hi")], &[], "ses_1", &[])
            .await
            .expect("bedrock request");
        drop(stream);
        assert_eq!(
            bedrock_server.captured_header("Authorization").as_deref(),
            Some("Bearer caller-bedrock")
        );
        assert_eq!(
            bedrock_server.captured_header("content-type").as_deref(),
            Some("application/json; charset=utf-8")
        );

        // Media JSON: caller auth and Content-Type win; multipart keeps the
        // generated boundary even when caller set Content-Type.
        let speech_server = spawn_fake_server(200, "OK", "audio/mpeg", "abc".into());
        let speech_provider = ConfigProvider::from_config(
            "mockprov",
            &json!({
                "package": "aisdk:@ai-sdk/openai-compatible",
                "settings": {"baseURL": speech_server.base_url.clone(), "apiKey": "sk-provider"}
            }),
        )
        .expect("speech provider")
        .with_retry_policy(no_retry());
        let mut media_model = test_model(json!({}));
        media_model.headers = BTreeMap::from([
            ("Authorization".to_owned(), "Bearer media-caller".to_owned()),
            ("Content-Type".to_owned(), "application/vnd.test+json".to_owned()),
        ])
        .into();
        speech_provider
            .speech(
                &media_model,
                SpeechInput {
                    text: "hello".to_owned(),
                    ..Default::default()
                },
            )
            .await
            .expect("speech request");
        assert_eq!(
            speech_server.captured_header("Authorization").as_deref(),
            Some("Bearer media-caller")
        );
        assert_eq!(
            speech_server.captured_header("content-type").as_deref(),
            Some("application/vnd.test+json")
        );

        let transcribe_server = spawn_fake_server(200, "OK", "application/json", r#"{"text":"hello"}"#.into());
        let transcribe_provider = ConfigProvider::from_config(
            "mockprov",
            &json!({
                "package": "aisdk:@ai-sdk/openai-compatible",
                "settings": {"baseURL": transcribe_server.base_url.clone(), "apiKey": "sk-provider"}
            }),
        )
        .expect("transcribe provider")
        .with_retry_policy(no_retry());
        let mut transcribe_model = test_model(json!({}));
        transcribe_model.headers = BTreeMap::from([
            ("Authorization".to_owned(), "Bearer audio-caller".to_owned()),
            ("Content-Type".to_owned(), "application/json".to_owned()),
        ])
        .into();
        transcribe_provider
            .transcribe(
                &transcribe_model,
                TranscriptionInput {
                    audio: vec![1, 2, 3],
                    mime: "audio/wav".to_owned(),
                    language: None,
                    prompt: None,
                    timestamps: None,
                },
            )
            .await
            .expect("transcription request");
        assert_eq!(
            transcribe_server.captured_header("Authorization").as_deref(),
            Some("Bearer audio-caller")
        );
        let content_type = transcribe_server.captured_header("content-type").unwrap_or_default();
        assert!(
            content_type.starts_with("multipart/form-data; boundary="),
            "content-type: {content_type}"
        );
    }
}

#[cfg(test)]
mod new_provider_tests {
    use super::*;
    use serde_json::json;
    use std::sync::Arc;

    fn model(provider: &str, id: &str, settings: Value) -> ModelInfo {
        ModelInfo {
            id: id.into(),
            model_id: id.into(),
            provider_id: provider.into(),
            model_type: "chat".into(),
            family: None,
            name: id.into(),
            package: None,
            settings: settings.into(),
            headers: BTreeMap::new().into(),
            capabilities: json!({"tools": true}).into(),
            variants: Arc::from([]),
            cost: None,
            limit: Some(json!({"output": 4096}).into()),
            enabled: true,
            status: None,
        }
    }

    #[test]
    fn builtin_vercel_and_refuseless_providers_default_to_gateway_endpoints() {
        let vercel = ConfigProvider::from_config("vercel", &json!({})).expect("vercel provider");
        assert_eq!(vercel.id, "vercel");
        assert_eq!(vercel.transport, Transport::VercelGateway);
        assert_eq!(vercel.base_url, VERCEL_GATEWAY_BASE_URL);
        assert_eq!(vercel.integration_id(), "vercel");

        let refuseless = ConfigProvider::from_config("refuseless", &json!({})).expect("refuseless provider");
        assert_eq!(refuseless.id, "refuseless");
        assert_eq!(refuseless.transport, Transport::ChatCompletions);
        assert_eq!(refuseless.base_url, REFUSELESS_BASE_URL);
        assert_eq!(refuseless.integration_id(), "refuseless");
    }

    #[test]
    fn vercel_legacy_config_uses_gateway_transport_and_preserves_base_url() {
        let provider = ConfigProvider::from_config(
            "vercel",
            &json!({
                "npm": "@ai-sdk/gateway",
                "options": {"apiKey": "vck_test", "baseURL": "http://127.0.0.1:9/v1"}
            }),
        )
        .expect("vercel config provider");
        assert_eq!(provider.transport, Transport::VercelGateway);
        assert_eq!(provider.base_url, "http://127.0.0.1:9/v1");
        assert_eq!(provider.api_key.as_deref(), Some("vck_test"));
        assert_eq!(provider.integration_id(), "vercel");
    }

    #[test]
    fn vercel_gateway_model_families_select_matching_protocols() {
        let transport = Transport::VercelGateway;
        assert_eq!(
            transport.for_model(&model("vercel", "zai/glm-5.3", json!({}))),
            Transport::ChatCompletions
        );
        assert_eq!(
            transport.for_model(&model("vercel", "anthropic/claude-sonnet-5", json!({}))),
            Transport::AnthropicMessages
        );
        assert_eq!(
            transport.for_model(&model("vercel", "openai/gpt-5.4", json!({}))),
            Transport::OpenAiResponses
        );
        assert_eq!(
            transport.for_model(&model("vercel", "spacexai/grok-4", json!({}))),
            Transport::OpenAiResponses
        );
    }

    #[test]
    fn refuseless_chat_body_uses_max_tokens_and_drops_internal_settings() {
        let model = model(
            "refuseless",
            "glm-5.3-abliterated",
            json!({
                "baseURL": REFUSELESS_BASE_URL,
                "provider": "refuseless",
                "compatibility": {
                    "reasoningField": "reasoning_content",
                    "maxTokensField": "max_tokens"
                }
            }),
        );
        let body = build_body(&model, &[ChatMessage::text("user", "hi")], &[]).expect("body");
        assert_eq!(body["max_tokens"], json!(4096));
        assert!(body.get("max_completion_tokens").is_none());
        for dropped in ["baseURL", "provider", "compatibility"] {
            assert!(body.get(dropped).is_none(), "{dropped} leaked into the body: {body}");
        }
    }
}
