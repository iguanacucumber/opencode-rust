pub mod config_provider;
pub(crate) mod freeform;
pub mod go;
pub mod openrouter;
pub(crate) mod tool_updates;

use crate::types::{
    ChatMessage, ModelInfo, Provider, ProviderInfo, StreamEvent, TranscriptionInput, TranscriptionOutput, TranscriptionTiming,
};
use serde_json::{Map, Value, json};
use std::collections::{BTreeMap, HashMap, HashSet};
use std::sync::{Arc, OnceLock, RwLock};

// --- Provider request retries (429/5xx backoff, retry-after) ---
//
// Upstream retries transient provider failures with an exponential schedule
// and treats a provider's `retry-after` as a minimum gap (see
// `packages/core/src/model-retry.ts`). This port keeps the same shape but a
// deliberately small budget: at most `max_retries` extra sends, doubling from
// `base_delay_ms`, and no single wait above 30 seconds.

/// Default number of provider retries when [`RETRY_MAX_ENV`] is unset.
pub const DEFAULT_RETRY_MAX: u8 = 2;
/// First retry gap; each later retry doubles it.
pub const DEFAULT_RETRY_BASE_DELAY_MS: u64 = 1_000;
/// Per-gap ceiling, including provider-requested `retry-after` delays.
pub const RETRY_MAX_DELAY_MS: u64 = 30_000;
/// Env override for [`RetryPolicy::max_retries`] (`0` disables retries).
pub const RETRY_MAX_ENV: &str = "OPENCODE_RUST_RETRY_MAX";

/// Bounded retry budget for provider requests.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RetryPolicy {
    /// Extra attempts after the initial send.
    pub max_retries: u8,
    /// Delay before the first retry; doubled for each later retry.
    pub base_delay_ms: u64,
}

impl Default for RetryPolicy {
    fn default() -> Self {
        Self {
            max_retries: DEFAULT_RETRY_MAX,
            base_delay_ms: DEFAULT_RETRY_BASE_DELAY_MS,
        }
    }
}

impl RetryPolicy {
    /// Policy with [`RETRY_MAX_ENV`] applied when it holds a valid `u8`.
    #[must_use]
    pub fn from_env() -> Self {
        let max_retries = crate::types::env_var_compat(RETRY_MAX_ENV)
            .ok()
            .and_then(|value| parse_retry_max(&value))
            .unwrap_or(DEFAULT_RETRY_MAX);
        Self {
            max_retries,
            ..Self::default()
        }
    }
}

/// Delay before retry number `attempt` (`0` is the first retry), or `None`
/// when the policy's retries are exhausted.
///
/// `retry_after` is a provider hint in milliseconds (see [`retry_after_ms`]);
/// it is honored as a minimum, as upstream does, and the result is capped at
/// [`RETRY_MAX_DELAY_MS`].
#[must_use]
pub fn retry_delay(attempt: u8, retry_after: Option<u64>, policy: &RetryPolicy) -> Option<std::time::Duration> {
    if attempt >= policy.max_retries {
        return None;
    }
    let factor = 1u64.checked_shl(u32::from(attempt)).unwrap_or(u64::MAX);
    let backoff = policy.base_delay_ms.saturating_mul(factor);
    let millis = retry_after.map_or(backoff, |requested| backoff.max(requested));
    Some(std::time::Duration::from_millis(millis.min(RETRY_MAX_DELAY_MS)))
}

/// Structured provider request failure (upstream `AIError` reason categories).
/// Carried inside `anyhow::Error` so media/generate handlers can map the
/// reason (`content_filter`, ...) and HTTP status on `ProviderRequestError`.
#[derive(Debug, Clone)]
pub struct RequestFailure {
    pub reason: String,
    pub status: Option<u16>,
    pub message: String,
}

impl std::fmt::Display for RequestFailure {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.message)
    }
}

impl std::error::Error for RequestFailure {}

fn failure_json_message(text: &str) -> (String, String, String) {
    let parsed = serde_json::from_str::<Value>(text).ok();
    let error = parsed.as_ref().and_then(|value| value.get("error"));
    let field = |key: &str| -> String {
        error
            .and_then(|error| error.get(key))
            .and_then(Value::as_str)
            .or_else(|| parsed.as_ref().and_then(|value| value.get(key)).and_then(Value::as_str))
            .unwrap_or("")
            .to_string()
    };
    let code = field("code");
    let ty = field("type");
    let message = error
        .and_then(|error| error.get("message"))
        .and_then(Value::as_str)
        .or_else(|| error.and_then(Value::as_str))
        .map(str::to_string)
        .or_else(|| {
            parsed
                .as_ref()
                .and_then(|value| value.get("message"))
                .and_then(Value::as_str)
                .map(str::to_string)
        })
        .unwrap_or_else(|| text.trim().chars().take(512).collect());
    (code, ty, message)
}

/// Classify a non-success provider HTTP response into a [`RequestFailure`].
pub fn classify_provider_failure(status: reqwest::StatusCode, text: &str, prefix: &str) -> anyhow::Error {
    let (code, ty, detail) = failure_json_message(text);
    let haystack = format!("{code} {ty} {detail}").to_ascii_lowercase();
    let reason = if haystack.contains("content_filter")
        || haystack.contains("content-filter")
        || haystack.contains("content_filtered")
        || haystack.contains("data_inspection_failed")
        || haystack.contains("guardrail")
    {
        "content_filter"
    } else if status == reqwest::StatusCode::UNAUTHORIZED || status == reqwest::StatusCode::FORBIDDEN {
        "authentication"
    } else if status == reqwest::StatusCode::TOO_MANY_REQUESTS {
        "rate_limit"
    } else if status == reqwest::StatusCode::BAD_REQUEST || status == reqwest::StatusCode::UNPROCESSABLE_ENTITY {
        "invalid_request"
    } else if status == reqwest::StatusCode::SERVICE_UNAVAILABLE {
        "overloaded"
    } else {
        "provider"
    };
    let display = if detail.is_empty() {
        format!("{prefix} failed with status {status}")
    } else {
        format!("{prefix} failed with status {status}: {detail}")
    };
    anyhow::Error::new(RequestFailure {
        reason: reason.to_string(),
        status: Some(status.as_u16()),
        message: display,
    })
}

/// Whether a provider status is transient enough to retry: 408, 429, or 5xx.
#[must_use]
pub fn is_retryable_status(status: reqwest::StatusCode) -> bool {
    status == reqwest::StatusCode::REQUEST_TIMEOUT || status == reqwest::StatusCode::TOO_MANY_REQUESTS || status.is_server_error()
}

/// Provider-requested delay from `retry-after-ms` (milliseconds) or
/// `retry-after` (seconds or an HTTP date), in milliseconds. Invalid or
/// absent headers yield `None`.
#[must_use]
pub fn retry_after_ms(headers: &reqwest::header::HeaderMap) -> Option<u64> {
    if let Some(millis) = headers
        .get("retry-after-ms")
        .and_then(|value| value.to_str().ok())
        .and_then(parse_millis)
    {
        return Some(millis);
    }
    let value = headers.get(reqwest::header::RETRY_AFTER)?.to_str().ok()?.trim();
    if let Some(millis) = parse_seconds(value) {
        return Some(millis);
    }
    let at = http_date_to_epoch_ms(value)?;
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |elapsed| elapsed.as_millis().min(u128::from(u64::MAX)) as u64);
    Some(u64::try_from(at.max(0)).unwrap_or(u64::MAX).saturating_sub(now))
}

fn parse_millis(value: &str) -> Option<u64> {
    parse_non_negative(value).map(|millis| millis.ceil().min(u64::MAX as f64) as u64)
}

fn parse_seconds(value: &str) -> Option<u64> {
    parse_non_negative(value).map(|seconds| (seconds * 1_000.0).ceil().min(u64::MAX as f64) as u64)
}

fn parse_non_negative(value: &str) -> Option<f64> {
    let number: f64 = value.trim().parse().ok()?;
    (number.is_finite() && number >= 0.0).then_some(number)
}

fn parse_retry_max(value: &str) -> Option<u8> {
    value.trim().parse().ok()
}

const MONTH_NAMES: [&str; 12] = ["Jan", "Feb", "Mar", "Apr", "May", "Jun", "Jul", "Aug", "Sep", "Oct", "Nov", "Dec"];

fn month_number(name: &str) -> Option<i64> {
    MONTH_NAMES
        .iter()
        .position(|month| month.eq_ignore_ascii_case(name))
        .map(|index| index as i64 + 1)
}

fn http_clock_ms(year: i64, month: i64, day: i64, clock: &str) -> Option<i64> {
    if !(1..=31).contains(&day) {
        return None;
    }
    let mut parts = clock.split(':');
    let hour: i64 = parts.next()?.parse().ok()?;
    let minute: i64 = parts.next()?.parse().ok()?;
    let second: i64 = parts.next()?.parse().ok()?;
    if parts.next().is_some() || hour > 23 || minute > 59 || second > 60 {
        return None;
    }
    Some(((days_from_civil(year, month, day) * 86_400) + hour * 3_600 + minute * 60 + second) * 1_000)
}

/// Parse an HTTP-date (`Sun, 06 Nov 1994 08:49:37 GMT`, the obsolete RFC 850
/// form, asctime, or the ISO-8601 spelling some proxies emit) to epoch ms.
fn http_date_to_epoch_ms(text: &str) -> Option<i64> {
    let text = text.trim();
    if let Some((_, rest)) = text.split_once(',') {
        let tokens: Vec<&str> = rest.split_whitespace().collect();
        if tokens.len() == 5 && tokens[4].eq_ignore_ascii_case("GMT") {
            let day: i64 = tokens[0].parse().ok()?;
            let month = month_number(tokens[1])?;
            let year: i64 = tokens[2].parse().ok()?;
            return http_clock_ms(year, month, day, tokens[3]);
        }
        // RFC 850: Sunday, 06-Nov-94 08:49:37 GMT
        if tokens.len() == 3 && tokens[2].eq_ignore_ascii_case("GMT") {
            let mut date = tokens[0].split('-');
            let day: i64 = date.next()?.parse().ok()?;
            let month = month_number(date.next()?)?;
            let year: i64 = date.next()?.parse().ok()?;
            if date.next().is_some() {
                return None;
            }
            let year = if year < 100 {
                if year >= 70 { 1900 + year } else { 2000 + year }
            } else {
                year
            };
            return http_clock_ms(year, month, day, tokens[1]);
        }
        return None;
    }
    // asctime: Sun Nov  6 08:49:37 1994
    let tokens: Vec<&str> = text.split_whitespace().collect();
    if tokens.len() == 5 {
        let month = month_number(tokens[1])?;
        let day: i64 = tokens[2].parse().ok()?;
        let year: i64 = tokens[4].parse().ok()?;
        return http_clock_ms(year, month, day, tokens[3]);
    }
    iso8601_to_epoch_ms(text)
}

/// Send a provider request through `policy`'s retry budget.
///
/// `request` is called once per attempt, so it must rebuild the request (the
/// body/headers are cloned/borrowed by the caller's closure). Retryable
/// responses (408/429/5xx) and transport errors are retried with
/// [`retry_delay`]; the final response is returned even when its status is
/// still an error, leaving body/context handling to the caller. Transport
/// errors are returned once the budget is spent.
///
/// # Errors
/// Returns the last transport error when every attempt failed to produce a
/// response.
pub async fn with_retry<F, Fut>(policy: &RetryPolicy, mut request: F) -> reqwest::Result<reqwest::Response>
where
    F: FnMut() -> Fut,
    Fut: std::future::Future<Output = reqwest::Result<reqwest::Response>>,
{
    let mut attempt = 0u8;
    loop {
        match request().await {
            Ok(response) if response.status().is_success() => return Ok(response),
            Ok(response) => {
                let status = response.status();
                if !is_retryable_status(status) {
                    return Ok(response);
                }
                let retry_after = retry_after_ms(response.headers());
                if let Some(delay) = retry_delay(attempt, retry_after, policy) {
                    tracing::debug!(
                        attempt,
                        status = %status,
                        delay_ms = delay.as_millis(),
                        "retrying provider response"
                    );
                    tokio::time::sleep(delay).await;
                    attempt = attempt.saturating_add(1);
                    continue;
                }
                return Ok(response);
            }
            Err(error) => {
                if let Some(delay) = retry_delay(attempt, None, policy) {
                    tracing::debug!(
                        attempt,
                        error = %error,
                        delay_ms = delay.as_millis(),
                        "retrying provider request after transport error"
                    );
                    tokio::time::sleep(delay).await;
                    attempt = attempt.saturating_add(1);
                    continue;
                }
                return Err(error);
            }
        }
    }
}

// --- Active integration credentials (DB-backed credential store bridge) ---
//
// Credentials live in SQLite (`Db::*_credential`) and are selected per
// integration there. The coordinator loads the active entries after startup
// and after every credential mutation and calls `Registry::apply_active_credentials`
// (or the free `apply_active_credentials` / `set_active_credentials`).
// Providers resolve the active credential at request time, so switching or
// deleting a credential changes the next request without a restart. This
// module-level map is process-wide because credentials are global in this
// server (one registry per process); each provider only consults it when it
// was built for the registry/from-`from_env` (direct test constructors opt
// out and can use `set_integration_credential` instead).

static ACTIVE_CREDENTIAL_KEYS: OnceLock<RwLock<HashMap<String, String>>> = OnceLock::new();
static ACTIVE_CREDENTIAL_ENTRIES: OnceLock<RwLock<HashMap<String, Value>>> = OnceLock::new();

fn active_credential_keys() -> &'static RwLock<HashMap<String, String>> {
    ACTIVE_CREDENTIAL_KEYS.get_or_init(|| RwLock::new(HashMap::new()))
}

fn active_credential_entries() -> &'static RwLock<HashMap<String, Value>> {
    ACTIVE_CREDENTIAL_ENTRIES.get_or_init(|| RwLock::new(HashMap::new()))
}

/// Active stored credential entry (full wire value) for an integration.
/// Used by consumers that need account metadata or non-key credential
/// types in addition to the resolved secret.
#[must_use]
pub fn active_credential_entry(integration_id: &str) -> Option<Value> {
    let guard = active_credential_entries().read().unwrap_or_else(|poisoned| poisoned.into_inner());
    guard.get(integration_id).cloned()
}

/// Active API key/access token currently resolved for `integration_id`.
/// This is the request-time lookup used by providers; `None` means fall back
/// to configured/environment credentials.
#[must_use]
pub fn integration_credential_key(integration_id: &str) -> Option<String> {
    let guard = active_credential_keys().read().unwrap_or_else(|poisoned| poisoned.into_inner());
    guard.get(integration_id).cloned()
}

fn credential_secret_from_value(value: &Value) -> Option<String> {
    match value.get("type").and_then(Value::as_str) {
        Some("key") => value
            .get("key")
            .and_then(Value::as_str)
            .filter(|key| !key.is_empty())
            .map(ToOwned::to_owned),
        Some("oauth") => value
            .get("access")
            .and_then(Value::as_str)
            .filter(|access| !access.is_empty())
            .map(ToOwned::to_owned),
        _ => None,
    }
}

/// Extract the usable secret string from a wire `Credential.Entry` (or a
/// bare `Credential.Value`) for provider auth. Key credentials yield
/// `value.key`; OAuth credentials yield `value.access` (upstream
/// `nativeCredentialSettings` maps both to the provider apiKey/token).
#[must_use]
pub fn credential_entry_secret(entry: &Value) -> Option<String> {
    let raw = entry.get("value").unwrap_or(entry);
    let value = match raw {
        Value::String(text) => match serde_json::from_str::<Value>(text) {
            Ok(parsed) if parsed.is_object() => parsed,
            _ => serde_json::json!({"type": "key", "key": text}),
        },
        other => other.clone(),
    };
    credential_secret_from_value(&value)
}

/// Replace the process-wide active credential map from wire credential
/// entries (the result of `Db::list_credentials` or
/// `Db::active_credentials_map().values()`). Entries with `active: false`
/// are ignored; for each integration whose selected entry is a key or OAuth
/// credential, its secret becomes the request-time provider credential.
/// Any integration without a usable active entry falls back to configured
/// / environment credentials. Pass an empty slice to clear all overrides.
pub fn apply_active_credentials(creds: &[Value]) {
    let mut next: HashMap<String, String> = HashMap::new();
    let mut next_entries: HashMap<String, Value> = HashMap::new();
    for entry in creds {
        if entry.get("active").and_then(Value::as_bool) == Some(false) {
            continue;
        }
        let Some(integration_id) = entry
            .get("integrationID")
            .or_else(|| entry.get("integrationId"))
            .or_else(|| entry.get("integration_id"))
            .and_then(Value::as_str)
            .filter(|id| !id.is_empty())
        else {
            continue;
        };
        // Only entries carrying a credential `value` wrapper apply here; a
        // bare value without integrationID is handled above.
        if !entry.is_object() || !entry.as_object().is_some_and(|obj| obj.contains_key("value")) {
            continue;
        }
        next_entries.insert(integration_id.to_owned(), entry.clone());
        match credential_entry_secret(entry) {
            Some(secret) => {
                next.insert(integration_id.to_owned(), secret);
            }
            None => {
                // Selected credential is not a key/OAuth value (e.g.
                // external): it does not supply a static provider key, and
                // it must not leave an older entry's secret active.
                next.remove(integration_id);
            }
        }
    }
    let mut guard = active_credential_keys().write().unwrap_or_else(|poisoned| poisoned.into_inner());
    *guard = next;
    let mut entries_guard = active_credential_entries().write().unwrap_or_else(|poisoned| poisoned.into_inner());
    *entries_guard = next_entries;
}

/// Clear all process-wide active credential overrides (providers fall back
/// to configured/environment keys).
#[allow(dead_code)]
pub fn clear_active_credentials() {
    let mut guard = active_credential_keys().write().unwrap_or_else(|poisoned| poisoned.into_inner());
    guard.clear();
    let mut entries_guard = active_credential_entries().write().unwrap_or_else(|poisoned| poisoned.into_inner());
    entries_guard.clear();
}

/// Convenience coordinator hook mirroring [`Registry::apply_active_credentials`].
#[allow(dead_code)]
pub fn set_active_credentials(_registry: &Registry, creds: &[Value]) {
    apply_active_credentials(creds);
}

#[cfg(test)]
pub(crate) struct CredentialTestGuard {
    _lock: std::sync::MutexGuard<'static, ()>,
}

#[cfg(test)]
impl Drop for CredentialTestGuard {
    fn drop(&mut self) {
        clear_active_credentials();
    }
}

/// Serialize tests that mutate the process-wide active credential map and
/// clear it before/after each test.
#[cfg(test)]
pub(crate) fn lock_credential_tests() -> CredentialTestGuard {
    static LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());
    let lock = LOCK.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
    clear_active_credentials();
    CredentialTestGuard { _lock: lock }
}

pub struct Registry {
    pub providers: Vec<Arc<dyn Provider>>,
    pub infos: Vec<ProviderInfo>,
    pub models: std::sync::RwLock<Vec<ModelInfo>>,
}

/// Normalize an AI SDK package specifier (with optional `aisdk:` prefix) to
/// OpenCode's native provider package (`aisdk-native.ts` PACKAGES).
pub(crate) fn normalize_package_name(package: &str) -> String {
    let spec = package.strip_prefix("aisdk:").unwrap_or(package);
    match spec {
        "@ai-sdk/amazon-bedrock" => "@opencode/ai/providers/amazon-bedrock",
        "@ai-sdk/alibaba" => "@opencode/ai/providers/alibaba/chat",
        "@ai-sdk/anthropic" => "@opencode/ai/providers/anthropic",
        "@ai-sdk/azure" => "@opencode/ai/providers/azure/responses",
        "@ai-sdk/cerebras" => "@opencode/ai/providers/cerebras",
        "@ai-sdk/cohere" => "@opencode/ai/providers/cohere",
        "@ai-sdk/deepinfra" => "@opencode/ai/providers/deepinfra",
        "@ai-sdk/google" => "@opencode/ai/providers/google",
        "@ai-sdk/google-vertex" => "@opencode/ai/providers/google-vertex",
        "@ai-sdk/google-vertex/anthropic" => "@opencode/ai/providers/google-vertex/messages",
        "@ai-sdk/groq" => "@opencode/ai/providers/groq",
        "@ai-sdk/mistral" => "@opencode/ai/providers/mistral",
        "@ai-sdk/openai" => "@opencode/ai/providers/openai",
        "@ai-sdk/openai-compatible" => "@opencode/ai/providers/openai-compatible",
        "@ai-sdk/togetherai" => "@opencode/ai/providers/togetherai",
        "@ai-sdk/xai" => "@opencode/ai/providers/xai",
        "@ai-sdk/gateway" => "@opencode/ai/providers/vercel-ai-gateway",
        "@openrouter/ai-sdk-provider" => "@opencode/ai/providers/openrouter",
        "ai-gateway-provider" => "@opencode/ai/providers/cloudflare-ai-gateway",
        "venice-ai-sdk-provider" => "@opencode/ai/providers/venice",
        other => other,
    }
    .to_string()
}

pub(crate) fn add_provider_identity(provider_id: &str, package: &str, settings: &mut Value) {
    if package == "@opencode/ai/providers/openai-compatible"
        && let Some(object) = settings.as_object_mut()
        && !object.contains_key("provider")
    {
        object.insert("provider".to_string(), serde_json::json!(provider_id));
    }
}

pub(crate) fn builtin_provider_info(id: &str) -> Option<ProviderInfo> {
    let lower = id.to_ascii_lowercase();
    match lower.as_str() {
        "openrouter" => Some(ProviderInfo {
            id: "openrouter".into(),
            integration_id: Some("openrouter".into()),
            name: "OpenRouter".into(),
            activation: Some(crate::catalog::activation_for("openrouter").into()),
            package: Some("@opencode/ai/providers/openrouter".into()),
            settings: serde_json::json!({"baseURL":"https://openrouter.ai/api/v1"}),
            headers: BTreeMap::from([
                ("HTTP-Referer".into(), "https://opencode.ai/".into()),
                ("X-Title".into(), "opencode".into()),
            ]),
        }),
        "opencode-go" => Some(ProviderInfo {
            id: "opencode-go".into(),
            integration_id: Some("opencode".into()),
            name: "OpenCode Go".into(),
            activation: Some(crate::catalog::activation_for("opencode-go").into()),
            package: Some("@opencode/ai/providers/openai-compatible".into()),
            settings: serde_json::json!({"baseURL":"https://opencode.ai/inference/go/openai/v1"}),
            headers: BTreeMap::new(),
        }),
        "vercel" | "vercel-ai-gateway" => Some(ProviderInfo {
            id: id.to_owned(),
            integration_id: Some("vercel".into()),
            name: "Vercel AI Gateway".into(),
            activation: Some(crate::catalog::activation_for("vercel").into()),
            package: Some("@opencode/ai/providers/vercel-ai-gateway".into()),
            settings: serde_json::json!({"baseURL":"https://ai-gateway.vercel.sh/v1"}),
            headers: BTreeMap::new(),
        }),
        "refuseless" => Some(ProviderInfo {
            id: id.to_owned(),
            integration_id: Some("refuseless".into()),
            name: "Refuseless".into(),
            activation: Some(crate::catalog::activation_for("refuseless").into()),
            package: Some("@opencode/ai/providers/openai-compatible".into()),
            settings: serde_json::json!({"baseURL":"https://api.refuseless.com/v1"}),
            headers: BTreeMap::new(),
        }),
        _ => None,
    }
}

pub fn provider_infos() -> Vec<ProviderInfo> {
    ["openrouter", "opencode-go", "vercel", "refuseless"]
        .into_iter()
        .filter_map(builtin_provider_info)
        .collect()
}

/// Provider infos defined in a merged `opencode.json` config value
/// (`providers.<id>`, legacy singular `provider` also accepted). `name`
/// falls back to the provider id; `settings` falls back to a synthesized
/// `{"baseURL": ...}` when only `baseURL` is configured. Malformed entries
/// are skipped.
#[must_use]
pub fn config_provider_infos(cfg: &Value) -> Vec<ProviderInfo> {
    let mut infos = Vec::new();
    for section in ["providers", "provider"] {
        let Some(providers) = cfg.get(section).and_then(Value::as_object) else {
            continue;
        };
        for (id, provider) in providers {
            if id.is_empty() || !provider.is_object() {
                continue;
            }
            let builtin = builtin_provider_info(id);
            let mut headers = BTreeMap::new();
            if let Some(map) = provider.get("headers").and_then(Value::as_object) {
                for (key, value) in map {
                    if let Some(value) = value.as_str() {
                        headers.insert(key.clone(), value.to_owned());
                    }
                }
            }
            let mut settings_map = serde_json::Map::new();
            if let Some(options) = provider.get("options").and_then(Value::as_object) {
                for (key, value) in options {
                    if !key.eq_ignore_ascii_case("headers") && !key.eq_ignore_ascii_case("body") {
                        settings_map.insert(key.clone(), value.clone());
                    }
                }
            }
            if let Some(settings) = provider.get("settings").and_then(Value::as_object) {
                for (key, value) in settings {
                    settings_map.insert(key.clone(), value.clone());
                }
            }
            if !settings_map
                .keys()
                .any(|key| key.eq_ignore_ascii_case("baseURL") || key.eq_ignore_ascii_case("base_url"))
                && let Some(base_url) = provider
                    .get("baseURL")
                    .or_else(|| provider.get("base_url"))
                    .or_else(|| provider.get("api"))
                    .and_then(Value::as_str)
                    .filter(|s| !s.is_empty())
            {
                settings_map.insert("baseURL".to_owned(), Value::String(base_url.to_owned()));
            }
            if let Some(builtin) = &builtin
                && let Some(builtin_settings) = builtin.settings.as_object()
            {
                for (key, value) in builtin_settings {
                    if !settings_map.keys().any(|existing| existing.eq_ignore_ascii_case(key)) {
                        settings_map.insert(key.clone(), value.clone());
                    }
                }
            }
            let mut settings = Value::Object(settings_map);
            let explicit_package = provider
                .get("package")
                .or_else(|| provider.get("npm"))
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
                .map(normalize_package_name);
            let package = explicit_package.or_else(|| builtin.as_ref().and_then(|info| info.package.clone()));
            if let Some(package) = package.as_deref() {
                add_provider_identity(id, package, &mut settings);
            }
            let integration_id = provider
                .get("integrationID")
                .or_else(|| provider.get("integrationId"))
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
                .map(|s| s.to_owned())
                .or_else(|| builtin.as_ref().and_then(|info| info.integration_id.clone()));
            let name = provider
                .get("name")
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
                .map(|s| s.to_owned())
                .or_else(|| builtin.as_ref().map(|info| info.name.clone()))
                .unwrap_or_else(|| id.clone());
            let activation = provider
                .get("activation")
                .and_then(|value| value.as_str().or_else(|| value.get("activation").and_then(Value::as_str)))
                .filter(|s| !s.is_empty())
                .unwrap_or("enabled")
                .to_owned();
            let info = ProviderInfo {
                id: id.clone(),
                integration_id,
                name,
                activation: Some(activation),
                package,
                settings,
                headers,
            };
            if let Some(existing) = infos.iter_mut().find(|existing: &&mut ProviderInfo| existing.id == info.id) {
                *existing = info;
            } else {
                infos.push(info);
            }
        }
    }
    infos
}

/// Normalize raw `?types=` query values: split on commas, trim, lowercase,
/// drop empties, deduplicate preserving first-seen order. Accepts both
/// repeated parameters (`types=image&types=chat`) and comma lists
/// (`types=image,chat`).
#[must_use]
pub fn normalize_model_types(values: &[String]) -> Vec<String> {
    let mut seen = HashSet::new();
    let mut out = Vec::new();
    for value in values {
        for part in value.split(',') {
            let part = part.trim().to_ascii_lowercase();
            if !part.is_empty() && seen.insert(part.clone()) {
                out.push(part);
            }
        }
    }
    out
}

/// Zero-valued `UsageLimits.Meter` (`percent`/`limited`/`resetsAt`).
fn zero_meter() -> Value {
    serde_json::json!({"percent": 0, "limited": false, "resetsAt": 0})
}

/// Minimal valid `UsageLimits.Info` with no usage data: an empty
/// workspace and no Console budgets, and no `go` meters (the schema
/// requires only `workspace` + `budgets`; `go` is optional). Used when
/// the Go usage payload is absent or malformed.
#[must_use]
pub fn empty_usage_limits() -> Value {
    serde_json::json!({
        "workspace": {"id": "", "usageURL": ""},
        "budgets": []
    })
}

/// Number value without a trailing `.0` for whole values, so a Go
/// `percent: 42` round-trips as `42`, not `42.0`.
fn json_number(value: f64) -> Value {
    if value.is_finite() && value.fract() == 0.0 && value.abs() < 9_007_199_254_740_992.0 {
        serde_json::json!(value as i64)
    } else {
        serde_json::json!(value)
    }
}

fn parse_fixed(text: &str, range: std::ops::Range<usize>) -> Option<i64> {
    text.get(range)?.parse().ok()
}

/// Days since 1970-01-01 for a civil date (Howard Hinnant's algorithm).
fn days_from_civil(year: i64, month: i64, day: i64) -> i64 {
    let year = if month <= 2 { year - 1 } else { year };
    let era = if year >= 0 { year } else { year - 399 } / 400;
    let yoe = year - era * 400;
    let mp = (month + 9) % 12;
    let doy = (153 * mp + 2) / 5 + day - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era * 146_097 + doe - 719_468
}

/// Parse an ISO-8601 timestamp (`YYYY-MM-DD[THH:MM[:SS[.frac]]][Z|±HH[:MM]]`,
/// date-only = midnight UTC, missing zone = UTC) to epoch milliseconds.
fn iso8601_to_epoch_ms(text: &str) -> Option<i64> {
    let text = text.trim();
    let bytes = text.as_bytes();
    if bytes.len() < 10 || bytes[4] != b'-' || bytes[7] != b'-' {
        return None;
    }
    let year = parse_fixed(text, 0..4)?;
    let month = parse_fixed(text, 5..7)?;
    let day = parse_fixed(text, 8..10)?;
    if !(1..=12).contains(&month) || !(1..=31).contains(&day) {
        return None;
    }
    let days = days_from_civil(year, month, day);
    if bytes.len() == 10 {
        return Some(days * 86_400_000);
    }
    if !matches!(bytes[10], b'T' | b't' | b' ') || bytes.len() < 16 || bytes[13] != b':' {
        return None;
    }
    let hour = parse_fixed(text, 11..13)?;
    let minute = parse_fixed(text, 14..16)?;
    if hour > 23 || minute > 59 {
        return None;
    }
    let mut pos = 16usize;
    let mut second = 0i64;
    let mut frac_ms = 0i64;
    if bytes.get(pos) == Some(&b':') {
        second = parse_fixed(text, 17..19)?;
        if second > 60 {
            return None;
        }
        pos = 19;
        if matches!(bytes.get(pos), Some(b'.' | b',')) {
            let start = pos + 1;
            let mut end = start;
            while end < bytes.len() && bytes[end].is_ascii_digit() {
                end += 1;
            }
            if end == start {
                return None;
            }
            let frac = &text[start..end];
            let millis = format!("{:0<3}", &frac[..frac.len().min(3)]);
            frac_ms = millis.parse().ok()?;
            pos = end;
        }
    }
    let mut offset_secs = 0i64;
    if pos < bytes.len() {
        match bytes[pos] {
            b'Z' | b'z' => {
                if pos + 1 != bytes.len() {
                    return None;
                }
            }
            b'+' | b'-' => {
                let sign = if bytes[pos] == b'-' { -1 } else { 1 };
                let offset_hour = parse_fixed(text, pos + 1..pos + 3)?;
                let mut idx = pos + 3;
                let mut offset_minute = 0i64;
                if bytes.get(idx) == Some(&b':') {
                    idx += 1;
                }
                if idx < bytes.len() {
                    offset_minute = parse_fixed(text, idx..idx + 2)?;
                    idx += 2;
                }
                if idx != bytes.len() || offset_hour > 23 || offset_minute > 59 {
                    return None;
                }
                offset_secs = sign * (offset_hour * 3_600 + offset_minute * 60);
            }
            _ => return None,
        }
    }
    Some(((days * 86_400 + hour * 3_600 + minute * 60 + second - offset_secs) * 1_000) + frac_ms)
}

/// Epoch timestamp to epoch milliseconds: values below `1e10` are read
/// as epoch seconds (2026 ≈ 1.8e9), larger ones as already-milliseconds
/// (2026 ≈ 1.8e12). Non-positive/non-finite values become `0`.
fn epoch_number_to_ms(value: f64) -> i64 {
    if !value.is_finite() || value <= 0.0 {
        0
    } else if value < 10_000_000_000.0 {
        (value * 1_000.0).round() as i64
    } else {
        value.round() as i64
    }
}

fn resets_at_ms(value: &Value) -> i64 {
    match value {
        Value::Number(number) => number.as_f64().map_or(0, epoch_number_to_ms),
        Value::String(text) => text
            .trim()
            .parse::<f64>()
            .map_or_else(|_| iso8601_to_epoch_ms(text).unwrap_or(0), epoch_number_to_ms),
        _ => 0,
    }
}

fn meter_percent(meter: &Value) -> f64 {
    for key in ["percent", "percentage", "usedPercent", "utilization"] {
        let parsed = match meter.get(key) {
            Some(Value::Number(number)) => number.as_f64(),
            Some(Value::String(text)) => text.trim().parse().ok(),
            _ => None,
        };
        if let Some(percent) = parsed.filter(|percent| percent.is_finite()) {
            return percent.clamp(0.0, 100.0);
        }
    }
    0.0
}

fn meter_limited(meter: &Value, percent: f64) -> bool {
    if let Some(limited) = meter.get("limited").and_then(Value::as_bool) {
        return limited;
    }
    if let Some(status) = meter.get("status").and_then(Value::as_str) {
        let status = status.trim().to_ascii_lowercase();
        if matches!(status.as_str(), "ok" | "available" | "active") {
            return false;
        }
        if status.contains("limit") || matches!(status.as_str(), "exceeded" | "blocked" | "denied") {
            return true;
        }
    }
    percent >= 100.0
}

/// One Go window (`{status, percent, resetsAt}`) as a `UsageLimits.Meter`
/// (`{percent, limited, resetsAt}`); missing/non-object windows are zero
/// meters. `resetsAt` accepts the Go ISO-8601 string, an epoch-ms/seconds
/// number, or a numeric string.
fn meter_from_go(raw: Option<&Value>) -> Value {
    let Some(meter) = raw.filter(|value| value.is_object()) else {
        return zero_meter();
    };
    let percent = meter_percent(meter);
    serde_json::json!({
        "percent": json_number(percent),
        "limited": meter_limited(meter, percent),
        "resetsAt": meter.get("resetsAt").map_or(0, resets_at_ms)
    })
}

fn workspace_from_go(top: &Value, usage: &Value) -> Value {
    let mut id = String::new();
    let mut name: Option<String> = None;
    let mut usage_url = String::new();
    for source in [top, usage] {
        if id.is_empty() {
            id = source
                .get("workspace")
                .and_then(Value::as_str)
                .filter(|text| !text.is_empty())
                .map(ToOwned::to_owned)
                .or_else(|| {
                    source
                        .get("workspace")
                        .and_then(|workspace| workspace.get("id"))
                        .and_then(Value::as_str)
                        .filter(|text| !text.is_empty())
                        .map(ToOwned::to_owned)
                })
                .or_else(|| {
                    ["workspaceID", "workspaceId", "orgID", "orgId"].iter().find_map(|key| {
                        source
                            .get(*key)
                            .and_then(Value::as_str)
                            .filter(|text| !text.is_empty())
                            .map(ToOwned::to_owned)
                    })
                })
                .unwrap_or_default();
        }
        if name.is_none() {
            name = source
                .get("workspace")
                .and_then(|workspace| workspace.get("name"))
                .and_then(Value::as_str)
                .filter(|text| !text.is_empty())
                .map(ToOwned::to_owned);
        }
        if usage_url.is_empty() {
            usage_url = source
                .get("workspace")
                .and_then(|workspace| workspace.get("usageURL").or_else(|| workspace.get("usageUrl")))
                .and_then(Value::as_str)
                .filter(|text| !text.is_empty())
                .map(ToOwned::to_owned)
                .unwrap_or_default();
        }
    }
    let mut workspace = serde_json::Map::new();
    workspace.insert("id".to_owned(), Value::String(id));
    if let Some(name) = name {
        workspace.insert("name".to_owned(), Value::String(name));
    }
    workspace.insert("usageURL".to_owned(), Value::String(usage_url));
    Value::Object(workspace)
}

/// Map a Go `GET /v1/usage` response to upstream `UsageLimits.Info`.
///
/// Go shape (bearer-key endpoint): `{"usage": {"rolling": {...},
/// "weekly": {...}, "monthly": {...}}}` where each window carries
/// `status` (`"ok"`/`"rate-limited"`), `percent` (used, 0–100) and
/// `resetsAt` (ISO-8601 string). The bare `{rolling, weekly, monthly}`
/// object is also accepted. Mapping:
///
/// - `usage.<window>` → `go.<window>` `UsageLimits.Meter`: `percent`
///   clamped to 0–100, `limited` from an explicit bool, else `status`
///   (`"ok"` → false, any `*limit*`/`exceeded`/`blocked`/`denied` →
///   true), else `percent >= 100`; `resetsAt` converted to epoch ms.
///   Missing/non-object windows become zero meters (the schema
///   requires all three).
/// - `workspace`: preserved from a `workspace` object/`workspaceID`
///   when present, else `{"id": "", "usageURL": ""}` — the bearer
///   usage endpoint carries no Console workspace identity.
/// - `budgets`: always `[]` — Console budgets need the signed-in
///   Console workspace, which this payload does not carry.
///
/// Absent/malformed `usage` yields [`empty_usage_limits`].
#[must_use]
pub fn usage_limits_from_go(v: &Value) -> Value {
    let windows = ["rolling", "weekly", "monthly"];
    let usage = if let Some(usage) = v.get("usage").filter(|value| value.is_object()) {
        Some(usage)
    } else if let Some(usage) = v.get("data").and_then(|data| data.get("usage")).filter(|value| value.is_object()) {
        Some(usage)
    } else if windows.iter().any(|key| v.get(*key).is_some()) {
        Some(v)
    } else {
        None
    };
    let Some(usage) = usage else {
        return empty_usage_limits();
    };
    let meters = usage
        .get("meters")
        .filter(|value| value.is_object())
        .filter(|value| windows.iter().any(|key| value.get(*key).is_some()))
        .unwrap_or(usage);
    serde_json::json!({
        "workspace": workspace_from_go(v, usage),
        "go": {
            "rolling": meter_from_go(meters.get("rolling")),
            "weekly": meter_from_go(meters.get("weekly")),
            "monthly": meter_from_go(meters.get("monthly"))
        },
        "budgets": []
    })
}

pub fn build_registry() -> Registry {
    let mut providers: Vec<Arc<dyn Provider>> = Vec::new();
    // env-presence decides live providers; always register so /api/model lists them
    providers.push(Arc::new(openrouter::OpenRouterProvider::from_env()));
    providers.push(Arc::new(go::GoProvider::from_env()));
    for id in ["vercel", "refuseless"] {
        if let Some(provider) = config_provider::ConfigProvider::from_config(id, &serde_json::json!({})) {
            providers.push(Arc::new(provider.with_registry_credentials()));
        }
    }
    Registry {
        providers,
        infos: provider_infos(),
        models: std::sync::RwLock::new(crate::catalog::fallback_models()),
    }
}

/// [`build_registry`] merged with a merged-config value: config-defined
/// providers appear in `infos` and their models in `models` (upserted, so
/// re-applying the same config is idempotent). Callers with a live-refreshed
/// catalog should instead call [`Registry::merge_config`] *after* assigning
/// the refreshed models, or the refresh will overwrite the config models.
#[must_use]
#[allow(dead_code)]
pub fn build_registry_with_config(cfg: &Value) -> Registry {
    let mut registry = build_registry();
    registry.merge_config(cfg);
    registry
}

/// Whether a tool-result message's `content` carries an error marker. Session
/// history marks failed tool parts with `{text, is_error: true}` (or an array
/// part carrying `is_error`/`type: "error"`), so provider adapters can map it
/// to provider-specific status fields (Bedrock `status: "error"`, Anthropic
/// `is_error: true`, ...) instead of always reporting success. Plain string
/// content is never inferred as an error.
#[must_use]
pub(crate) fn content_is_tool_error(content: Option<&Value>) -> bool {
    match content {
        Some(Value::Object(map)) => object_is_tool_error(map),
        Some(Value::Array(parts)) => parts.iter().any(part_is_tool_error),
        _ => false,
    }
}

fn object_is_tool_error(map: &serde_json::Map<String, Value>) -> bool {
    map.get("is_error").or_else(|| map.get("isError")).and_then(Value::as_bool) == Some(true)
        || map.get("type").and_then(Value::as_str).is_some_and(|kind| {
            matches!(
                kind.to_ascii_lowercase().as_str(),
                "error" | "tool-error" | "tool_error" | "tool-result-error"
            )
        })
        || map
            .get("error")
            .is_some_and(|error| !error.is_null() && *error != Value::Bool(false))
        || map
            .get("state")
            .and_then(|state| state.get("status"))
            .and_then(Value::as_str)
            .is_some_and(|status| matches!(status.to_ascii_lowercase().as_str(), "error" | "failed" | "errored"))
}

fn part_is_tool_error(part: &Value) -> bool {
    part.as_object().is_some_and(|map| {
        object_is_tool_error(map) || (map.get("is_error").or_else(|| map.get("isError")).and_then(Value::as_bool) == Some(true))
    })
}

fn message_content_part_text(part: &Value) -> Option<&str> {
    match part {
        Value::String(text) => Some(text.as_str()),
        Value::Object(map) => map
            .get("text")
            .and_then(Value::as_str)
            .or_else(|| map.get("content").and_then(Value::as_str)),
        _ => None,
    }
}

fn tool_object_text(map: &serde_json::Map<String, Value>) -> String {
    if let Some(text) = map.get("text").and_then(Value::as_str) {
        return text.to_owned();
    }
    if let Some(error) = map.get("error").filter(|error| !error.is_null()) {
        if let Some(text) = error.as_str() {
            return text.to_owned();
        }
        if let Some(text) = error.get("message").and_then(Value::as_str) {
            return text.to_owned();
        }
        return error.to_string();
    }
    if let Some(message) = map.get("message").and_then(Value::as_str) {
        return message.to_owned();
    }
    Value::Object(map.clone()).to_string()
}

/// Canonical base64 media content part carried inside a `ChatMessage`
/// before protocol lowering. Mirrors upstream `MediaPart` for base64
/// payloads: `{type: "media", media: {type: "base64", mime, data},
/// filename?}`.
#[must_use]
pub fn internal_media_part(mime: &str, data_b64: &str, name: Option<&str>) -> Value {
    internal_media_part_owned(mime.to_owned(), data_b64.to_owned(), name)
}

/// Owned-string variant of [`internal_media_part`] that moves the base64
/// payload into the JSON value instead of cloning it a second time. Large
/// media payloads make this copy difference significant.
pub fn internal_media_part_owned(mime: String, data_b64: String, name: Option<&str>) -> Value {
    let mut media = Map::new();
    media.insert("type".to_string(), Value::String("base64".to_string()));
    media.insert("mime".to_string(), Value::String(mime));
    media.insert("data".to_string(), Value::String(data_b64));
    let mut part = Map::new();
    part.insert("type".to_string(), Value::String("media".to_string()));
    part.insert("media".to_string(), Value::Object(media));
    if let Some(name) = name.filter(|name| !name.is_empty()) {
        part.insert("filename".to_string(), Value::String(name.to_owned()));
    }
    Value::Object(part)
}

fn data_url_mime(url: &str) -> Option<Option<String>> {
    let rest = url.strip_prefix("data:")?;
    let (meta, _) = rest.split_once(',')?;
    let mime = meta
        .split(';')
        .next()
        .map(|mime| mime.trim().to_ascii_lowercase())
        .filter(|mime| !mime.is_empty());
    Some(mime)
}

/// Cheap metadata extraction for a media content part (mime + filename)
/// without cloning its base64 payload. Returns `None` for non-media parts.
pub(crate) fn media_part_meta(part: &Value) -> Option<(String, Option<String>)> {
    let kind = part.get("type").and_then(Value::as_str)?;
    let name_of = |part: &Value| {
        part.get("filename")
            .or_else(|| part.get("name"))
            .and_then(Value::as_str)
            .filter(|name| !name.is_empty())
            .map(str::to_owned)
    };
    if kind == "media" {
        let media = part.get("media")?;
        let mime = media
            .get("mime")
            .or_else(|| media.get("mediaType"))
            .and_then(Value::as_str)?
            .to_string();
        return Some((mime, name_of(part)));
    }
    if kind == "image_url" || kind == "video_url" {
        let wrapper = part.get(kind)?;
        let url = wrapper.get("url").and_then(Value::as_str).or_else(|| wrapper.as_str())?;
        let mime = data_url_mime(url)?.unwrap_or_else(|| if kind == "image_url" { "image/png" } else { "video/mp4" }.to_string());
        return Some((mime, name_of(part)));
    }
    if kind == "input_audio" {
        let audio = part.get("input_audio")?;
        let data = audio.get("data").and_then(Value::as_str)?;
        let format = audio
            .get("format")
            .and_then(Value::as_str)
            .unwrap_or("wav")
            .trim()
            .to_ascii_lowercase();
        let mime = match data_url_mime(data) {
            Some(Some(mime)) => mime,
            Some(None) => format!("audio/{format}"),
            None => match format.as_str() {
                "mp3" | "mpeg" => "audio/mpeg".to_string(),
                "wav" | "wave" => "audio/wav".to_string(),
                other if !other.is_empty() => format!("audio/{other}"),
                _ => "audio/wav".to_string(),
            },
        };
        return Some((mime, None));
    }
    if kind == "file" {
        let file = part.get("file")?;
        let data_url = file.get("file_data").and_then(Value::as_str)?;
        let mime = data_url_mime(data_url)?.unwrap_or_else(|| "application/pdf".to_string());
        return Some((mime, name_of(part)));
    }
    None
}

fn is_canonical_internal_media_part(part: &Value) -> bool {
    part.get("type").and_then(Value::as_str) == Some("media")
        && part.pointer("/media/type").and_then(Value::as_str) == Some("base64")
        && part.pointer("/media/mime").and_then(Value::as_str).is_some()
        && part.pointer("/media/data").and_then(Value::as_str).is_some()
        && part.get("filename").is_none_or(Value::is_string)
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ContentMedia {
    pub mime: String,
    pub data: String,
    pub name: Option<String>,
}

fn parse_data_url(url: &str) -> Option<(Option<String>, String)> {
    let rest = url.strip_prefix("data:")?;
    let (meta, payload) = rest.split_once(',')?;
    let parts: Vec<&str> = meta.split(';').collect();
    let mime = parts
        .first()
        .map(|mime| mime.trim().to_ascii_lowercase())
        .filter(|mime| !mime.is_empty());
    let is_base64 = parts.iter().any(|part| part.eq_ignore_ascii_case("base64"));
    if is_base64 {
        return Some((mime, payload.to_string()));
    }
    // Percent-decoded inline data is rare; encode its bytes so every
    // downstream protocol gets one uniform base64 representation.
    let raw = crate::oauth_flow::percent_decode_pub(payload, false);
    Some((mime, crate::simd::base64_encode(raw.as_bytes())))
}

/// Extract a base64 media payload from either the internal media part
/// shape or the already-lowered OpenAI-style content part shapes
/// (`image_url`, `input_audio`, `file`, `video_url`).
pub(crate) fn media_part_data(part: &Value) -> Option<ContentMedia> {
    let kind = part.get("type").and_then(Value::as_str)?;
    if kind == "media" {
        let media = part.get("media")?;
        let mime = media
            .get("mime")
            .or_else(|| media.get("mediaType"))
            .and_then(Value::as_str)?
            .to_string();
        let data = if let Some(data) = media.get("data").and_then(Value::as_str) {
            data.to_string()
        } else {
            parse_data_url(media.get("url").and_then(Value::as_str)?)?.1
        };
        let name = part
            .get("filename")
            .or_else(|| part.get("name"))
            .and_then(Value::as_str)
            .filter(|name| !name.is_empty())
            .map(str::to_owned);
        return Some(ContentMedia { mime, data, name });
    }
    if kind == "image_url" || kind == "video_url" {
        let wrapper = part.get(kind)?;
        let url = wrapper.get("url").and_then(Value::as_str).or_else(|| wrapper.as_str())?;
        if let Some((mime, data)) = parse_data_url(url) {
            let mime = mime.unwrap_or_else(|| if kind == "image_url" { "image/png" } else { "video/mp4" }.to_string());
            let name = part
                .get("filename")
                .or_else(|| part.get("name"))
                .and_then(Value::as_str)
                .filter(|name| !name.is_empty())
                .map(str::to_owned);
            return Some(ContentMedia { mime, data, name });
        }
        return None;
    }
    if kind == "input_audio" {
        let audio = part.get("input_audio")?;
        let data = audio.get("data").and_then(Value::as_str)?;
        let format = audio
            .get("format")
            .and_then(Value::as_str)
            .unwrap_or("wav")
            .trim()
            .to_ascii_lowercase();
        let (mime, data) = if let Some((mime, data)) = parse_data_url(data) {
            (mime.unwrap_or_else(|| format!("audio/{format}")), data)
        } else {
            let mime = match format.as_str() {
                "mp3" | "mpeg" => "audio/mpeg".to_string(),
                "wav" | "wave" => "audio/wav".to_string(),
                other if !other.is_empty() => format!("audio/{other}"),
                _ => "audio/wav".to_string(),
            };
            (mime, data.to_string())
        };
        return Some(ContentMedia { mime, data, name: None });
    }
    if kind == "file" {
        let file = part.get("file")?;
        let data_url = file.get("file_data").and_then(Value::as_str)?;
        let (mime, data) = parse_data_url(data_url)?;
        let name = file
            .get("filename")
            .and_then(Value::as_str)
            .filter(|name| !name.is_empty())
            .map(str::to_owned);
        return Some(ContentMedia {
            mime: mime.unwrap_or_else(|| "application/pdf".to_string()),
            data,
            name,
        });
    }
    None
}

/// Owned variant of [`media_part_data`]: for the canonical internal media
/// part it moves the mime/data/name strings out of the JSON value instead of
/// cloning the base64 payload. Falls back to the borrowed helper for legacy
/// shapes.
pub(crate) fn media_part_data_owned(part: Value) -> Option<ContentMedia> {
    let canonical = part.get("type").and_then(Value::as_str) == Some("media")
        && part.pointer("/media/type").and_then(Value::as_str) == Some("base64")
        && part.pointer("/media/mime").and_then(Value::as_str).is_some()
        && part.pointer("/media/data").and_then(Value::as_str).is_some();
    if !canonical {
        return media_part_data(&part);
    }
    let Value::Object(mut object) = part else {
        return None;
    };
    let name = object
        .remove("filename")
        .or_else(|| object.remove("name"))
        .and_then(|value| match value {
            Value::String(name) if !name.is_empty() => Some(name),
            _ => None,
        });
    let Value::Object(mut media) = object.remove("media")? else {
        return None;
    };
    let mime = match media.remove("mime").or_else(|| media.remove("mediaType"))? {
        Value::String(mime) => mime,
        _ => return None,
    };
    let data = match media.remove("data")? {
        Value::String(data) => data,
        _ => return None,
    };
    Some(ContentMedia { mime, data, name })
}

/// Whether `message` carries any media content parts (`media_part_data`).
pub(crate) fn message_has_media(message: &ChatMessage) -> bool {
    message
        .content
        .as_ref()
        .and_then(Value::as_array)
        .is_some_and(|parts| parts.iter().any(|part| media_part_data(part).is_some()))
}

fn media_modality(mime: &str) -> Option<&'static str> {
    let bare = mime.split(';').next().unwrap_or("").trim().to_ascii_lowercase();
    if bare.starts_with("image/") {
        Some("image")
    } else if bare.starts_with("audio/") {
        Some("audio")
    } else if bare.starts_with("video/") {
        Some("video")
    } else if bare == "application/pdf" {
        Some("pdf")
    } else {
        None
    }
}

/// Whether one `capabilities.input` entry covers a media modality. Catalog
/// entries may be bare modality names (`image`, `pdf`) or concrete MIME types
/// (`image/jpeg`, `application/pdf`).
fn input_modality_matches(item: &str, modality: &str) -> bool {
    let item = item.to_ascii_lowercase();
    if item.starts_with(modality) {
        return true;
    }
    match modality {
        "image" => item.starts_with("image/"),
        "audio" => item.starts_with("audio/"),
        "video" => item.starts_with("video/"),
        "pdf" => item == "application/pdf",
        _ => false,
    }
}

fn model_supports_media(model: &ModelInfo, mime: &str, modality: &str) -> bool {
    let capabilities = model.capabilities.as_ref();
    let inputs = capabilities
        .get("input")
        .or_else(|| capabilities.pointer("/capabilities/input"))
        .and_then(Value::as_array);
    let supported = match inputs {
        Some(items) => items
            .iter()
            .any(|item| item.as_str().is_some_and(|value| input_modality_matches(value, modality))),
        None => matches!(modality, "image" | "text"),
    };
    if !supported {
        return false;
    }
    // Upstream only carries audio/video on APIs that accept them: Gemini
    // generate-content, Interactions and Responses. Our config provider's
    // Gemini transport is the one such route wired here.
    if matches!(modality, "audio" | "video") {
        let package = model.package.as_deref().unwrap_or("").to_ascii_lowercase();
        let settings_provider = model
            .settings
            .as_object()
            .and_then(|settings| {
                settings
                    .iter()
                    .find(|(key, _)| key.eq_ignore_ascii_case("provider"))
                    .and_then(|(_, value)| value.as_str())
            })
            .unwrap_or("")
            .to_ascii_lowercase();
        let google = model.provider_id.eq_ignore_ascii_case("google") || package.contains("google") || settings_provider == "google";
        if !google {
            return false;
        }
    }
    if modality == "image" && (model.provider_id == "xai" || model.provider_id.starts_with("xai")) {
        let bare = mime.split(';').next().unwrap_or("").trim().to_ascii_lowercase();
        if !matches!(bare.as_str(), "image/png" | "image/jpeg" | "image/webp") {
            return false;
        }
    }
    true
}

fn unsupported_media_replacement(media: &ContentMedia, model: &ModelInfo) -> Option<String> {
    let modality = media_modality(&media.mime)?;
    if model_supports_media(model, &media.mime, modality) {
        return None;
    }
    let label = match media.name.as_deref().filter(|name| !name.is_empty()) {
        Some(name) => format!("\"{name}\""),
        None => modality.to_string(),
    };
    Some(format!(
        "ERROR: Cannot read {label} (this model does not support {modality} input). Inform the user."
    ))
}

/// Replace media parts a model cannot consume with the upstream
/// `unsupportedParts` error text (`model-request.ts` v2.6.6), leaving
/// supported media in place for protocol lowering.
fn media_part_needs_filter(part: &Value, model: &ModelInfo) -> bool {
    let Some((mime, name)) = media_part_meta(part) else {
        return false;
    };
    // The replacement decision only needs mime/name; avoid cloning the
    // base64 payload just to test support.
    let meta = ContentMedia {
        mime,
        data: String::new(),
        name,
    };
    unsupported_media_replacement(&meta, model).is_some() || (!is_canonical_internal_media_part(part) && media_part_data(part).is_some())
}

fn filter_media_part_in_place(part: &mut Value, model: &ModelInfo) {
    let Some((mime, name)) = media_part_meta(part) else {
        return;
    };
    let meta = ContentMedia {
        mime,
        data: String::new(),
        name,
    };
    if let Some(error) = unsupported_media_replacement(&meta, model) {
        *part = serde_json::json!({"type": "text", "text": error});
    } else if !is_canonical_internal_media_part(part)
        && let Some(media) = media_part_data(part)
    {
        // Normalize any already-lowered media part back to the canonical
        // internal shape so every adapter shares one lowering path.
        let ContentMedia { mime, data, name } = media;
        *part = internal_media_part_owned(mime, data, name.as_deref());
    }
}

pub(crate) fn filter_unsupported_media(messages: &mut [ChatMessage], model: &ModelInfo) {
    for message in messages.iter_mut() {
        if !matches!(message.role.as_str(), "user" | "tool") {
            continue;
        }
        let Some(parts) = message.content.as_mut().and_then(Value::as_array_mut) else {
            continue;
        };
        for part in parts.iter_mut() {
            filter_media_part_in_place(part, model);
        }
    }
}

/// Shared-message variant: copies a message out of its `Arc` only when a
/// media part actually needs replacement or normalization.
pub(crate) fn filter_unsupported_media_shared(messages: &mut [Arc<ChatMessage>], model: &ModelInfo) {
    for message in messages.iter_mut() {
        if !matches!(message.role.as_str(), "user" | "tool") {
            continue;
        }
        let needs_change = message
            .content
            .as_ref()
            .and_then(Value::as_array)
            .is_some_and(|parts| parts.iter().any(|part| media_part_needs_filter(part, model)));
        if !needs_change {
            continue;
        }
        let message = Arc::make_mut(message);
        if let Some(parts) = message.content.as_mut().and_then(Value::as_array_mut) {
            for part in parts.iter_mut() {
                filter_media_part_in_place(part, model);
            }
        }
    }
}

/// Plain-text rendering of message `content`, including the structured
/// tool-error marker (`{text, is_error}`) produced by session history. Used
/// by provider adapters for tool-result content; non-marker objects still
/// render as compact JSON.
#[must_use]
pub(crate) fn message_content_text(content: Option<&Value>) -> String {
    match content {
        None | Some(Value::Null) => String::new(),
        Some(Value::String(text)) => text.clone(),
        Some(Value::Array(parts)) => parts
            .iter()
            .filter_map(|part| message_content_part_text(part).map(ToOwned::to_owned))
            .filter(|text| !text.is_empty())
            .collect::<Vec<_>>()
            .join("\n"),
        Some(Value::Object(map)) => tool_object_text(map),
        Some(other) => other.to_string(),
    }
}

/// Clone OpenAI-compatible messages, unwrapping the internal tool-error
/// content marker to plain text so server-side markers never leak into the
/// wire body of a chat-completions request.
#[must_use]
pub(crate) fn openai_compatible_messages(messages: &[ChatMessage]) -> Vec<ChatMessage> {
    openai_compatible_messages_with_custom(messages, &freeform::CustomTools::new())
}

/// Chat-completions message lowering with the request's custom (freeform)
/// tool map: assistant tool calls to currently custom tools replay as
/// `{id, type: "custom", custom: {name, input}}` like upstream
/// `lowerToolCall`; everything else keeps the JSON function shape.
pub(crate) fn openai_compatible_messages_with_custom(messages: &[ChatMessage], customs: &freeform::CustomTools) -> Vec<ChatMessage> {
    let mut out: Vec<ChatMessage> = messages
        .iter()
        .map(|message| {
            if content_is_tool_error(message.content.as_ref()) {
                let mut normalized = message.clone();
                normalized.content = Some(Value::String(message_content_text(message.content.as_ref())));
                normalized
            } else {
                message.clone()
            }
        })
        .collect();
    freeform::rewrite_chat_tool_calls(&mut out, customs);
    out
}

/// Build one OpenAI-compatible message object from already-owned content and
/// borrowed small fields. Moves `content` instead of cloning it again, and
/// applies the same tool-error normalization and custom-tool call rewrite as
/// [`openai_compatible_messages_with_custom`].
pub(crate) fn openai_compatible_message_value_owned(
    role: &str,
    content: Option<Value>,
    tool_calls: Option<&Value>,
    tool_call_id: Option<&str>,
    name: Option<&str>,
    customs: &freeform::CustomTools,
) -> Value {
    let mut object = Map::new();
    object.insert("role".to_owned(), Value::String(role.to_owned()));
    if let Some(content) = content {
        object.insert("content".to_owned(), content);
    }
    if let Some(tool_calls) = tool_calls {
        let mut tool_calls = tool_calls.clone();
        if !customs.is_empty() && role.eq_ignore_ascii_case("assistant") {
            freeform::rewrite_chat_tool_calls_value(&mut tool_calls, customs);
        }
        object.insert("tool_calls".to_owned(), tool_calls);
    }
    if let Some(tool_call_id) = tool_call_id {
        object.insert("tool_call_id".to_owned(), Value::String(tool_call_id.to_owned()));
    }
    if let Some(name) = name {
        object.insert("name".to_owned(), Value::String(name.to_owned()));
    }
    Value::Object(object)
}

pub(crate) fn openai_compatible_message_value(message: &ChatMessage, customs: &freeform::CustomTools) -> Value {
    let content = message.content.as_ref().map(|content| {
        if content_is_tool_error(Some(content)) {
            Value::String(message_content_text(Some(content)))
        } else {
            content.clone()
        }
    });
    openai_compatible_message_value_owned(
        &message.role,
        content,
        message.tool_calls.as_ref(),
        message.tool_call_id.as_deref(),
        message.name.as_deref(),
        customs,
    )
}

/// Directly lower `messages` into the JSON array value for a request body,
/// avoiding the intermediate cloned `Vec<ChatMessage>` + second serialization
/// pass that duplicates large base64 media payloads.
pub(crate) fn openai_compatible_messages_value(messages: &[ChatMessage], customs: &freeform::CustomTools) -> anyhow::Result<Value> {
    Ok(Value::Array(
        messages
            .iter()
            .map(|message| openai_compatible_message_value(message, customs))
            .collect(),
    ))
}

/// Build one OpenAI-compatible message object moving all owned fields,
/// normalizing tool-error content and rewriting custom tool calls in place.
pub(crate) fn openai_compatible_message_from_parts(
    role: String,
    content: Option<Value>,
    mut tool_calls: Option<Value>,
    tool_call_id: Option<String>,
    name: Option<String>,
    customs: &freeform::CustomTools,
) -> Value {
    let assistant = role.eq_ignore_ascii_case("assistant");
    let mut object = Map::new();
    object.insert("role".to_owned(), Value::String(role));
    if let Some(content) = content {
        let content = if content_is_tool_error(Some(&content)) {
            Value::String(message_content_text(Some(&content)))
        } else {
            content
        };
        object.insert("content".to_owned(), content);
    }
    if let Some(tool_calls) = tool_calls.as_mut() {
        if !customs.is_empty() && assistant {
            freeform::rewrite_chat_tool_calls_value(tool_calls, customs);
        }
    }
    if let Some(tool_calls) = tool_calls {
        object.insert("tool_calls".to_owned(), tool_calls);
    }
    if let Some(tool_call_id) = tool_call_id {
        object.insert("tool_call_id".to_owned(), Value::String(tool_call_id));
    }
    if let Some(name) = name {
        object.insert("name".to_owned(), Value::String(name));
    }
    Value::Object(object)
}

/// Owned-message variant of [`openai_compatible_messages_value`]: moves each
/// message's content/tool-call values into the wire array instead of cloning
/// large base64 payloads.
pub(crate) fn openai_compatible_messages_value_owned(messages: Vec<ChatMessage>, customs: &freeform::CustomTools) -> anyhow::Result<Value> {
    Ok(Value::Array(
        messages
            .into_iter()
            .map(|message| {
                openai_compatible_message_from_parts(
                    message.role,
                    message.content,
                    message.tool_calls,
                    message.tool_call_id,
                    message.name,
                    customs,
                )
            })
            .collect(),
    ))
}

const JSON_BODY_CHUNK_SIZE: usize = 64 * 1024;

/// Chunked serialized JSON request body. Serializing consumes the owned JSON
/// value incrementally, freeing each string/tree as soon as its bytes have
/// been copied into the next chunk. That keeps peak memory near one request
/// payload instead of holding both the value tree and one contiguous byte
/// buffer (which would briefly double large base64 media payloads).
pub(crate) struct JsonBody {
    chunks: Vec<bytes::Bytes>,
    len: usize,
}

impl JsonBody {
    pub(crate) const fn len(&self) -> usize {
        self.len
    }

    pub(crate) fn from_chunks(chunks: Vec<bytes::Bytes>) -> Self {
        let len = chunks.iter().map(bytes::Bytes::len).sum();
        Self { chunks, len }
    }

    pub(crate) fn into_chunks(self) -> Vec<bytes::Bytes> {
        self.chunks
    }

    /// Flatten to contiguous bytes. Only used for paths that must hash/sign a
    /// contiguous request (e.g. AWS SigV4); normal sends stream the chunks.
    pub(crate) fn concat(&self) -> Vec<u8> {
        let mut out = Vec::with_capacity(self.len);
        for chunk in &self.chunks {
            out.extend_from_slice(chunk);
        }
        out
    }

    /// Build a fresh retryable reqwest body from the immutable chunks.
    pub(crate) fn reqwest_body(&self) -> reqwest::Body {
        let chunks = self.chunks.clone();
        reqwest::Body::wrap_stream(futures_util::stream::iter(chunks.into_iter().map(Ok::<_, std::io::Error>)))
    }
}

struct JsonChunkWriter {
    chunks: Vec<bytes::Bytes>,
    buf: Vec<u8>,
    len: usize,
}

impl JsonChunkWriter {
    fn new() -> Self {
        Self {
            chunks: Vec::new(),
            buf: Vec::with_capacity(JSON_BODY_CHUNK_SIZE),
            len: 0,
        }
    }

    fn take_chunk(&mut self) {
        if self.buf.is_empty() {
            return;
        }
        let next = Vec::with_capacity(JSON_BODY_CHUNK_SIZE);
        let chunk = std::mem::replace(&mut self.buf, next);
        self.chunks.push(bytes::Bytes::from(chunk));
    }

    fn finish(mut self) -> JsonBody {
        self.take_chunk();
        JsonBody {
            chunks: self.chunks,
            len: self.len,
        }
    }
}

impl std::io::Write for JsonChunkWriter {
    fn write(&mut self, mut buf: &[u8]) -> std::io::Result<usize> {
        let total = buf.len();
        while !buf.is_empty() {
            if self.buf.len() >= JSON_BODY_CHUNK_SIZE {
                self.take_chunk();
            }
            let room = JSON_BODY_CHUNK_SIZE - self.buf.len();
            let take = room.min(buf.len());
            self.buf.extend_from_slice(&buf[..take]);
            self.len += take;
            buf = &buf[take..];
        }
        Ok(total)
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

fn write_json_value_owned<W: std::io::Write>(out: &mut W, value: Value) -> anyhow::Result<()> {
    use std::io::Write as _;
    match value {
        Value::Null => out.write_all(b"null")?,
        Value::Bool(true) => out.write_all(b"true")?,
        Value::Bool(false) => out.write_all(b"false")?,
        Value::Number(number) => serde_json::to_writer(&mut *out, &number)?,
        Value::String(text) => serde_json::to_writer(&mut *out, &text)?,
        Value::Array(items) => {
            out.write_all(b"[")?;
            let mut first = true;
            for item in items {
                if !first {
                    out.write_all(b",")?;
                }
                first = false;
                write_json_value_owned(out, item)?;
            }
            out.write_all(b"]")?;
        }
        Value::Object(map) => {
            out.write_all(b"{")?;
            let mut first = true;
            for (key, value) in map {
                if !first {
                    out.write_all(b",")?;
                }
                first = false;
                serde_json::to_writer(&mut *out, &key)?;
                out.write_all(b":")?;
                write_json_value_owned(out, value)?;
            }
            out.write_all(b"}")?;
        }
    }
    Ok(())
}

/// Serialize an owned JSON value into bounded chunks while freeing each
/// string/subtree as it is written, preserving the exact compact JSON bytes
/// of `serde_json::to_vec`.
pub(crate) fn serialize_json_chunks(value: Value) -> anyhow::Result<JsonBody> {
    let mut writer = JsonChunkWriter::new();
    write_json_value_owned(&mut writer, value)?;
    Ok(writer.finish())
}

pub(crate) const THINKING_BINDING_BETA: &str = "thinking-binding-controls-2026-08-01";
pub(crate) const THINKING_TITLES_BETA: &str = "thinking-display-titles-2026-12-01";
pub(crate) const THINKING_UPDATES_BETA: &str = "thinking-display-updates-2026-08-18";
pub(crate) const INTERLEAVED_THINKING_BETA: &str = "interleaved-thinking-2025-05-14";

/// Parse the Claude version in a provider id, gateway namespace or catalog id,
/// without treating a snapshot date as a minor version.
fn claude_version(id: &str) -> Option<(u32, u32)> {
    let lower = id.to_ascii_lowercase();
    let mut search = 0usize;
    while let Some(relative) = lower[search..].find("claude-") {
        let start = search + relative + "claude-".len();
        let bytes = lower.as_bytes();
        let mut index = start;
        while index < bytes.len() && bytes[index].is_ascii_alphabetic() {
            index += 1;
        }
        if index == start || bytes.get(index) != Some(&b'-') {
            search = start;
            continue;
        }
        index += 1;
        let major_start = index;
        while index < bytes.len() && bytes[index].is_ascii_digit() {
            index += 1;
        }
        if index == major_start {
            search = start;
            continue;
        }
        let major: u32 = lower[major_start..index].parse().ok()?;
        let mut minor = 0u32;
        let mut after = index;
        if matches!(bytes.get(index), Some(b'.') | Some(b'-')) && index + 1 < bytes.len() && bytes[index + 1].is_ascii_digit() {
            let minor_start = index + 1;
            let mut minor_end = minor_start;
            while minor_end < bytes.len() && bytes[minor_end].is_ascii_digit() && minor_end - minor_start < 2 {
                minor_end += 1;
            }
            let boundary = minor_end == bytes.len() || matches!(bytes[minor_end], b'-' | b':' | b'@');
            if minor_end > minor_start && boundary {
                minor = lower[minor_start..minor_end].parse().unwrap_or(0);
                after = minor_end;
            }
        }
        if after == bytes.len() || matches!(bytes.get(after), Some(b'-') | Some(b':') | Some(b'@')) {
            return Some((major, minor));
        }
        search = start;
    }
    None
}

pub(crate) fn claude_at_least(id: &str, major: u32, minor: u32) -> bool {
    claude_version(id).is_some_and(|(maj, min)| maj > major || (maj == major && min >= minor))
}

fn thinking_block_binding_override(model: &ModelInfo) -> Option<bool> {
    model
        .capabilities
        .pointer("/reasoning/blockBinding")
        .and_then(Value::as_bool)
        .or_else(|| model.capabilities.get("supportsThinkingBlockBinding").and_then(Value::as_bool))
        .or_else(|| {
            model
                .settings
                .get("compatibility")
                .and_then(|compatibility| compatibility.get("supportsThinkingBlockBinding"))
                .and_then(Value::as_bool)
        })
}

pub(crate) fn supports_thinking_block_binding(model: &ModelInfo) -> bool {
    thinking_block_binding_override(model).unwrap_or_else(|| claude_at_least(&model.model_id, 5, 1) || claude_at_least(&model.id, 5, 1))
}

fn thinking_off(thinking: &Value) -> bool {
    matches!(thinking.get("type").and_then(Value::as_str), Some("disabled" | "between_tools"))
}

/// OpenAI/OpenRouter-style reasoning settings that are consumed during
/// lowering and must never be copied verbatim into an Anthropic Messages body
/// (Anthropic rejects top-level `reasoning`/`reasoning_effort` fields).
pub(crate) fn is_anthropic_reasoning_setting_key(key: &str) -> bool {
    matches!(
        key.to_ascii_lowercase().as_str(),
        "reasoning"
            | "reasoning_effort"
            | "reasoningeffort"
            | "reasoning_budget"
            | "reasoningbudget"
            | "budget_tokens"
            | "budgettokens"
            | "effort"
    )
}

fn anthropic_reasoning_effort(settings: &Map<String, Value>) -> Option<String> {
    let lookup = |key: &str| {
        settings
            .iter()
            .find(|(existing, _)| existing.eq_ignore_ascii_case(key))
            .map(|(_, value)| value)
    };
    if let Some(value) = lookup("reasoning") {
        if let Some(text) = value.as_str().filter(|text| !text.is_empty()) {
            return Some(text.to_owned());
        }
        if let Some(effort) = value.get("effort").and_then(Value::as_str).filter(|effort| !effort.is_empty()) {
            return Some(effort.to_owned());
        }
    }
    for key in ["reasoning_effort", "reasoningEffort", "effort"] {
        if let Some(effort) = lookup(key).and_then(Value::as_str).filter(|effort| !effort.is_empty()) {
            return Some(effort.to_owned());
        }
    }
    None
}

fn anthropic_reasoning_budget(settings: &Map<String, Value>) -> Option<u64> {
    let lookup = |key: &str| {
        settings
            .iter()
            .find(|(existing, _)| existing.eq_ignore_ascii_case(key))
            .map(|(_, value)| value)
    };
    let from_reasoning = lookup("reasoning").and_then(|reasoning| {
        ["budget_tokens", "budgetTokens", "max_tokens"]
            .iter()
            .find_map(|key| reasoning.get(*key).and_then(Value::as_u64))
    });
    from_reasoning.or_else(|| {
        ["budget_tokens", "budgetTokens"]
            .iter()
            .find_map(|key| lookup(key).and_then(Value::as_u64))
    })
}

/// Translate normalized reasoning/effort settings into the Anthropic Messages
/// fields (`thinking` for a token budget, `output_config.effort` for an effort
/// level). Explicit `thinking`/`output_config` settings win.
pub(crate) fn apply_anthropic_reasoning_settings(model: &ModelInfo, body: &mut Map<String, Value>) {
    let Some(settings) = model.settings.as_object() else {
        return;
    };
    if body.contains_key("thinking") {
        return;
    }
    if let Some(budget) = anthropic_reasoning_budget(settings).filter(|budget| *budget > 0) {
        body.insert("thinking".to_owned(), json!({"type": "enabled", "budget_tokens": budget}));
        return;
    }
    if body.contains_key("output_config") {
        return;
    }
    if let Some(effort) = anthropic_reasoning_effort(settings) {
        let effort = effort.to_ascii_lowercase();
        if !matches!(effort.as_str(), "none" | "disabled" | "off") {
            let normalized = if effort == "xhigh" { "max" } else { effort.as_str() };
            body.insert("output_config".to_owned(), json!({"effort": normalized}));
        }
    }
}

/// Apply Anthropic Messages / Bedrock Converse's default thinking block binding to a
/// Messages body: Claude 5.1+ asks the endpoint to drop a thinking block whose prefix
/// changed, unless thinking is off or a capability explicitly disables it.
pub(crate) fn apply_anthropic_thinking_default(model: &ModelInfo, body: &mut Map<String, Value>) {
    if let Some(thinking) = body.get("thinking") {
        if thinking_off(thinking) || !supports_thinking_block_binding(model) {
            return;
        }
    } else if !supports_thinking_block_binding(model) {
        return;
    }
    let mut thinking = body.get("thinking").and_then(Value::as_object).cloned().unwrap_or_else(|| {
        let mut object = Map::new();
        object.insert("type".to_owned(), json!("adaptive"));
        object
    });
    if thinking.get("type").and_then(Value::as_str) == Some("enabled")
        && let Some(budget) = thinking.remove("budgetTokens")
    {
        thinking.entry("budget_tokens".to_owned()).or_insert(budget);
    }
    let mut binding = thinking
        .get("block_binding")
        .and_then(Value::as_object)
        .cloned()
        .unwrap_or_default();
    binding
        .entry("prefix_mismatch_behavior".to_owned())
        .or_insert_with(|| json!("drop_block"));
    thinking.insert("block_binding".to_owned(), Value::Object(binding));
    body.insert("thinking".to_owned(), Value::Object(thinking));
}

pub(crate) fn required_anthropic_betas(body: &Value) -> Vec<&'static str> {
    let mut betas: Vec<&'static str> = vec![INTERLEAVED_THINKING_BETA];
    let requests_compaction = body
        .get("context_management")
        .or_else(|| body.get("contextManagement"))
        .and_then(|management| management.get("edits"))
        .and_then(Value::as_array)
        .is_some_and(|edits| !edits.is_empty());
    if requests_compaction {
        betas.push("compact-2026-01-12");
    }
    let has_tool_updates = body.get("messages").and_then(Value::as_array).is_some_and(|messages| {
        messages.iter().any(|message| {
            message.get("role").and_then(Value::as_str) == Some("system")
                && message.get("content").and_then(Value::as_array).is_some_and(|blocks| {
                    blocks
                        .iter()
                        .any(|block| matches!(block.get("type").and_then(Value::as_str), Some("tool_addition" | "tool_removal")))
                })
        })
    });
    if has_tool_updates {
        betas.push("inline-tools-2026-09-15");
    }
    if body.get("speed").is_some_and(|speed| !speed.is_null()) {
        betas.push("fast-mode-2026-02-01");
    }
    if let Some(thinking) = body.get("thinking").filter(|thinking| !thinking_off(thinking)) {
        if thinking.get("block_binding").is_some_and(|binding| !binding.is_null()) {
            betas.push(THINKING_BINDING_BETA);
        }
        match thinking.get("display").and_then(Value::as_str) {
            Some("titles") => betas.push(THINKING_TITLES_BETA),
            Some("updates") => betas.push(THINKING_UPDATES_BETA),
            _ => {}
        }
    }
    betas
}

pub(crate) fn merge_beta_header(headers: &mut Vec<(String, String)>, required: &[&str]) {
    if required.is_empty() {
        return;
    }
    let mut betas: Vec<String> = Vec::new();
    for (name, value) in headers.iter() {
        if name.eq_ignore_ascii_case("anthropic-beta") {
            for item in value.split(',').map(str::trim).filter(|item| !item.is_empty()) {
                if !betas.iter().any(|existing| existing == item) {
                    betas.push(item.to_owned());
                }
            }
        }
    }
    for item in required {
        if !betas.iter().any(|existing| existing == item) {
            betas.push((*item).to_owned());
        }
    }
    if betas.is_empty() {
        return;
    }
    let value = betas.join(",");
    if let Some(slot) = headers
        .iter_mut()
        .find(|(existing, _)| existing.eq_ignore_ascii_case("anthropic-beta"))
    {
        *slot = ("anthropic-beta".to_owned(), value);
    } else {
        headers.push(("anthropic-beta".to_owned(), value));
    }
}

/// Append one streaming response chunk to the raw SSE line buffer.
///
/// Keep bytes undecoded until a complete line is available: a multi-byte
/// UTF-8 sequence can be split across two network chunks.
pub(crate) fn push_sse_chunk(buf: &mut Vec<u8>, chunk: &[u8]) -> bool {
    const MAX_PENDING_SSE_LINE_BYTES: usize = 64 * 1024 * 1024;
    if buf.len().saturating_add(chunk.len()) > MAX_PENDING_SSE_LINE_BYTES {
        buf.clear();
        return false;
    }
    buf.extend_from_slice(chunk);
    true
}

pub(crate) fn sse_line_overflow_error() -> anyhow::Error {
    anyhow::anyhow!("provider stream sent an SSE line larger than 64 MiB")
}

/// Move all complete newline-terminated lines out of `buf` as lossy UTF-8,
/// leaving only the partial trailing line. Uses `memrchr` for the final
/// newline and copies only the small tail when splitting instead of copying
/// the whole complete block.
pub(crate) fn take_complete_sse_lines(buf: &mut Vec<u8>) -> String {
    let cut = memchr::memrchr(b'\n', buf).map_or(0, |index| index + 1);
    if cut == 0 {
        return String::new();
    }
    let complete = if cut == buf.len() {
        std::mem::take(buf)
    } else {
        let tail = buf.split_off(cut);
        std::mem::replace(buf, tail)
    };
    crate::simd::lossy_utf8(&complete).into_owned()
}

/// Decode and clear the unterminated trailing bytes at end of stream.
pub(crate) fn take_sse_tail(buf: &mut Vec<u8>) -> String {
    let tail = std::mem::take(buf);
    crate::simd::lossy_utf8(&tail).into_owned()
}

/// Stateful OpenAI chat-completions SSE parser. It carries custom
/// (freeform) tool-call state across chunks: custom calls stream raw text on
/// the wire and are re-encoded as JSON argument fragments for the tool's
/// string field (`{"patchText":"<raw>"}`), closing the JSON object when the
/// call finishes.
#[derive(Default)]
pub(crate) struct OpenAiToolIndexTracker {
    aliases: HashMap<usize, usize>,
    ids: HashMap<usize, String>,
    next: usize,
}

impl OpenAiToolIndexTracker {
    /// Resolve a wire tool-call index to the index this response tracks. Some compatible
    /// servers (notably Ollama) stream every parallel call at the same wire index with a new
    /// id; once that happens, later id-less chunks at the reused wire index follow the newest call.
    pub(crate) fn resolve(&mut self, wire: usize, explicit: bool, id: Option<&str>) -> usize {
        let id = id.filter(|id| !id.is_empty());
        let mapped = if explicit {
            self.aliases.get(&wire).copied().unwrap_or(wire)
        } else {
            wire
        };
        let occupant = self.ids.get(&mapped).map(String::as_str);
        let reused = explicit && id.is_some() && occupant.is_some_and(|occupant| Some(occupant) != id);
        let index = if reused {
            let matched = id.and_then(|id| {
                self.ids
                    .iter()
                    .find(|(_, existing)| existing.as_str() == id)
                    .map(|(index, _)| *index)
            });
            let target = matched.unwrap_or_else(|| {
                let index = self.next;
                self.next += 1;
                index
            });
            self.aliases.insert(wire, target);
            target
        } else {
            mapped
        };
        if let Some(id) = id {
            self.ids.insert(index, id.to_owned());
        }
        if self.next <= index {
            self.next = index + 1;
        }
        index
    }
}

pub(crate) struct OpenAiChatSseParser {
    custom_fields: HashMap<String, String>,
    custom_open: BTreeMap<usize, String>,
    tool_indices: OpenAiToolIndexTracker,
}

impl OpenAiChatSseParser {
    pub(crate) fn new(custom_fields: HashMap<String, String>) -> Self {
        Self {
            custom_fields,
            custom_open: BTreeMap::new(),
            tool_indices: OpenAiToolIndexTracker::default(),
        }
    }

    fn close_custom(&mut self, events: &mut Vec<anyhow::Result<StreamEvent>>) {
        for (index, _) in std::mem::take(&mut self.custom_open) {
            events.push(Ok(StreamEvent::ToolCallDelta {
                index,
                id: None,
                name: None,
                args_delta: freeform::stream_close().to_owned(),
            }));
        }
    }

    pub(crate) fn push_text(&mut self, text: &str) -> Vec<anyhow::Result<StreamEvent>> {
        let mut events: Vec<anyhow::Result<StreamEvent>> = Vec::new();
        for line in text.lines() {
            let Some(data) = line.strip_prefix("data:") else { continue };
            let data = data.trim();
            if data == "[DONE]" {
                self.close_custom(&mut events);
                events.push(Ok(StreamEvent::Done { finish_reason: None }));
                continue;
            }
            let Ok(v) = serde_json::from_str::<Value>(data) else {
                continue;
            };
            if let Some(err) = v.get("error").filter(|e| !e.is_null()) {
                let msg = err.to_string();
                let msg: String = msg.chars().take(512).collect();
                events.push(Err(anyhow::anyhow!("provider stream error: {msg}")));
                continue;
            }
            if let Some(usage) = v.get("usage").filter(|u| !u.is_null()) {
                events.push(Ok(StreamEvent::Usage(usage.clone())));
            }
            let Some(choices) = v.get("choices").and_then(|c| c.as_array()) else {
                continue;
            };
            for ch in choices {
                let delta = ch.get("delta");
                if let Some(t) = delta.and_then(|delta| delta.get("content")).and_then(|c| c.as_str()) {
                    if !t.is_empty() {
                        events.push(Ok(StreamEvent::TextDelta(t.into())));
                    }
                }
                for key in ["reasoning_content", "reasoning"] {
                    if let Some(t) = delta.and_then(|delta| delta.get(key)).and_then(|c| c.as_str()) {
                        if !t.is_empty() {
                            events.push(Ok(StreamEvent::ReasoningDelta(t.into())));
                        }
                    }
                }
                if let Some(tcs) = delta.and_then(|delta| delta.get("tool_calls")).and_then(|c| c.as_array()) {
                    for (i, tc) in tcs.iter().enumerate() {
                        let explicit_index = tc.get("index").and_then(Value::as_u64);
                        let wire_index = explicit_index.unwrap_or(i as u64) as usize;
                        let id = tc.get("id").and_then(Value::as_str).map(ToOwned::to_owned);
                        let idx = self.tool_indices.resolve(wire_index, explicit_index.is_some(), id.as_deref());
                        if let Some(custom) = tc.get("custom").filter(|custom| custom.is_object()) {
                            let name = custom.get("name").and_then(Value::as_str).map(ToOwned::to_owned);
                            let raw = custom.get("input").and_then(Value::as_str).unwrap_or("");
                            let (args_delta, open_field) = if let Some(field) = self.custom_open.get(&idx) {
                                (freeform::stream_escape(raw), field.clone())
                            } else {
                                let field = name
                                    .as_deref()
                                    .and_then(|name| self.custom_fields.get(name).cloned())
                                    .unwrap_or_else(|| "input".to_owned());
                                let mut opening = freeform::stream_open(&field);
                                opening.push_str(&freeform::stream_escape(raw));
                                self.custom_open.insert(idx, field.clone());
                                (opening, field)
                            };
                            let _ = open_field;
                            events.push(Ok(StreamEvent::ToolCallDelta {
                                index: idx,
                                id,
                                name,
                                args_delta,
                            }));
                            continue;
                        }
                        let fnpart = tc.get("function");
                        events.push(Ok(StreamEvent::ToolCallDelta {
                            index: idx,
                            id,
                            name: fnpart.and_then(|f| f.get("name")).and_then(|x| x.as_str()).map(ToOwned::to_owned),
                            args_delta: fnpart
                                .and_then(|f| f.get("arguments"))
                                .and_then(|x| x.as_str())
                                .unwrap_or("")
                                .to_owned(),
                        }));
                    }
                }
                if let Some(fr) = ch.get("finish_reason").and_then(|f| f.as_str()) {
                    self.close_custom(&mut events);
                    events.push(Ok(StreamEvent::Done {
                        finish_reason: Some(fr.into()),
                    }));
                }
            }
        }
        events
    }

    pub(crate) fn finish(&mut self) -> Vec<anyhow::Result<StreamEvent>> {
        let mut events = Vec::new();
        self.close_custom(&mut events);
        events
    }
}

/// Parse an OpenAI-style SSE byte stream into normalized StreamEvents.
/// Handles `data: {...}` lines, `[DONE]`, text/reasoning/tool_call deltas,
/// usage, and custom (freeform) tool-call fragments with default field name.
pub(crate) fn parse_sse_text(text: &str) -> Vec<anyhow::Result<StreamEvent>> {
    parse_sse_text_with_custom(text, HashMap::new())
}

pub(crate) fn parse_sse_text_with_custom(text: &str, custom_fields: HashMap<String, String>) -> Vec<anyhow::Result<StreamEvent>> {
    let mut parser = OpenAiChatSseParser::new(custom_fields);
    let mut events = parser.push_text(text);
    events.extend(parser.finish());
    events
}

fn sse_openai_stream_inner<S>(stream: S, custom_fields: HashMap<String, String>) -> crate::types::BoxStream
where
    S: futures_util::Stream<Item = Result<bytes::Bytes, reqwest::Error>> + Send + 'static,
{
    use futures_util::StreamExt;
    // Buffered unfold: holds partial line across chunk boundaries.
    let init = (
        stream.boxed(),
        Vec::new(),
        std::collections::VecDeque::new(),
        OpenAiChatSseParser::new(custom_fields),
    );
    Box::pin(futures_util::stream::unfold(
        init,
        |(mut stream, mut buf, mut pending, mut parser)| async move {
            loop {
                if let Some(ev) = pending.pop_front() {
                    return Some((ev, (stream, buf, pending, parser)));
                }
                match stream.next().await {
                    Some(Ok(chunk)) => {
                        if !push_sse_chunk(&mut buf, &chunk) {
                            return Some((Err(sse_line_overflow_error()), (stream, buf, pending, parser)));
                        }
                        // only process complete lines
                        let complete = take_complete_sse_lines(&mut buf);
                        if complete.is_empty() {
                            continue;
                        }
                        for ev in parser.push_text(&complete) {
                            pending.push_back(ev);
                        }
                    }
                    Some(Err(e)) => return Some((Err(e.into()), (stream, buf, pending, parser))),
                    None => {
                        if !buf.is_empty() {
                            let rest = take_sse_tail(&mut buf);
                            for ev in parser.push_text(&rest) {
                                pending.push_back(ev);
                            }
                        }
                        for ev in parser.finish() {
                            pending.push_back(ev);
                        }
                        if let Some(ev) = pending.pop_front() {
                            return Some((ev, (stream, buf, pending, parser)));
                        }
                        return None;
                    }
                }
            }
        },
    ))
}

pub fn sse_openai_stream<S>(stream: S) -> crate::types::BoxStream
where
    S: futures_util::Stream<Item = Result<bytes::Bytes, reqwest::Error>> + Send + 'static,
{
    sse_openai_stream_inner(stream, HashMap::new())
}

pub(crate) fn sse_openai_stream_with_custom<S>(stream: S, custom_fields: HashMap<String, String>) -> crate::types::BoxStream
where
    S: futures_util::Stream<Item = Result<bytes::Bytes, reqwest::Error>> + Send + 'static,
{
    sse_openai_stream_inner(stream, custom_fields)
}

impl Registry {
    /// Merge a merged-config value (`config::load(...).raw`): upsert its
    /// provider infos and append/replace its models (see
    /// `catalog::config_models`).
    pub fn models_snapshot(&self) -> Vec<ModelInfo> {
        self.models.read().map(|g| g.clone()).unwrap_or_default()
    }
    pub fn first_model(&self) -> Option<ModelInfo> {
        self.models.read().ok()?.first().cloned()
    }
    pub fn replace_models(&self, mut models: Vec<ModelInfo>) {
        crate::catalog::intern_models(&mut models);
        if let Ok(mut g) = self.models.write() {
            *g = models;
        }
    }
    /// Apply the active credential entries loaded from the DB (wire
    /// `{id, integrationID, label, active, value}` values) to provider auth.
    /// Replaces all previous overrides; call after startup and after every
    /// credential create/update/activate/delete. Integration mapping:
    /// `openrouter` -> OpenRouter (`Bearer`), `opencode` (or the
    /// `opencode-go` alias) -> OpenCode Go (`Bearer`), and for config
    /// providers their configured `integrationID` (or provider id when
    /// absent) -> that provider's `apiKey`.
    pub fn apply_active_credentials(&self, creds: &[Value]) {
        apply_active_credentials(creds);
    }

    pub fn merge_config(&mut self, cfg: &Value) {
        // Config-defined providers are catalogued below; qualifying
        // OpenAI-compatible entries also need a `Provider` impl or
        // `generate_text`/session dispatch answers "provider not
        // registered". Upsert by id so repeated merges are idempotent and a
        // later config can retarget a provider.
        for provider in config_provider::collect_config_providers(cfg) {
            let id = provider.id.clone();
            let provider: Arc<dyn Provider> = Arc::new(provider.with_registry_credentials());
            if let Some(existing) = self.providers.iter_mut().find(|existing| existing.id() == id) {
                *existing = provider;
            } else {
                self.providers.push(provider);
            }
        }
        for info in config_provider_infos(cfg) {
            if let Some(existing) = self.infos.iter_mut().find(|existing| existing.id == info.id) {
                *existing = info;
            } else {
                self.infos.push(info);
            }
        }
        let extra = crate::catalog::config_models(cfg);
        let cur = self.models_snapshot();
        let merged = crate::catalog::merge_models(cur, extra);
        self.replace_models(merged);
    }

    /// Models filtered by `types` (raw query values, normalized via
    /// [`normalize_model_types`]); no effective types means all models.
    /// Matching is case-insensitive against `ModelInfo::model_type`.
    #[must_use]
    pub fn filtered_models(&self, types: &[String]) -> Vec<ModelInfo> {
        let wanted = normalize_model_types(types);
        let Ok(models) = self.models.read() else {
            return Vec::new();
        };
        if wanted.is_empty() {
            return models.clone();
        }
        models
            .iter()
            .filter(|model| wanted.iter().any(|kind| model.model_type.eq_ignore_ascii_case(kind)))
            .cloned()
            .collect()
    }

    pub fn get(&self, provider_id: &str) -> Option<Arc<dyn Provider>> {
        self.providers.iter().find(|p| p.id() == provider_id).cloned()
    }
    pub fn model(&self, provider_id: &str, model_id: &str) -> Option<ModelInfo> {
        let models = self.models.read().ok()?;
        models
            .iter()
            .find(|m| m.provider_id == provider_id && (m.id == model_id || m.model_id == model_id))
            .cloned()
    }
}

/// Failure mode of [`generate_text`]. Field casing follows the wire
/// `providerID`/`modelID` names the HTTP layer maps them back to.
#[derive(Debug, Clone, PartialEq, Eq)]
#[allow(non_snake_case)]
pub enum GenerateError {
    /// No usable `provider/model` ref (empty, no `/`, or an empty side).
    NoModel,
    /// Ref parsed but no catalog model matches it on that provider.
    ModelNotFound { providerID: String, modelID: String },
    /// Provider call or stream failure.
    Provider { providerID: String, message: String },
}

impl std::fmt::Display for GenerateError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::NoModel => f.write_str("no model specified"),
            Self::ModelNotFound { providerID, modelID } => write!(f, "model not found: {providerID}/{modelID}"),
            Self::Provider { providerID, message } => write!(f, "provider {providerID} error: {message}"),
        }
    }
}

impl std::error::Error for GenerateError {}

/// Marker substring in the config-provider validation error emitted after
/// `Done` for a tool call whose assembled arguments are not valid JSON
/// (`config_provider::finish_tool_calls`). Consumers that must distinguish
/// that settle-don't-abort signal from transport errors match on this const
/// instead of duplicating the literal; the producer's message text is
/// unchanged.
pub(crate) const MALFORMED_ARGS_MARKER: &str = "arguments are not valid JSON";

/// One-shot text generation against `registry`: parse `model_ref`
/// (`provider/model`, split on the first `/` so model ids may contain
/// slashes, as OpenRouter ids do), resolve it, run `stream_chat` with an
/// optional system message plus the user `prompt`, and collect the reply.
///
/// Text deltas are concatenated; reasoning and tool-call deltas are
/// ignored; the last `Usage` event wins (`Value::Null` when the provider
/// reports none). The stream is drained to its end rather than stopping
/// at the first `Done`: OpenAI-compatible providers emit the finish
/// chunk before the final usage chunk. A stream-creation or stream-item
/// error becomes [`GenerateError::Provider`]; a catalog model whose
/// provider has no registered [`Provider`] impl does the same. One
/// exception: a trailing tool-argument validation error
/// ([`MALFORMED_ARGS_MARKER`]) arriving after `Done` is tolerated — tool
/// deltas are ignored here, so the already-collected text is returned
/// instead of being discarded. Without a preceding `Done` it propagates.
pub async fn generate_text(
    registry: &Registry,
    model_ref: &str,
    prompt: &str,
    system: Option<&str>,
) -> Result<(String, Value), GenerateError> {
    generate_text_traced(registry, model_ref, prompt, system, &[]).await
}

/// [`generate_text`] with inbound trace-context pairs (see
/// [`traceparent_headers`]) echoed on the outbound provider request
/// via `Provider::stream_chat`. HTTP handlers that received
/// `traceparent`/`tracestate` call this; all other semantics are
/// identical to [`generate_text`].
pub async fn generate_text_traced(
    registry: &Registry,
    model_ref: &str,
    prompt: &str,
    system: Option<&str>,
    trace_headers: &[(String, String)],
) -> Result<(String, Value), GenerateError> {
    let model_ref = model_ref.trim();
    let Some((provider_id, model_id)) = model_ref.split_once('/') else {
        return Err(GenerateError::NoModel);
    };
    let (provider_id, model_id) = (provider_id.trim(), model_id.trim());
    if provider_id.is_empty() || model_id.is_empty() {
        return Err(GenerateError::NoModel);
    }
    let Some(model) = registry.model(provider_id, model_id) else {
        return Err(GenerateError::ModelNotFound {
            providerID: provider_id.to_owned(),
            modelID: model_id.to_owned(),
        });
    };
    let provider_error = |message: String| GenerateError::Provider {
        providerID: provider_id.to_owned(),
        message,
    };
    let Some(provider) = registry.get(provider_id) else {
        return Err(provider_error(format!("provider not registered: {provider_id}")));
    };
    let mut messages = Vec::new();
    if let Some(system) = system.filter(|system| !system.is_empty()) {
        messages.push(ChatMessage::text("system", system.to_owned()));
    }
    messages.push(ChatMessage::text("user", prompt.to_owned()));
    let mut stream = provider
        .stream_chat_owned(&model, messages, &[], "generate", trace_headers)
        .await
        .map_err(|e| provider_error(e.to_string()))?;
    use futures_util::StreamExt;
    let mut text = String::new();
    let mut usage = Value::Null;
    let mut seen_done = false;
    while let Some(event) = stream.next().await {
        match event {
            Ok(StreamEvent::TextDelta(delta)) => text.push_str(&delta),
            Ok(StreamEvent::Usage(u)) => usage = u,
            Ok(StreamEvent::Done { .. }) => seen_done = true,
            Ok(_) => {}
            Err(e) => {
                let message = e.to_string();
                // Config providers emit argument-validation errors after
                // `Done` (see `finish_tool_calls`): tool calls are ignored
                // by this consumer, so a post-`Done` marker error must not
                // discard the collected text. Keep draining (a later
                // `Usage` may still follow); any other error, or a marker
                // error before `Done`, propagates as before.
                if !(seen_done && message.contains(MALFORMED_ARGS_MARKER)) {
                    return Err(provider_error(message));
                }
            }
        }
    }
    Ok((text, usage))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::types::{BoxStream, ToolDef};
    use serde_json::json;

    fn custom_cfg() -> Value {
        json!({
            "providers": {
                "custom": {
                    "name": "Configured Custom Provider",
                    "package": "@opencode/ai/providers/openai-compatible",
                    "settings": {"apiKey": "secret"},
                    "models": {"chat": {}, "pic": {"type": "image"}}
                }
            }
        })
    }

    #[test]
    fn apply_active_credentials_maps_entries_and_ignores_inactive() {
        let _guard = lock_credential_tests();
        let registry = Registry {
            providers: Vec::new(),
            infos: Vec::new(),
            models: RwLock::new(Vec::new()),
        };
        registry.apply_active_credentials(&[
            json!({
                "id": "cred_inactive",
                "integrationID": "openrouter",
                "label": "inactive",
                "active": false,
                "value": {"type": "key", "key": "inactive-key"}
            }),
            json!({
                "id": "cred_or",
                "integrationID": "openrouter",
                "label": "or",
                "active": true,
                "value": {"type": "key", "key": "sk-or"}
            }),
            json!({
                "id": "cred_oc",
                "integrationID": "opencode",
                "label": "oc",
                "active": true,
                "value": {"type": "oauth", "access": "oauth-access-token"}
            }),
            json!({
                "id": "cred_ext",
                "integrationID": "external-int",
                "label": "ext",
                "active": true,
                "value": {"type": "external", "methodID": "m"}
            }),
        ]);
        assert_eq!(integration_credential_key("openrouter").as_deref(), Some("sk-or"));
        assert_eq!(integration_credential_key("opencode").as_deref(), Some("oauth-access-token"));
        assert_eq!(integration_credential_key("external-int"), None);

        // Replacing the map clears integrations absent from the new list.
        set_active_credentials(
            &registry,
            &[json!({
                "id": "cred_go",
                "integrationID": "opencode-go",
                "label": "go",
                "active": true,
                "value": {"type": "key", "key": "go-alias-key"}
            })],
        );
        assert_eq!(integration_credential_key("openrouter"), None);
        assert_eq!(integration_credential_key("opencode"), None);
        assert_eq!(integration_credential_key("opencode-go").as_deref(), Some("go-alias-key"));

        // A selected non-key value removes any earlier secret for that
        // integration instead of leaking a stale key.
        registry.apply_active_credentials(&[
            json!({
                "id": "cred_a",
                "integrationID": "openrouter",
                "active": true,
                "value": {"type": "key", "key": "key-a"}
            }),
            json!({
                "id": "cred_b",
                "integrationID": "openrouter",
                "active": true,
                "value": {"type": "external", "methodID": "m"}
            }),
        ]);
        assert_eq!(integration_credential_key("openrouter"), None);
        clear_active_credentials();
        assert_eq!(integration_credential_key("opencode-go"), None);
    }

    #[test]
    fn config_provider_infos_parses_custom_and_falls_back_to_id() {
        let infos = config_provider_infos(&custom_cfg());
        assert_eq!(infos.len(), 1);
        assert_eq!(infos[0].id, "custom");
        assert_eq!(infos[0].name, "Configured Custom Provider");
        assert_eq!(infos[0].package.as_deref(), Some("@opencode/ai/providers/openai-compatible"));
        assert_eq!(infos[0].settings, json!({"apiKey": "secret", "provider": "custom"}));

        let bare = config_provider_infos(&json!({"providers": {"bare": {}}}));
        assert_eq!(bare.len(), 1);
        assert_eq!(bare[0].name, "bare");
        assert_eq!(bare[0].settings, json!({}));

        assert!(config_provider_infos(&Value::Null).is_empty());
        assert!(config_provider_infos(&json!({"providers": {"bad": 42}})).is_empty());
    }

    #[test]
    fn merge_config_appends_custom_model_and_provider_idempotently() {
        let mut registry = build_registry();
        let base_models = registry.models_snapshot().len();
        let base_infos = registry.infos.len();
        registry.merge_config(&custom_cfg());
        assert_eq!(registry.models_snapshot().len(), base_models + 2);
        assert_eq!(registry.infos.len(), base_infos + 1);
        let chat = registry.model("custom", "chat").expect("custom chat model");
        assert_eq!(chat.model_type, "chat");
        assert!(registry.infos.iter().any(|info| info.id == "custom"));

        registry.merge_config(&custom_cfg());
        assert_eq!(registry.models_snapshot().len(), base_models + 2);
        assert_eq!(registry.infos.len(), base_infos + 1);
    }

    #[test]
    fn filtered_models_by_type_and_normalize_types() {
        assert_eq!(
            normalize_model_types(&["image, chat".into(), "IMAGE".into(), " ".into()]),
            vec!["image".to_string(), "chat".to_string()]
        );
        let registry = build_registry_with_config(&custom_cfg());
        let images = registry.filtered_models(&["image".into()]);
        assert!(images.iter().all(|model| model.model_type == "image"));
        assert!(images.iter().any(|model| model.provider_id == "custom" && model.id == "pic"));

        let both = registry.filtered_models(&["IMAGE".into(), "chat".into()]);
        assert!(both.iter().any(|model| model.provider_id == "custom" && model.id == "chat"));
        assert!(!both.iter().any(|model| model.model_type == "embedding"));

        assert_eq!(registry.filtered_models(&[]).len(), registry.models_snapshot().len());
        assert_eq!(registry.filtered_models(&[" ".into()]).len(), registry.models_snapshot().len());
    }

    /// Production shape of `GET /v1/usage` (bearer Go key): wrappers
    /// report `percent` used, `status` ok/rate-limited and an ISO-8601
    /// `resetsAt` per window.
    fn go_usage_fixture() -> Value {
        json!({
            "usage": {
                "rolling": {"status": "ok", "percent": 42, "resetsAt": "2026-09-02T15:00:00Z"},
                "weekly": {"status": "ok", "percent": 61, "resetsAt": "2026-09-07T00:00:00Z"},
                "monthly": {"status": "rate-limited", "percent": 100, "resetsAt": "2026-09-30T00:00:00Z"}
            }
        })
    }

    #[test]
    fn usage_limits_from_go_maps_go_windows_to_meters() {
        // 2026-09-02T15:00:00Z / 09-07 / 09-30 as epoch ms.
        assert_eq!(
            usage_limits_from_go(&go_usage_fixture()),
            json!({
                "workspace": {"id": "", "usageURL": ""},
                "go": {
                    "rolling": {"percent": 42, "limited": false, "resetsAt": 1_788_361_200_000_i64},
                    "weekly": {"percent": 61, "limited": false, "resetsAt": 1_788_739_200_000_i64},
                    "monthly": {"percent": 100, "limited": true, "resetsAt": 1_790_726_400_000_i64}
                },
                "budgets": []
            })
        );
    }

    #[test]
    fn empty_usage_limits_is_minimal_valid_info() {
        assert_eq!(
            empty_usage_limits(),
            json!({"workspace": {"id": "", "usageURL": ""}, "budgets": []})
        );
        for malformed in [Value::Null, json!([]), json!({}), json!({"usage": null}), json!({"usage": "x"})] {
            assert_eq!(usage_limits_from_go(&malformed), empty_usage_limits(), "input: {malformed}");
        }
    }

    #[test]
    fn usage_limits_from_go_fills_missing_windows_and_numeric_resets() {
        let limits = usage_limits_from_go(&json!({
            "usage": {
                "rolling": {"percent": 9.5, "resetsAt": 1_788_361_200_000_i64},
                "weekly": {"status": "ok", "percent": 12, "resetsAt": "2026-09-02T17:00:00.810+02:00"}
                // monthly absent
            }
        }));
        assert_eq!(
            limits["go"]["rolling"],
            json!({"percent": 9.5, "limited": false, "resetsAt": 1_788_361_200_000_i64})
        );
        // 17:00+02:00 == 15:00Z, plus 810ms fraction.
        assert_eq!(
            limits["go"]["weekly"],
            json!({"percent": 12, "limited": false, "resetsAt": 1_788_361_200_810_i64})
        );
        assert_eq!(limits["go"]["monthly"], json!({"percent": 0, "limited": false, "resetsAt": 0}));

        // Epoch-seconds resetsAt scales to ms; percent 100 with no
        // status/bool means limited.
        let limits = usage_limits_from_go(&json!({"usage": {"monthly": {"percent": 100, "resetsAt": 1_790_726_400}}}));
        assert_eq!(
            limits["go"]["monthly"],
            json!({"percent": 100, "limited": true, "resetsAt": 1_790_726_400_000_i64})
        );
    }

    #[test]
    fn usage_limits_from_go_clamps_and_tolerates_odd_fields() {
        let limits = usage_limits_from_go(&json!({
            "workspace": {"id": "wrk_1", "name": "Team", "usageURL": "https://example.test/usage", "extra": 1},
            "rolling": {"percent": "120", "resetsAt": "not-a-date"},
            "weekly": {"percent": -5, "resetsAt": null},
            "monthly": {"status": "rate-limited", "limited": false, "percent": 50}
        }));
        assert_eq!(
            limits["workspace"],
            json!({"id": "wrk_1", "name": "Team", "usageURL": "https://example.test/usage"})
        );
        assert_eq!(limits["go"]["rolling"], json!({"percent": 100, "limited": true, "resetsAt": 0}));
        assert_eq!(limits["go"]["weekly"], json!({"percent": 0, "limited": false, "resetsAt": 0}));
        // Explicit `limited` wins over `status`.
        assert_eq!(limits["go"]["monthly"], json!({"percent": 50, "limited": false, "resetsAt": 0}));
        assert_eq!(limits["budgets"], json!([]));
    }

    /// Canned-stream provider for `generate_text` tests: no network, no
    /// credentials. Records the `(role, text)` of every message it is
    /// handed so tests can pin system/user assembly.
    struct FakeProvider {
        events: Vec<StreamEvent>,
        stream_err: bool,
        trailing_err: Option<String>,
        seen: Arc<std::sync::Mutex<Vec<(String, String)>>>,
        seen_trace: Arc<std::sync::Mutex<Vec<(String, String)>>>,
    }

    impl Provider for FakeProvider {
        fn id(&self) -> &str {
            "fake"
        }

        fn stream_chat<'a>(
            &'a self,
            _model: &'a ModelInfo,
            messages: &'a [ChatMessage],
            _tools: &'a [ToolDef],
            _session_id: &'a str,
            trace_headers: &'a [(String, String)],
        ) -> std::pin::Pin<Box<dyn std::future::Future<Output = anyhow::Result<BoxStream>> + Send + 'a>> {
            if let Ok(mut seen_trace) = self.seen_trace.lock() {
                seen_trace.extend(trace_headers.iter().cloned());
            }
            if let Ok(mut seen) = self.seen.lock() {
                for message in messages {
                    seen.push((
                        message.role.clone(),
                        message.content.as_ref().and_then(Value::as_str).unwrap_or_default().to_owned(),
                    ));
                }
            }
            let mut items: Vec<anyhow::Result<StreamEvent>> = if self.stream_err {
                vec![Err(anyhow::anyhow!("boom"))]
            } else {
                self.events.iter().cloned().map(Ok).collect()
            };
            if let Some(message) = &self.trailing_err {
                items.push(Err(anyhow::anyhow!(message.clone())));
            }
            Box::pin(async move {
                use futures_util::StreamExt as _;
                Ok(futures_util::stream::iter(items).boxed())
            })
        }
    }

    fn fake_model() -> ModelInfo {
        ModelInfo {
            id: "anthropic/claude-test".into(),
            model_id: "anthropic/claude-test".into(),
            provider_id: "fake".into(),
            model_type: "chat".into(),
            family: None,
            name: "Fake Claude".into(),
            package: None,
            settings: json!({}).into(),
            headers: BTreeMap::new().into(),
            capabilities: json!({}).into(),
            variants: Arc::from([]),
            cost: None,
            limit: None,
            enabled: true,
            status: None,
        }
    }

    fn fake_registry(
        events: Vec<StreamEvent>,
        stream_err: bool,
    ) -> (
        Registry,
        Arc<std::sync::Mutex<Vec<(String, String)>>>,
        Arc<std::sync::Mutex<Vec<(String, String)>>>,
    ) {
        fake_registry_inner(events, stream_err, None)
    }

    fn fake_registry_with_trailing_err(events: Vec<StreamEvent>, trailing_err: &str) -> Registry {
        fake_registry_inner(events, false, Some(trailing_err.to_owned())).0
    }

    fn fake_registry_inner(
        events: Vec<StreamEvent>,
        stream_err: bool,
        trailing_err: Option<String>,
    ) -> (
        Registry,
        Arc<std::sync::Mutex<Vec<(String, String)>>>,
        Arc<std::sync::Mutex<Vec<(String, String)>>>,
    ) {
        let seen = Arc::new(std::sync::Mutex::new(Vec::new()));
        let seen_trace = Arc::new(std::sync::Mutex::new(Vec::new()));
        let provider = FakeProvider {
            events,
            stream_err,
            trailing_err,
            seen: Arc::clone(&seen),
            seen_trace: Arc::clone(&seen_trace),
        };
        let registry = Registry {
            providers: vec![Arc::new(provider)],
            infos: vec![],
            models: std::sync::RwLock::new(vec![fake_model()]),
        };
        (registry, seen, seen_trace)
    }

    #[tokio::test]
    async fn generate_text_concatenates_text_deltas_and_returns_last_usage() {
        // `Done` precedes `Usage` here on purpose: real
        // OpenAI-compatible streams send the finish chunk before the
        // final usage chunk, and `generate_text` drains to stream end.
        let (registry, seen, seen_trace) = fake_registry(
            vec![
                StreamEvent::TextDelta("Hel".into()),
                StreamEvent::ReasoningDelta("secret reasoning".into()),
                StreamEvent::TextDelta("lo".into()),
                StreamEvent::Done {
                    finish_reason: Some("stop".into()),
                },
                StreamEvent::Usage(json!({"promptTokens": 3, "completionTokens": 2})),
            ],
            false,
        );

        let (text, usage) = generate_text(&registry, "fake/anthropic/claude-test", "Say hi", Some("Be terse"))
            .await
            .expect("generate_text succeeds");

        assert_eq!(text, "Hello");
        assert_eq!(usage, json!({"promptTokens": 3, "completionTokens": 2}));
        let seen = seen.lock().expect("seen lock");
        assert_eq!(
            *seen,
            vec![
                ("system".to_string(), "Be terse".to_string()),
                ("user".to_string(), "Say hi".to_string()),
            ]
        );
        // Plain `generate_text` sends no trace context.
        assert!(seen_trace.lock().expect("trace lock").is_empty());
    }

    #[tokio::test]
    async fn generate_text_unknown_model_is_model_not_found() {
        let (registry, _, _) = fake_registry(vec![], false);

        // Remainder after the first `/` is the model id, slashes included.
        assert_eq!(
            generate_text(&registry, "fake/anthropic/unknown", "hi", None).await,
            Err(GenerateError::ModelNotFound {
                providerID: "fake".into(),
                modelID: "anthropic/unknown".into(),
            })
        );
        assert_eq!(
            generate_text(&registry, "nope/anthropic/claude-test", "hi", None).await,
            Err(GenerateError::ModelNotFound {
                providerID: "nope".into(),
                modelID: "anthropic/claude-test".into(),
            })
        );
    }

    #[tokio::test]
    async fn generate_text_empty_ref_is_no_model() {
        let (registry, _, _) = fake_registry(vec![], false);
        for model_ref in ["", "   ", "noslash", "fake/", "/anthropic/claude-test"] {
            assert_eq!(
                generate_text(&registry, model_ref, "hi", None).await,
                Err(GenerateError::NoModel),
                "ref {model_ref:?}"
            );
        }
    }

    #[tokio::test]
    async fn generate_text_stream_error_is_provider_error() {
        let (registry, _, _) = fake_registry(vec![], true);
        let err = generate_text(&registry, "fake/anthropic/claude-test", "hi", None)
            .await
            .expect_err("stream error surfaces");
        assert_eq!(
            err,
            GenerateError::Provider {
                providerID: "fake".into(),
                message: "boom".into(),
            }
        );
    }

    #[tokio::test]
    async fn generate_text_tolerates_malformed_args_error_after_done() {
        // Config providers emit the raw tool call, then `Done`, then the
        // argument-validation `Err`. Tool deltas are ignored here, so the
        // collected text (and the pre-`Done` usage) survives the `Err`.
        let marker = format!("config provider tool call 0 {MALFORMED_ARGS_MARKER}: expected value: {{\"q\":oops}}");
        let registry = fake_registry_with_trailing_err(
            vec![
                StreamEvent::TextDelta("Hel".into()),
                StreamEvent::ToolCallDelta {
                    index: 0,
                    id: Some("call_1".into()),
                    name: Some("write".into()),
                    args_delta: "{\"q\":oops}".into(),
                },
                StreamEvent::Done {
                    finish_reason: Some("tool_calls".into()),
                },
                StreamEvent::Usage(json!({"promptTokens": 3, "completionTokens": 2})),
            ],
            &marker,
        );
        let (text, usage) = generate_text(&registry, "fake/anthropic/claude-test", "hi", None)
            .await
            .expect("post-Done validation error is tolerated");
        assert_eq!(text, "Hel");
        assert_eq!(usage, json!({"promptTokens": 3, "completionTokens": 2}));
    }

    #[tokio::test]
    async fn generate_text_malformed_args_error_without_done_propagates() {
        let marker = format!("config provider tool call 0 {MALFORMED_ARGS_MARKER}: expected value");
        let registry = fake_registry_with_trailing_err(vec![StreamEvent::TextDelta("Hel".into())], &marker);
        let err = generate_text(&registry, "fake/anthropic/claude-test", "hi", None)
            .await
            .expect_err("marker error without Done surfaces");
        assert_eq!(
            err,
            GenerateError::Provider {
                providerID: "fake".into(),
                message: marker,
            }
        );
    }

    #[tokio::test]
    async fn generate_text_other_error_after_done_propagates() {
        let registry = fake_registry_with_trailing_err(
            vec![
                StreamEvent::TextDelta("Hel".into()),
                StreamEvent::Done {
                    finish_reason: Some("stop".into()),
                },
            ],
            "boom",
        );
        let err = generate_text(&registry, "fake/anthropic/claude-test", "hi", None)
            .await
            .expect_err("non-marker error after Done surfaces");
        assert_eq!(
            err,
            GenerateError::Provider {
                providerID: "fake".into(),
                message: "boom".into(),
            }
        );
    }

    #[tokio::test]
    async fn generate_text_traced_forwards_trace_headers() {
        let (registry, _seen, seen_trace) = fake_registry(vec![StreamEvent::TextDelta("ok".into())], false);
        let trace = vec![
            (
                "traceparent".to_string(),
                "00-11111111111111111111111111111111-2222222222222222-01".to_string(),
            ),
            ("tracestate".to_string(), "vendor=value".to_string()),
        ];

        let (text, _usage) = generate_text_traced(&registry, "fake/anthropic/claude-test", "hi", None, &trace)
            .await
            .expect("generate_text_traced succeeds");

        assert_eq!(text, "ok");
        assert_eq!(*seen_trace.lock().expect("trace lock"), trace);
    }
}

// --- OpenRouter live model list (`GET /v1/models`) ---
//
// Mapping decisions (mirroring the curated openrouter entries in
// `catalog::fallback_models` / `parse_models_dev`, so live and
// models.dev models are interchangeable):
//
// - Provider-wide constants on every model: `provider_id` "openrouter",
//   `package` `@opencode/ai/providers/openrouter`, `settings`
//   `{"baseURL": "https://openrouter.ai/api/v1"}`, and the
//   `HTTP-Referer` / `X-Title` headers. `model_type` is always "chat"
//   (every live entry generates text); `family` is `None` (the id's
//   vendor prefix is not a family) and `variants` is empty (no effort
//   values are invented).
// - `id`/`model_id` come from `id` (entries without a non-empty string
//   id are skipped); `name` falls back to the id. `data` order is
//   preserved; a bare top-level array is also accepted.
// - `pricing.prompt`/`pricing.completion` are per-token prices
//   (decimal strings in the live payload; JSON numbers tolerated).
//   Converted to the catalog's per-million convention (`input`/
//   `output`) by multiplying by 1e6 and rounding to 6 decimal places
//   (hides binary-float artifacts: 0.0000004/token -> 0.4, not
//   0.39999999999999997). A side that is missing, unparseable, or
//   negative is omitted; no parseable side means `cost: None`. Other
//   pricing keys (cache reads/writes, request, web search, overrides)
//   are ignored.
// - `limit` is `{"context": context_length}` only — no `output` limit
//   is invented from `top_provider`. Missing/invalid `context_length`
//   (number or numeric string) means `limit: None`.
// - `capabilities.tools` is always present and means exactly
//   "`supported_parameters` contains \"tools\"" (false when the field
//   is absent or not an array). `capabilities.input`/`output` split
//   `architecture.modality` on `->` then `+` (falling back to the
//   `input_modalities`/`output_modalities` arrays) and are omitted
//   when not derivable. No `temperature`/`reasoning` capabilities are
//   synthesized: presence in `supported_parameters` is not a reliable
//   boolean for those on the live payload.

#[allow(dead_code)]
const OPENROUTER_PACKAGE: &str = "@opencode/ai/providers/openrouter";
#[allow(dead_code)]
const OPENROUTER_BASE_URL: &str = "https://openrouter.ai/api/v1";

/// Per-token price -> per-million price as `f64`, rounded to 6 decimal
/// places. Rejects missing, unparseable, non-finite, and negative input.
#[allow(dead_code)]
fn openrouter_per_million(raw: Option<&Value>) -> Option<f64> {
    let per_token = match raw? {
        Value::Number(number) => number.as_f64()?,
        Value::String(text) => text.trim().parse().ok()?,
        _ => return None,
    };
    if !per_token.is_finite() || per_token < 0.0 {
        return None;
    }
    let rounded = (per_token * 1_000_000.0 * 1_000_000.0).round() / 1_000_000.0;
    Some(if rounded == 0.0 { 0.0 } else { rounded })
}

#[allow(dead_code)]
fn openrouter_cost(raw: &Value) -> Option<Value> {
    let pricing = raw.get("pricing")?;
    let mut cost = serde_json::Map::new();
    if let Some(input) = openrouter_per_million(pricing.get("prompt")) {
        cost.insert("input".into(), serde_json::json!(input));
    }
    if let Some(output) = openrouter_per_million(pricing.get("completion")) {
        cost.insert("output".into(), serde_json::json!(output));
    }
    if cost.is_empty() { None } else { Some(Value::Object(cost)) }
}

#[allow(dead_code)]
fn f64_to_u64(value: f64) -> Option<u64> {
    if value.is_finite() && value >= 0.0 && value.fract() == 0.0 && value <= u64::MAX as f64 {
        Some(value as u64)
    } else {
        None
    }
}

/// `context_length` as a non-negative integer (JSON number or numeric
/// string).
#[allow(dead_code)]
fn openrouter_context_length(raw: Option<&Value>) -> Option<u64> {
    match raw? {
        Value::Number(number) => number.as_u64().or_else(|| number.as_f64().and_then(f64_to_u64)),
        Value::String(text) => {
            let text = text.trim();
            text.parse::<u64>().ok().or_else(|| text.parse::<f64>().ok().and_then(f64_to_u64))
        }
        _ => None,
    }
}

/// Deduplicated, lowercased, non-empty string list from a modality
/// side (`"text+image"`) or a string array value.
#[allow(dead_code)]
fn modality_side_values(values: impl Iterator<Item = String>) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    for value in values {
        let value = value.trim().to_ascii_lowercase();
        if !value.is_empty() && !out.contains(&value) {
            out.push(value);
        }
    }
    out
}

#[allow(dead_code)]
fn string_array_values(value: Option<&Value>) -> Vec<String> {
    let items = value.and_then(Value::as_array);
    items.map_or_else(Vec::new, |items| {
        modality_side_values(items.iter().filter_map(|item| item.as_str().map(ToOwned::to_owned)))
    })
}

/// `(input, output)` modalities from `architecture.modality`
/// (`"text+image->text"`), falling back per side to
/// `architecture.input_modalities` / `output_modalities`.
#[allow(dead_code)]
fn openrouter_modalities(raw: &Value) -> (Option<Vec<String>>, Option<Vec<String>>) {
    let architecture = raw.get("architecture");
    let mut input = None;
    let mut output = None;
    if let Some(modality) = architecture.and_then(|arch| arch.get("modality")).and_then(Value::as_str) {
        if let Some((input_side, output_side)) = modality.split_once("->") {
            let input_values = modality_side_values(input_side.split('+').map(ToOwned::to_owned));
            if !input_values.is_empty() {
                input = Some(input_values);
            }
            let output_values = modality_side_values(output_side.split('+').map(ToOwned::to_owned));
            if !output_values.is_empty() {
                output = Some(output_values);
            }
        }
    }
    if input.is_none() {
        let values = string_array_values(architecture.and_then(|arch| arch.get("input_modalities")));
        if !values.is_empty() {
            input = Some(values);
        }
    }
    if output.is_none() {
        let values = string_array_values(architecture.and_then(|arch| arch.get("output_modalities")));
        if !values.is_empty() {
            output = Some(values);
        }
    }
    (input, output)
}

#[allow(dead_code)]
fn openrouter_capabilities(raw: &Value) -> Value {
    let tools = raw
        .get("supported_parameters")
        .and_then(Value::as_array)
        .is_some_and(|params| params.iter().any(|param| param.as_str() == Some("tools")));
    let mut capabilities = serde_json::Map::new();
    capabilities.insert("tools".into(), serde_json::json!(tools));
    let (input, output) = openrouter_modalities(raw);
    if let Some(input) = input {
        capabilities.insert("input".into(), serde_json::json!(input));
    }
    if let Some(output) = output {
        capabilities.insert("output".into(), serde_json::json!(output));
    }
    Value::Object(capabilities)
}

/// Parse an OpenRouter `GET /v1/models` response (`{"data": [...]}`,
/// a bare array is also accepted) into catalog [`ModelInfo`]s. Pure:
/// malformed entries are skipped, missing fields become `None` /
/// fallbacks per the mapping notes above; this never panics.
#[must_use]
#[allow(dead_code)]
pub fn parse_openrouter_models(v: &Value) -> Vec<ModelInfo> {
    let entries: &[Value] = if let Some(data) = v.get("data").and_then(Value::as_array) {
        data.as_slice()
    } else if let Value::Array(items) = v {
        items.as_slice()
    } else {
        return Vec::new();
    };
    let mut models = Vec::new();
    for raw in entries {
        if !raw.is_object() {
            continue;
        }
        let Some(id) = raw
            .get("id")
            .and_then(Value::as_str)
            .filter(|id| !id.is_empty())
            .map(ToOwned::to_owned)
        else {
            continue;
        };
        let name = raw
            .get("name")
            .and_then(Value::as_str)
            .filter(|name| !name.is_empty())
            .map_or_else(|| id.clone(), ToOwned::to_owned);
        models.push(ModelInfo {
            id: id.clone(),
            model_id: id,
            provider_id: "openrouter".into(),
            model_type: "chat".into(),
            family: None,
            name,
            package: Some(OPENROUTER_PACKAGE.into()),
            settings: serde_json::json!({"baseURL": OPENROUTER_BASE_URL}).into(),
            headers: BTreeMap::from([
                ("HTTP-Referer".into(), "https://opencode.ai/".into()),
                ("X-Title".into(), "opencode".into()),
            ])
            .into(),
            capabilities: openrouter_capabilities(raw).into(),
            variants: Arc::from([]),
            cost: openrouter_cost(raw).map(Arc::from),
            limit: openrouter_context_length(raw.get("context_length")).map(|context| Arc::from(serde_json::json!({"context": context}))),
            enabled: true,
            status: Some("active".into()),
        });
    }
    crate::catalog::intern_models(&mut models);
    models
}

/// Fetch `GET {base}/models` from OpenRouter (a `base` already ending
/// in `/models` is used as-is; an empty `base` falls back to
/// `https://openrouter.ai/api/v1`) and parse it with
/// [`parse_openrouter_models`]. Sends the `HTTP-Referer`/`X-Title`
/// headers the chat provider uses, plus a bearer `Authorization` only
/// when `key` is a non-blank `Some` — the model list is public, so a
/// missing key is not an error here (unlike chat completions). The
/// `base` only selects the request URL: returned models always carry
/// the canonical baseURL from [`parse_openrouter_models`].
#[allow(dead_code)]
pub async fn fetch_openrouter_models_live(client: &reqwest::Client, base: &str, key: Option<&str>) -> anyhow::Result<Vec<ModelInfo>> {
    use anyhow::Context as _;

    let trimmed = base.trim().trim_end_matches('/');
    let base = if trimmed.is_empty() { OPENROUTER_BASE_URL } else { trimmed };
    let url = if base.ends_with("/models") {
        base.to_owned()
    } else {
        format!("{base}/models")
    };
    let mut request = client
        .get(&url)
        .header("HTTP-Referer", "https://opencode.ai/")
        .header("X-Title", "opencode");
    if let Some(key) = key.map(|key| key.trim()).filter(|key| !key.is_empty()) {
        request = request.bearer_auth(key);
    }
    let response = request
        .send()
        .await
        .with_context(|| format!("fetch openrouter models from {url}"))?;
    if !response.status().is_success() {
        let status = response.status();
        let text = match response.text().await {
            Ok(text) => text,
            Err(error) => format!("<failed to read openrouter models error body: {error}>"),
        };
        let text: String = text.chars().take(512).collect();
        anyhow::bail!("openrouter models {status}: {text}");
    }
    let value = response
        .json::<Value>()
        .await
        .with_context(|| format!("parse openrouter models response from {url}"))?;
    Ok(parse_openrouter_models(&value))
}

#[cfg(test)]
mod openrouter_models_tests {
    use super::*;
    use serde_json::json;

    /// Two-model OpenRouter `GET /v1/models` fixture: one fully
    /// populated, one with every optional field missing.
    fn openrouter_fixture() -> Value {
        json!({
            "data": [
                {
                    "id": "anthropic/claude-test",
                    "name": "Claude Test",
                    "context_length": 200000,
                    "pricing": {"prompt": "0.000003", "completion": "0.000015", "web_search": "0.01"},
                    "architecture": {"modality": "text+image->text"},
                    "supported_parameters": ["temperature", "tools", "tool_choice"]
                },
                {"id": "vendor/minimal-model"}
            ]
        })
    }

    #[test]
    fn parse_openrouter_models_maps_full_and_minimal_models() {
        let models = parse_openrouter_models(&openrouter_fixture());
        assert_eq!(models.len(), 2);

        let full = &models[0];
        assert_eq!(full.id, "anthropic/claude-test");
        assert_eq!(full.model_id, "anthropic/claude-test");
        assert_eq!(full.provider_id, "openrouter");
        assert_eq!(full.model_type, "chat");
        assert_eq!(full.family, None);
        assert_eq!(full.name, "Claude Test");
        assert_eq!(full.package.as_deref(), Some("@opencode/ai/providers/openrouter"));
        assert_eq!(*full.settings, json!({"baseURL": "https://openrouter.ai/api/v1"}));
        assert_eq!(full.headers.get("HTTP-Referer").map(String::as_str), Some("https://opencode.ai/"));
        assert_eq!(full.headers.get("X-Title").map(String::as_str), Some("opencode"));
        // Per-token strings -> per-million f64: 0.000003 * 1e6, 0.000015 * 1e6.
        assert_eq!(full.cost, Some(json!({"input": 3.0, "output": 15.0}).into()));
        assert_eq!(full.limit, Some(json!({"context": 200000}).into()));
        assert_eq!(
            *full.capabilities,
            json!({"tools": true, "input": ["text", "image"], "output": ["text"]})
        );
        assert!(full.variants.is_empty());
        assert!(full.enabled);
        assert_eq!(full.status.as_deref(), Some("active"));

        // Missing name/context/pricing/architecture/supported_parameters
        // are tolerated: name falls back to the id, cost/limit are None,
        // and tools is explicitly false.
        let minimal = &models[1];
        assert_eq!(minimal.id, "vendor/minimal-model");
        assert_eq!(minimal.provider_id, "openrouter");
        assert_eq!(minimal.name, "vendor/minimal-model");
        assert_eq!(minimal.package.as_deref(), Some("@opencode/ai/providers/openrouter"));
        assert_eq!(*minimal.settings, json!({"baseURL": "https://openrouter.ai/api/v1"}));
        assert_eq!(minimal.cost, None);
        assert_eq!(minimal.limit, None);
        assert_eq!(*minimal.capabilities, json!({"tools": false}));
        assert!(minimal.enabled);
        assert_eq!(minimal.status.as_deref(), Some("active"));
    }

    #[test]
    fn parse_openrouter_models_partial_pricing_and_numeric_forms() {
        let models = parse_openrouter_models(&json!({
            "data": [
                {
                    "id": "vendor/cache-priced",
                    "context_length": "128000",
                    "pricing": {"prompt": "0.0000004"},
                    "architecture": {"input_modalities": ["text", "audio"], "output_modalities": ["text"]},
                    "supported_parameters": ["temperature"]
                },
                {
                    "id": "vendor/numeric",
                    "pricing": {"prompt": 0.000002, "completion": 0.000008}
                }
            ]
        }));
        assert_eq!(models.len(), 2);

        // Only the prompt side parses: cost carries just `input`, the
        // 0.4/product float artifact is rounded away, a numeric-string
        // context_length is accepted, and modalities fall back to the
        // array fields. No "tools" parameter means tools: false.
        let cache_priced = &models[0];
        assert_eq!(cache_priced.cost, Some(json!({"input": 0.4}).into()));
        assert_eq!(cache_priced.limit, Some(json!({"context": 128000}).into()));
        assert_eq!(
            *cache_priced.capabilities,
            json!({"tools": false, "input": ["text", "audio"], "output": ["text"]})
        );

        // JSON-number prices (not just decimal strings) convert the same way.
        assert_eq!(models[1].cost, Some(json!({"input": 2.0, "output": 8.0}).into()));
    }

    #[test]
    fn parse_openrouter_models_tolerates_missing_and_malformed() {
        for malformed in [
            Value::Null,
            json!(42),
            json!("nope"),
            json!({}),
            json!({"data": {}}),
            json!({"data": "nope"}),
            json!({"data": []}),
        ] {
            assert!(parse_openrouter_models(&malformed).is_empty(), "input: {malformed}");
        }

        // Non-object entries and entries without a usable id are
        // skipped; bad pricing sides and a non-array
        // supported_parameters degrade to None/false, never a panic.
        let models = parse_openrouter_models(&json!({
            "data": [
                null,
                42,
                {"name": "No id"},
                {"id": ""},
                {
                    "id": "vendor/ok",
                    "pricing": {"prompt": "bogus", "completion": -1},
                    "supported_parameters": "tools"
                }
            ]
        }));
        assert_eq!(models.len(), 1);
        let ok = &models[0];
        assert_eq!(ok.id, "vendor/ok");
        assert_eq!(ok.cost, None);
        assert_eq!(ok.limit, None);
        assert_eq!(*ok.capabilities, json!({"tools": false}));

        // A bare top-level array (no `data` envelope) is also accepted.
        let bare = parse_openrouter_models(&json!([{"id": "a/b", "name": "Bare"}]));
        assert_eq!(bare.len(), 1);
        assert_eq!(bare[0].name, "Bare");
    }
}

// --- Live model list merge (OpenRouter + OpenCode Go) ---
//
// [`parse_go_models`] is the minimal analogue of
// [`parse_openrouter_models`] for the Go `GET /v1/models` payload
// (`{"data": [{"id": ..., "name": ..., ...}]}` returned by
// `go::GoProvider::fetch_models`): only `id`/`name` are read, every
// other field is ignored. Provider-wide constants mirror the catalog's
// Go entries (`catalog::fallback_models` / `parse_models_dev`, package
// `@opencode/ai/providers/openai/responses`, baseURL
// `https://opencode.ai/inference/go/openai/v1`) so live and curated Go
// models are interchangeable. No capabilities/cost/limit/variants are
// invented or carried over: `capabilities` is `{}`, `cost`/`limit` are
// `None`, `family` is `None`, `variants` is empty.

#[allow(dead_code)]
const GO_PACKAGE: &str = "@opencode/ai/providers/openai/responses";
#[allow(dead_code)]
const GO_BASE_URL: &str = "https://opencode.ai/inference/go/openai/v1";

/// Parse a Go `GET /v1/models` response (`{"data": [...]}`) into catalog
/// [`ModelInfo`]s; a bare top-level array is also accepted. Pure:
/// malformed entries are skipped and missing fields become `None` /
/// fallbacks per the mapping notes above; this never panics.
#[must_use]
#[allow(dead_code)]
pub fn parse_go_models(v: &Value) -> Vec<ModelInfo> {
    let entries: &[Value] = if let Some(data) = v.get("data").and_then(Value::as_array) {
        data.as_slice()
    } else if let Value::Array(items) = v {
        items.as_slice()
    } else {
        return Vec::new();
    };
    let mut models = Vec::new();
    for raw in entries {
        if !raw.is_object() {
            continue;
        }
        let Some(id) = raw
            .get("id")
            .and_then(Value::as_str)
            .filter(|id| !id.is_empty())
            .map(ToOwned::to_owned)
        else {
            continue;
        };
        let name = raw
            .get("name")
            .and_then(Value::as_str)
            .filter(|name| !name.is_empty())
            .map_or_else(|| id.clone(), ToOwned::to_owned);
        models.push(ModelInfo {
            id: id.clone(),
            model_id: id,
            provider_id: "opencode-go".into(),
            model_type: "chat".into(),
            family: None,
            name,
            package: Some(GO_PACKAGE.into()),
            settings: serde_json::json!({"baseURL": GO_BASE_URL}).into(),
            headers: BTreeMap::new().into(),
            capabilities: serde_json::json!({}).into(),
            variants: Arc::from([]),
            cost: None,
            limit: None,
            enabled: true,
            status: Some("active".into()),
        });
    }
    crate::catalog::intern_models(&mut models);
    models
}

/// Per-source timeout for [`fetch_all_live_models`].
#[allow(dead_code)]
const LIVE_FETCH_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(5);

/// Fetch live models from OpenRouter and OpenCode Go and merge them over
/// `registry.models` (the curated fallback/config catalog).
///
/// - OpenRouter: [`fetch_openrouter_models_live`] against
///   `openrouter::OpenRouterProvider::from_env` (client/baseURL from the
///   environment). The API key is optional — a present non-blank
///   `OPENROUTER_API_KEY` is sent as a bearer token, but the model list
///   is public, so the fetch is attempted either way.
/// - Go: `go::GoProvider::from_env().fetch_models()`, parsed with
///   [`parse_go_models`]. Without an env API key that call fails
///   immediately, so Go simply contributes nothing.
///
/// Each source is bounded by a 5s `tokio::time::timeout`
/// (`LIVE_FETCH_TIMEOUT`) and the two run concurrently; a timed-out or
/// failed source contributes nothing and the registry's existing entries
/// for that provider are kept. The function never returns an error.
/// Live entries are merged with [`crate::catalog::merge_models`]:
/// deduplicated by `(provider_id, id)`, a live entry replaces the
/// registry entry with the same key in place (live wins; within the
/// live results a later duplicate replaces an earlier one), and new
/// live entries are appended in fetch order (OpenRouter, then Go).
///
/// Caller-side timeout: the per-source 5s bound above is the only
/// timeout applied internally (total wall time is therefore ~5s);
/// callers needing a tighter bound can wrap this call in their own
/// `tokio::time::timeout`.
#[allow(dead_code)]
pub async fn fetch_all_live_models(registry: &Registry) -> Vec<ModelInfo> {
    let openrouter = openrouter::OpenRouterProvider::from_env();
    let openrouter_live = async move {
        let key = openrouter.resolved_api_key();
        match tokio::time::timeout(
            LIVE_FETCH_TIMEOUT,
            fetch_openrouter_models_live(&openrouter.client, &openrouter.base_url, key.as_deref()),
        )
        .await
        {
            Ok(Ok(models)) => models,
            _ => Vec::new(),
        }
    };
    let go_provider = go::GoProvider::from_env();
    let go_live = async move {
        match tokio::time::timeout(LIVE_FETCH_TIMEOUT, go_provider.fetch_models()).await {
            Ok(Ok(value)) => parse_go_models(&value),
            _ => Vec::new(),
        }
    };
    let (openrouter_models, go_models) = futures_util::future::join(openrouter_live, go_live).await;
    let mut live = openrouter_models;
    live.extend(go_models);
    crate::catalog::merge_models(registry.models_snapshot(), live)
}

#[cfg(test)]
mod go_models_tests {
    use super::*;
    use serde_json::json;

    /// Two-model Go `GET /v1/models` fixture: one fully populated, one
    /// with every optional field missing.
    fn go_fixture() -> Value {
        json!({
            "data": [
                {
                    "id": "muse-ember-1.1-free",
                    "name": "Muse Ember 1.1 Free",
                    "object": "model",
                    "owned_by": "opencode"
                },
                {"id": "gpt-5"}
            ]
        })
    }

    #[test]
    fn parse_go_models_maps_full_and_minimal_models() {
        let models = parse_go_models(&go_fixture());
        assert_eq!(models.len(), 2);

        let full = &models[0];
        assert_eq!(full.id, "muse-ember-1.1-free");
        assert_eq!(full.model_id, "muse-ember-1.1-free");
        assert_eq!(full.provider_id, "opencode-go");
        assert_eq!(full.model_type, "chat");
        assert_eq!(full.family, None);
        assert_eq!(full.name, "Muse Ember 1.1 Free");
        assert_eq!(full.package.as_deref(), Some("@opencode/ai/providers/openai/responses"));
        assert_eq!(*full.settings, json!({"baseURL": "https://opencode.ai/inference/go/openai/v1"}));
        assert!(full.headers.is_empty());
        // Minimal mapping: nothing beyond id/name is carried over.
        assert_eq!(*full.capabilities, json!({}));
        assert!(full.variants.is_empty());
        assert_eq!(full.cost, None);
        assert_eq!(full.limit, None);
        assert!(full.enabled);
        assert_eq!(full.status.as_deref(), Some("active"));

        // Missing name falls back to the id.
        let minimal = &models[1];
        assert_eq!(minimal.id, "gpt-5");
        assert_eq!(minimal.provider_id, "opencode-go");
        assert_eq!(minimal.name, "gpt-5");
        assert_eq!(minimal.package.as_deref(), Some("@opencode/ai/providers/openai/responses"));
        assert_eq!(*minimal.settings, json!({"baseURL": "https://opencode.ai/inference/go/openai/v1"}));
        assert_eq!(minimal.cost, None);
        assert_eq!(minimal.limit, None);
        assert!(minimal.enabled);
        assert_eq!(minimal.status.as_deref(), Some("active"));
    }

    #[test]
    fn parse_go_models_tolerates_missing_and_malformed() {
        for malformed in [
            Value::Null,
            json!(42),
            json!("nope"),
            json!({}),
            json!({"data": {}}),
            json!({"data": "nope"}),
            json!({"data": []}),
        ] {
            assert!(parse_go_models(&malformed).is_empty(), "input: {malformed}");
        }

        // Non-object entries and entries without a usable id are skipped.
        let models = parse_go_models(&json!({
            "data": [
                null,
                42,
                {"name": "No id"},
                {"id": ""},
                {"id": "vendor/ok"}
            ]
        }));
        assert_eq!(models.len(), 1);
        assert_eq!(models[0].id, "vendor/ok");
        assert_eq!(models[0].name, "vendor/ok");

        // A bare top-level array (no `data` envelope) is also accepted.
        let bare = parse_go_models(&json!([{"id": "muse-ember-1.1-free", "name": "Bare"}]));
        assert_eq!(bare.len(), 1);
        assert_eq!(bare[0].name, "Bare");
    }
}

// --- Decisions generation (`POST /api/experimental/generate/decisions`) ---
//
// Spec shape (docs/spec/openapi.json, `GenerateDecisionsResponse`):
// - Request `Generate.DecisionRequest`: `{model: Model.Ref, input:
//   [DecisionPart], questions: [DecisionQuestion]}` with `questions`
//   minItems 1. Note `questions` is an *array* (not a map) of typed
//   objects: predicate `{type, name, instructions, criteria?}`, choice
//   `{type, name, instructions, choices[>=1]}`, score `{type, name,
//   instructions, levels[>=1]}`; names are unique within the request.
//   `input` parts are text `{type:"text", text}`, json
//   `{type:"json", value}`, or file `{type:"file", data, mime, name?}`.
// - Response `GenerateDecisionsResponse`: `{data: DecisionResult}`
//   where `DecisionResult` is `{answers: [DecisionAnswer], cost?,
//   tokens?, native?}` — `answers` is a required *array*, one typed
//   answer per question in question order, NOT a name-keyed object.
//   Answers echo `name` and are predicate `{type, name, probability}`,
//   choice `{type, name, choice, probabilities, confidence}`, score
//   `{type, name, score, probabilities, confidence}`, or error
//   `{type:"error", name, reason, message?}` (`additionalProperties:
//   false` on every shape).
//
// Honest limitation vs upstream native decision models: this is a
// single [`generate_text`] call with a structured prompt instructing
// JSON `{"<name>": <typed answer>}` per question, parsed client-side
// (markdown fences / surrounding prose stripped). Probabilities and
// confidences are therefore the chat model's self-reports, not native
// decision-model probabilities, and typed question semantics
// (choices/levels/criteria) are only conveyed to the model as prompt
// text. Json/file input parts are not rendered into the text state
// (text-only provider path). Provider usage is discarded, so the
// optional spec fields `tokens`/`cost`/`native` are omitted.
// Normalization to the typed answer shapes is strict: a missing or
// malformed per-question answer becomes an `error` answer (the other
// answers still come back, matching the spec's error-answer design)
// instead of failing the whole call; extra reply fields are dropped.
//
// Mapping notes for the HTTP caller:
// - [`parse_decisions_request`] `Err(msg)`: map to HTTP 400
//   `InvalidRequestError` with `message: msg` and `field: "questions"`
//   (this is the documented mapping for this slice; the duplicate-name
//   message is exactly upstream's "Decision question names must be
//   unique"). Run it BEFORE model resolution, as upstream does, so the
//   400 wins over an unknown-model 404. Input-shaped errors keep an
//   `input`-naming message even though the field stays `questions`.
// - [`generate_decisions`] returns the inner `DecisionResult`
//   (`{"answers": [...]}`); the caller wraps it as
//   `{"data": result}` to satisfy `GenerateDecisionsResponse`, exactly
//   as the text handler wraps `{"data": {"text": ...}}`.
// - [`generate_decisions`] `GenerateError`s propagate from
//   [`generate_text`] unchanged and map as in `run_text_generation`:
//   `NoModel` -> 503 `ServiceUnavailableError`, `ModelNotFound` -> 404
//   `ModelNotFoundError`, `Provider` -> 502 `ProviderRequestError`.
//   A reply that yields no parseable JSON becomes
//   `GenerateError::Provider` (hence 502); the empty/duplicate-question
//   guards in `generate_decisions` are a defensive fallback for
//   callers that bypass `parse_decisions_request` (which is the 400
//   gatekeeper).

/// Parse a decisions request body into the question list and the text
/// evidence state for [`generate_decisions`].
///
/// Returns `(questions, state)` where each question is
/// `(name, serialized_question_json)` in request order: the full
/// question object is serialized so its typed fields (`type`,
/// `instructions`, plus `choices`/`levels`/`criteria`) survive into
/// the prompt builder, which can also accept a bare instructions
/// string as the second element when callers construct pairs by hand.
/// `state` is the `text` parts of `input` joined with `"\n"` in order;
/// `json` and `file` parts are accepted but contribute nothing (see
/// the limitation notes above).
///
/// Validation scope (schema validation of type-specific fields such as
/// a choice question's `choices` remains the caller's layer): body must
/// be an object, `input` must be an array of objects whose `text`
/// parts carry a string `text`, `questions` must be an array with at
/// least one entry, and every question needs a non-empty string `name`
/// that is unique within the request. All failures are `Err(String)`;
/// see the section notes for the documented 400 mapping.
pub fn parse_decisions_request(body: &Value) -> Result<(Vec<(String, String)>, String), String> {
    let Some(obj) = body.as_object() else {
        return Err("decision request must be a JSON object".into());
    };
    if let Some(unknown) = obj.keys().find(|key| !matches!(key.as_str(), "model" | "input" | "questions")) {
        return Err(format!("unknown field `{unknown}` in decision request"));
    }
    if let Some(model) = obj.get("model") {
        let Some(model) = model.as_object() else {
            return Err("model must be an object".into());
        };
        if let Some(unknown) = model
            .keys()
            .find(|key| !matches!(key.as_str(), "providerID" | "id" | "modelID" | "variant"))
        {
            return Err(format!("unknown field `{unknown}` in model"));
        }
        if !model.get("providerID").is_some_and(Value::is_string)
            || !model.get("id").or_else(|| model.get("modelID")).is_some_and(Value::is_string)
        {
            return Err("model must include string providerID and id".into());
        }
    }
    let Some(input) = obj.get("input").and_then(Value::as_array) else {
        return Err("input is required and must be an array".into());
    };
    let mut state_parts: Vec<String> = Vec::new();
    for part in input {
        let Some(part_obj) = part.as_object() else {
            return Err("each input part must be an object".into());
        };
        if let Some(unknown) = part_obj
            .keys()
            .find(|key| !matches!(key.as_str(), "type" | "text" | "value" | "data" | "mime" | "name"))
        {
            return Err(format!("unknown field `{unknown}` in input part"));
        }
        match part_obj.get("type").and_then(Value::as_str) {
            Some("text") => {
                if part_obj.keys().any(|key| key != "type" && key != "text") {
                    return Err("text input part only allows `type` and `text`".into());
                }
                let Some(text) = part_obj.get("text").and_then(Value::as_str) else {
                    return Err("text input part requires a string `text`".into());
                };
                state_parts.push(text.to_owned());
            }
            Some("json") => {
                if part_obj.keys().any(|key| key != "type" && key != "value") || !part_obj.contains_key("value") {
                    return Err("json input part requires `value` and only allows `type`/`value`".into());
                }
            }
            Some("file") => {
                if part_obj
                    .keys()
                    .any(|key| !matches!(key.as_str(), "type" | "data" | "mime" | "name"))
                {
                    return Err("file input part has unknown fields".into());
                }
                if !part_obj.get("data").is_some_and(Value::is_string) || !part_obj.get("mime").is_some_and(Value::is_string) {
                    return Err("file input part requires string `data` and `mime`".into());
                }
                if part_obj.get("name").is_some_and(|name| !name.is_null() && !name.is_string()) {
                    return Err("file input part `name` must be a string".into());
                }
            }
            Some(other) => return Err(format!("unsupported input part type: {other}")),
            None => return Err("each input part requires a string `type`".into()),
        }
    }
    let state = state_parts.join("\n");

    let Some(questions) = obj.get("questions").and_then(Value::as_array) else {
        return Err("questions is required and must be an array".into());
    };
    if questions.is_empty() {
        return Err("questions must have at least one question".into());
    }
    let mut seen: HashSet<String> = HashSet::new();
    let mut parsed = Vec::with_capacity(questions.len());
    for question in questions {
        let Some(question_obj) = question.as_object() else {
            return Err("each question must be an object".into());
        };
        let Some(name) = question_obj
            .get("name")
            .and_then(Value::as_str)
            .filter(|name| !name.trim().is_empty())
        else {
            return Err("each question requires a non-empty string `name`".into());
        };
        if !seen.insert(name.to_owned()) {
            return Err("Decision question names must be unique".into());
        }
        let Some(kind) = question_obj.get("type").and_then(Value::as_str) else {
            return Err(format!("question `{name}` requires a string `type`"));
        };
        if !question_obj.get("instructions").is_some_and(Value::is_string) {
            return Err(format!("question `{name}` requires string `instructions`"));
        }
        let allowed: &[&str] = match kind {
            "predicate" => &["type", "name", "instructions", "criteria"],
            "choice" => &["type", "name", "instructions", "choices"],
            "score" => &["type", "name", "instructions", "levels"],
            other => return Err(format!("unsupported question type: {other}")),
        };
        if let Some(unknown) = question_obj.keys().find(|key| !allowed.contains(&key.as_str())) {
            return Err(format!("unknown field `{unknown}` in question `{name}`"));
        }
        match kind {
            "predicate" => {
                if let Some(criteria) = question_obj.get("criteria") {
                    let Some(criteria_obj) = criteria.as_object() else {
                        return Err(format!("question `{name}` criteria must be an object"));
                    };
                    if let Some(unknown) = criteria_obj.keys().find(|key| key.as_str() != "true" && key.as_str() != "false") {
                        return Err(format!("unknown field `{unknown}` in question `{name}` criteria"));
                    }
                    if criteria_obj.values().any(|value| !value.is_string()) {
                        return Err(format!("question `{name}` criteria values must be strings"));
                    }
                }
            }
            "choice" => {
                let Some(choices) = question_obj.get("choices").and_then(Value::as_array) else {
                    return Err(format!("choice question `{name}` requires array `choices`"));
                };
                if choices.is_empty() {
                    return Err(format!("choice question `{name}` requires at least one choice"));
                }
                for choice in choices {
                    let Some(choice_obj) = choice.as_object() else {
                        return Err(format!("choice question `{name}` choices must be objects"));
                    };
                    if !choice_obj.contains_key("value")
                        || choice_obj.keys().any(|key| key != "value" && key != "description")
                        || choice_obj.get("description").is_some_and(|description| !description.is_string())
                    {
                        return Err(format!("choice question `{name}` has invalid choice entry"));
                    }
                }
            }
            "score" => {
                let Some(levels) = question_obj.get("levels").and_then(Value::as_array) else {
                    return Err(format!("score question `{name}` requires array `levels`"));
                };
                if levels.is_empty() {
                    return Err(format!("score question `{name}` requires at least one level"));
                }
                for level in levels {
                    let Some(level_obj) = level.as_object() else {
                        return Err(format!("score question `{name}` levels must be objects"));
                    };
                    if !level_obj.get("label").is_some_and(Value::is_string)
                        || level_obj.keys().any(|key| key != "label" && key != "description")
                        || level_obj.get("description").is_some_and(|description| !description.is_string())
                    {
                        return Err(format!("score question `{name}` has invalid level entry"));
                    }
                }
            }
            _ => {}
        }
        let payload = serde_json::to_string(question).map_err(|err| format!("question {name} is not serializable: {err}"))?;
        parsed.push((name.to_owned(), payload));
    }
    Ok((parsed, state))
}

/// Provider segment of a `provider/model` ref (first `/` split, as
/// [`generate_text`] does), or the empty string when there is none.
#[allow(dead_code)]
fn decisions_provider_id(model_ref: &str) -> String {
    model_ref
        .trim()
        .split_once('/')
        .map_or_else(String::new, |(provider_id, _)| provider_id.trim().to_owned())
}

/// Prompt asking for one typed JSON answer object per question,
/// mapping each question name to its answer. Question payloads that
/// parse as JSON (what [`parse_decisions_request`] produces) are
/// embedded compactly so typed fields reach the model; anything else
/// is treated as bare instructions text.
#[allow(dead_code)]
fn decisions_prompt(state: &str, questions: &[(String, String)]) -> String {
    let mut prompt = String::new();
    prompt.push_str("Evidence:\n");
    prompt.push_str(if state.trim().is_empty() { "(no text evidence)" } else { state });
    prompt.push_str("\n\nQuestions (answer every one, in this order):\n");
    for (name, payload) in questions {
        prompt.push_str(&format!("- {name}: "));
        if payload.trim().is_empty() {
            prompt.push_str("(no instructions)");
        } else if let Ok(value) = serde_json::from_str::<Value>(payload) {
            prompt.push_str(&value.to_string());
        } else {
            prompt.push_str(payload.trim());
        }
        prompt.push('\n');
    }
    prompt.push_str(
        "\nReply with ONLY a JSON object mapping each question name to one typed answer \
         object, with exactly one entry per question, no extra keys, no prose and no \
         markdown fences. Example shape: {\"refund\":{\"type\":\"predicate\",\"name\":\"refund\",\"probability\":0.8}}\n\
         Typed answers:\n\
         - predicate: {\"type\":\"predicate\",\"name\":\"<name>\",\"probability\":<number 0..1>}\n\
         - choice: {\"type\":\"choice\",\"name\":\"<name>\",\"choice\":<one choices.value>,\"probabilities\":[{\"value\":<choice value>,\"probability\":<0..1>}],\"confidence\":<0..1>}\n\
         - score: {\"type\":\"score\",\"name\":\"<name>\",\"score\":<number>,\"probabilities\":[{\"value\":<level index integer>,\"label\":<level label>,\"probability\":<0..1>}],\"confidence\":<0..1>}\n\
         - error: {\"type\":\"error\",\"name\":\"<name>\",\"reason\":\"<why this question cannot be answered>\"}\n\
         Probabilities for a question should sum to approximately 1.",
    );
    prompt
}

/// Extract a JSON value from a model reply: a fenced (```) block when
/// present, else the substring from the first `{`/`[` to the last
/// `}`/`]`, so prose-wrapped replies still parse.
#[allow(dead_code)]
fn extract_decisions_json(text: &str) -> Result<Value, String> {
    let trimmed = text.trim();
    if trimmed.is_empty() {
        return Err("decision reply is not valid JSON: empty reply".into());
    }
    let candidate = fenced_decisions_candidate(trimmed).unwrap_or(trimmed);
    match serde_json::from_str::<Value>(candidate) {
        Ok(value) => return Ok(value),
        Err(err) => {
            let start = candidate.find(|ch| ch == '{' || ch == '[');
            let end = candidate.rfind(|ch| ch == '}' || ch == ']');
            if let (Some(start), Some(end)) = (start, end) {
                if start < end {
                    if let Ok(value) = serde_json::from_str::<Value>(&candidate[start..=end]) {
                        return Ok(value);
                    }
                }
            }
            Err(format!("decision reply is not valid JSON: {err}"))
        }
    }
}

/// Inner content of the first fenced code block in `text`, if any: the
/// opening fence line is skipped when it is blank or a bare language
/// tag (e.g. `json`); JSON on the fence line itself is kept.
#[allow(dead_code)]
fn fenced_decisions_candidate(text: &str) -> Option<&str> {
    let open = text.find("```")?;
    let after = &text[open + 3..];
    let body = match after.find('\n') {
        Some(idx) => {
            let first_line = after[..idx].trim();
            let is_tag = first_line.is_empty()
                || first_line
                    .bytes()
                    .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'_' | b'-' | b'+'));
            if is_tag { &after[idx + 1..] } else { after }
        }
        None => after,
    };
    let end = body.find("```").unwrap_or(body.len());
    Some(body[..end].trim())
}

/// Finite number from a JSON number or a numeric string.
#[allow(dead_code)]
fn decisions_number(value: Option<&Value>) -> Option<f64> {
    match value {
        Some(Value::Number(number)) => number.as_f64().filter(|number| number.is_finite()),
        Some(Value::String(text)) => text.trim().parse::<f64>().ok().filter(|number| number.is_finite()),
        _ => None,
    }
}

/// [`decisions_number`] clamped to `0..=1`.
#[allow(dead_code)]
fn decisions_probability(value: Option<&Value>) -> Option<f64> {
    decisions_number(value).map(|number| number.clamp(0.0, 1.0))
}

/// Integer from a JSON integer (or an integral, in-range float).
#[allow(dead_code)]
fn decisions_integer(value: &Value) -> Option<i64> {
    if let Some(int) = value.as_i64() {
        return Some(int);
    }
    if let Some(uint) = value.as_u64() {
        return i64::try_from(uint).ok();
    }
    let float = value.as_f64()?;
    if float.is_finite() && float.fract() == 0.0 && float >= i64::MIN as f64 && float <= i64::MAX as f64 {
        Some(float as i64)
    } else {
        None
    }
}

/// Valid spec choice value (`Generate.ChoiceValue`: string or boolean;
/// `true` and `"true"` are different values, numbers are not choices).
#[allow(dead_code)]
fn decisions_choice_value(value: &Value) -> Option<Value> {
    match value {
        Value::String(_) | Value::Bool(_) => Some(value.clone()),
        _ => None,
    }
}

#[allow(dead_code)]
fn decisions_error_answer(name: &str, reason: &str) -> Value {
    serde_json::json!({"type": "error", "name": name, "reason": reason})
}

/// Typed question kind (`predicate`/`choice`/`score`) declared by a
/// serialized question payload, if it parses as one.
#[allow(dead_code)]
fn decisions_question_type(payload: &str) -> Option<String> {
    let value = serde_json::from_str::<Value>(payload).ok()?;
    typed_decisions_kind(value.get("type").and_then(Value::as_str)?)
}

/// Lowercased `kind` when it names a typed answer/question kind.
#[allow(dead_code)]
fn typed_decisions_kind(kind: &str) -> Option<String> {
    let kind = kind.trim().to_ascii_lowercase();
    if matches!(kind.as_str(), "predicate" | "choice" | "score" | "error") {
        Some(kind)
    } else {
        None
    }
}

/// Normalize one raw model answer object to its spec shape for
/// `name`, filling `type`/`name` from the question when the reply
/// omitted them and dropping non-spec fields. Anything that cannot
/// meet its typed shape becomes an `error` answer.
#[allow(dead_code)]
fn normalize_decision_answer(entry: &Value, name: &str, question_type: Option<&str>) -> Value {
    let invalid = || decisions_error_answer(name, "invalid_model_answer");
    let Some(obj) = entry.as_object() else {
        // Bare numeric shorthand for a predicate question.
        if question_type == Some("predicate") {
            if let Some(probability) = decisions_probability(Some(entry)) {
                return serde_json::json!({"type": "predicate", "name": name, "probability": probability});
            }
        }
        return invalid();
    };
    let kind = obj
        .get("type")
        .and_then(Value::as_str)
        .and_then(typed_decisions_kind)
        .or_else(|| question_type.map(ToOwned::to_owned))
        .or_else(|| {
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
    match kind.as_deref() {
        Some("error") => {
            let reason = obj
                .get("reason")
                .and_then(Value::as_str)
                .filter(|reason| !reason.trim().is_empty())
                .unwrap_or("model_error");
            let mut answer = serde_json::json!({"type": "error", "name": name, "reason": reason});
            if let Some(message) = obj.get("message").and_then(Value::as_str) {
                answer["message"] = Value::String(message.to_owned());
            }
            answer
        }
        Some("predicate") => match decisions_probability(obj.get("probability")) {
            Some(probability) => serde_json::json!({"type": "predicate", "name": name, "probability": probability}),
            None => invalid(),
        },
        Some("choice") => {
            let Some(choice) = obj.get("choice").and_then(decisions_choice_value) else {
                return invalid();
            };
            let Some(probabilities) = decisions_choice_probabilities(obj.get("probabilities")) else {
                return invalid();
            };
            let Some(confidence) = decisions_probability(obj.get("confidence")) else {
                return invalid();
            };
            serde_json::json!({
                "type": "choice",
                "name": name,
                "choice": choice,
                "probabilities": probabilities,
                "confidence": confidence,
            })
        }
        Some("score") => {
            let Some(score) = decisions_number(obj.get("score")) else {
                return invalid();
            };
            let Some(probabilities) = decisions_score_probabilities(obj.get("probabilities")) else {
                return invalid();
            };
            let Some(confidence) = decisions_probability(obj.get("confidence")) else {
                return invalid();
            };
            serde_json::json!({
                "type": "score",
                "name": name,
                "score": score,
                "probabilities": probabilities,
                "confidence": confidence,
            })
        }
        _ => invalid(),
    }
}

/// Normalized choice `probabilities` (`[{value, probability}]`), or
/// `None` when the raw value is not a non-empty array of valid entries
/// (invalid entries are dropped first).
#[allow(dead_code)]
fn decisions_choice_probabilities(raw: Option<&Value>) -> Option<Vec<Value>> {
    let items = raw.and_then(Value::as_array)?;
    let mut out: Vec<Value> = Vec::new();
    for item in items {
        let (Some(value), Some(probability)) = (
            item.get("value").and_then(decisions_choice_value),
            decisions_probability(item.get("probability")),
        ) else {
            continue;
        };
        out.push(serde_json::json!({"value": value, "probability": probability}));
    }
    if out.is_empty() { None } else { Some(out) }
}

/// Normalized score `probabilities`
/// (`[{value: int, label, probability}]`), or `None` likewise.
#[allow(dead_code)]
fn decisions_score_probabilities(raw: Option<&Value>) -> Option<Vec<Value>> {
    let items = raw.and_then(Value::as_array)?;
    let mut out: Vec<Value> = Vec::new();
    for item in items {
        let (Some(value), Some(label), Some(probability)) = (
            item.get("value").and_then(decisions_integer),
            item.get("label").and_then(Value::as_str),
            decisions_probability(item.get("probability")),
        ) else {
            continue;
        };
        out.push(serde_json::json!({"value": value, "label": label, "probability": probability}));
    }
    if out.is_empty() { None } else { Some(out) }
}

/// Parse a decisions model reply into the inner `DecisionResult`
/// (`{"answers": [...]}`) in question order. Accepts a
/// name-to-answer object, an `{"answers": <object|array>}` envelope,
/// or a bare array of answer objects carrying `name`; see
/// [`extract_decisions_json`] for fence/prose tolerance.
#[allow(dead_code)]
fn decisions_result_from_reply(text: &str, questions: &[(String, String)]) -> Result<Value, String> {
    let value = extract_decisions_json(text)?;
    let source: &Value = match &value {
        Value::Object(obj) => match obj.get("answers") {
            Some(answers) if answers.is_object() || answers.is_array() => answers,
            Some(_) => return Err("decision reply `answers` must be an object or array".into()),
            None => &value,
        },
        _ => &value,
    };
    let mut by_name: serde_json::Map<String, Value> = serde_json::Map::new();
    match source {
        Value::Object(map) => {
            for (key, entry) in map {
                by_name.insert(key.clone(), entry.clone());
            }
        }
        Value::Array(items) => {
            for item in items {
                if let Some(name) = item.get("name").and_then(Value::as_str) {
                    by_name.insert(name.to_owned(), item.clone());
                }
            }
        }
        _ => {
            return Err("decision reply JSON must be an object mapping question names to answers, or an array of answer objects".into());
        }
    }
    let answers: Vec<Value> = questions
        .iter()
        .map(|(name, payload)| match by_name.get(name) {
            Some(entry) => normalize_decision_answer(entry, name, decisions_question_type(payload).as_deref()),
            None => decisions_error_answer(name, "no_answer"),
        })
        .collect();
    Ok(serde_json::json!({"answers": answers}))
}

/// Generate typed decisions answers for `questions` about the text
/// evidence `state`, via a single [`generate_text`] call; see the
/// section notes for the spec shapes, the honest limitation, and the
/// HTTP mapping. `questions` pairs are `(name, payload)` as produced
/// by [`parse_decisions_request`] (payload = serialized question JSON;
/// a bare instructions string also works). Returns the inner
/// `DecisionResult`, `{"answers": [...]}` in question order.
#[allow(dead_code)]
pub async fn generate_decisions(
    registry: &Registry,
    model_ref: &str,
    state: &str,
    questions: &[(String, String)],
) -> Result<Value, GenerateError> {
    let provider_error = |message: String| GenerateError::Provider {
        providerID: decisions_provider_id(model_ref),
        message,
    };
    if questions.is_empty() {
        return Err(provider_error("questions must have at least one question".into()));
    }
    let mut seen: HashSet<&str> = HashSet::new();
    for (name, _) in questions {
        if !seen.insert(name.as_str()) {
            return Err(provider_error("Decision question names must be unique".into()));
        }
    }
    let prompt = decisions_prompt(state, questions);
    let system = "You answer typed decision questions about evidence. Follow the requested JSON format exactly and reply with JSON only.";
    let (text, _usage) = generate_text(registry, model_ref, &prompt, Some(system)).await?;
    decisions_result_from_reply(&text, questions).map_err(provider_error)
}

#[cfg(test)]
mod decisions_tests {
    use super::*;
    use crate::types::{BoxStream, ToolDef};
    use serde_json::json;

    fn decisions_body() -> Value {
        json!({
            "model": {"providerID": "fake", "id": "anthropic/claude-test"},
            "input": [
                {"type": "text", "text": "I was charged twice."},
                {"type": "json", "value": {"order": 1}},
                {"type": "text", "text": "Second evidence."},
                {"type": "file", "data": "aGk=", "mime": "text/plain"}
            ],
            "questions": [
                {"type": "predicate", "name": "refund", "instructions": "Is this a refund request?"},
                {"type": "choice", "name": "channel", "instructions": "Which channel?", "choices": [{"value": "phone"}, {"value": "email"}]}
            ]
        })
    }

    #[test]
    fn parse_decisions_request_joins_text_parts_and_preserves_questions() {
        let (questions, state) = parse_decisions_request(&decisions_body()).expect("valid decisions request");
        // Text parts joined in order; json/file parts contribute nothing.
        assert_eq!(state, "I was charged twice.\nSecond evidence.");
        let names: Vec<String> = questions.iter().map(|(name, _)| name.clone()).collect();
        assert_eq!(names, vec!["refund".to_string(), "channel".to_string()]);
        // Payloads round-trip to the original typed question objects.
        let body = decisions_body();
        for (index, (_, payload)) in questions.iter().enumerate() {
            let reparsed: Value = serde_json::from_str(payload).expect("payload is JSON");
            assert_eq!(reparsed, body["questions"][index]);
        }
    }

    #[test]
    fn parse_decisions_request_rejects_duplicates_and_empty_questions() {
        let duplicate = parse_decisions_request(&json!({
            "input": [{"type": "text", "text": "x"}],
            "questions": [
                {"type": "predicate", "name": "refund", "instructions": "One?"},
                {"type": "predicate", "name": "refund", "instructions": "Two?"}
            ]
        }));
        assert_eq!(duplicate, Err("Decision question names must be unique".to_string()));

        let empty = parse_decisions_request(&json!({"input": [], "questions": []}));
        assert_eq!(empty, Err("questions must have at least one question".to_string()));
    }

    #[test]
    fn parse_decisions_request_rejects_malformed_shapes() {
        for malformed in [
            Value::Null,
            json!([]),
            json!({"questions": [{"name": "q"}]}),
            json!({"input": "nope", "questions": [{"name": "q"}]}),
            json!({"input": [{"type": "text"}], "questions": [{"name": "q"}]}),
            json!({"input": [], "questions": "nope"}),
            json!({"input": [], "questions": [{"instructions": "no name"}]}),
            json!({"input": [], "questions": [{"name": "  "}]}),
            json!({"input": [], "questions": [{"name": 42}]}),
        ] {
            assert!(parse_decisions_request(&malformed).is_err(), "input: {malformed}");
        }
    }

    #[test]
    fn extract_decisions_json_from_fenced_and_plain_text() {
        let plain = extract_decisions_json(r#"{"refund": {"probability": 0.8}}"#).expect("plain JSON");
        assert_eq!(plain, json!({"refund": {"probability": 0.8}}));

        let fenced = extract_decisions_json("```json\n{\"refund\": {\"probability\": 0.8}}\n```").expect("fenced JSON");
        assert_eq!(fenced, plain);

        let fenced_no_lang = extract_decisions_json("```\n{\"a\": 1}\n```").expect("unlabelled fence");
        assert_eq!(fenced_no_lang, json!({"a": 1}));

        let prose = extract_decisions_json("Here is the result:\n{\"a\": 1}\nHope that helps.").expect("prose-wrapped JSON");
        assert_eq!(prose, json!({"a": 1}));

        assert!(extract_decisions_json("not json at all").is_err());
        assert!(extract_decisions_json("   ").is_err());
    }

    #[test]
    fn decisions_result_normalizes_to_typed_answers_in_question_order() {
        let (questions, _) = parse_decisions_request(&decisions_body()).expect("valid request");
        // Reply keys are in reverse question order and carry extra
        // fields; output must follow question order and drop extras.
        let reply = "```json\n\
            {\"channel\": {\"type\": \"choice\", \"name\": \"channel\", \"choice\": \"email\", \
             \"probabilities\": [{\"value\": \"phone\", \"probability\": 0.25}, {\"value\": \"email\", \"probability\": 0.75}], \
             \"confidence\": 0.7, \"extra\": \"drop me\"}, \
            \"refund\": {\"probability\": 0.9, \"explanation\": \"drop me too\"}}\n\
            ```";
        assert_eq!(
            decisions_result_from_reply(reply, &questions).expect("normalized result"),
            json!({
                "answers": [
                    {"type": "predicate", "name": "refund", "probability": 0.9},
                    {"type": "choice", "name": "channel", "choice": "email",
                     "probabilities": [{"value": "phone", "probability": 0.25}, {"value": "email", "probability": 0.75}],
                     "confidence": 0.7}
                ]
            })
        );
    }

    #[test]
    fn decisions_result_missing_or_malformed_answers_become_error_answers() {
        let (questions, _) = parse_decisions_request(&decisions_body()).expect("valid request");
        let missing = decisions_result_from_reply(
            r#"{"refund": {"type": "predicate", "name": "refund", "probability": 2.5}}"#,
            &questions,
        )
        .expect("partial reply still normalizes");
        assert_eq!(
            missing,
            json!({
                "answers": [
                    // Out-of-range probabilities are clamped into 0..=1.
                    {"type": "predicate", "name": "refund", "probability": 1.0},
                    {"type": "error", "name": "channel", "reason": "no_answer"}
                ]
            })
        );

        let malformed = decisions_result_from_reply(r#"{"refund": {"type": "predicate", "name": "refund"}}"#, &questions)
            .expect("malformed answer still normalizes");
        assert_eq!(
            malformed["answers"][0],
            json!({"type": "error", "name": "refund", "reason": "invalid_model_answer"})
        );
        assert!(decisions_result_from_reply("no JSON here", &questions).is_err());
    }

    /// Canned-reply provider for `generate_decisions` tests: records
    /// the `(role, text)` of every message it is handed.
    struct DecisionsFakeProvider {
        reply: String,
        seen: Arc<std::sync::Mutex<Vec<(String, String)>>>,
    }

    impl Provider for DecisionsFakeProvider {
        fn id(&self) -> &str {
            "fake"
        }

        fn stream_chat<'a>(
            &'a self,
            _model: &'a ModelInfo,
            messages: &'a [ChatMessage],
            _tools: &'a [ToolDef],
            _session_id: &'a str,
            _trace_headers: &'a [(String, String)],
        ) -> std::pin::Pin<Box<dyn std::future::Future<Output = anyhow::Result<BoxStream>> + Send + 'a>> {
            if let Ok(mut seen) = self.seen.lock() {
                for message in messages {
                    seen.push((
                        message.role.clone(),
                        message.content.as_ref().and_then(Value::as_str).unwrap_or_default().to_owned(),
                    ));
                }
            }
            let items: Vec<anyhow::Result<StreamEvent>> = vec![
                Ok(StreamEvent::TextDelta(self.reply.clone())),
                Ok(StreamEvent::Done {
                    finish_reason: Some("stop".into()),
                }),
            ];
            Box::pin(async move {
                use futures_util::StreamExt as _;
                Ok(futures_util::stream::iter(items).boxed())
            })
        }
    }

    fn decisions_fake_model() -> ModelInfo {
        ModelInfo {
            id: "anthropic/claude-test".into(),
            model_id: "anthropic/claude-test".into(),
            provider_id: "fake".into(),
            model_type: "chat".into(),
            family: None,
            name: "Fake Claude".into(),
            package: None,
            settings: json!({}).into(),
            headers: BTreeMap::new().into(),
            capabilities: json!({}).into(),
            variants: Arc::from([]),
            cost: None,
            limit: None,
            enabled: true,
            status: None,
        }
    }

    fn decisions_fake_registry(reply: &str) -> (Registry, Arc<std::sync::Mutex<Vec<(String, String)>>>) {
        let seen = Arc::new(std::sync::Mutex::new(Vec::new()));
        let provider = DecisionsFakeProvider {
            reply: reply.to_owned(),
            seen: Arc::clone(&seen),
        };
        let registry = Registry {
            providers: vec![Arc::new(provider)],
            infos: vec![],
            models: std::sync::RwLock::new(vec![decisions_fake_model()]),
        };
        (registry, seen)
    }

    #[tokio::test]
    async fn generate_decisions_prompts_model_and_returns_typed_answers() {
        let (questions, state) = parse_decisions_request(&decisions_body()).expect("valid request");
        let (registry, seen) = decisions_fake_registry(
            "```json\n{\"refund\": {\"type\": \"predicate\", \"name\": \"refund\", \"probability\": 0.8}, \
             \"channel\": {\"type\": \"choice\", \"name\": \"channel\", \"choice\": \"phone\", \
             \"probabilities\": [{\"value\": \"phone\", \"probability\": 1.0}], \"confidence\": 0.6}}\n```",
        );

        let result = generate_decisions(&registry, "fake/anthropic/claude-test", &state, &questions)
            .await
            .expect("generate_decisions succeeds");
        assert_eq!(
            result,
            json!({
                "answers": [
                    {"type": "predicate", "name": "refund", "probability": 0.8},
                    {"type": "choice", "name": "channel", "choice": "phone",
                     "probabilities": [{"value": "phone", "probability": 1.0}], "confidence": 0.6}
                ]
            })
        );

        let seen = seen.lock().expect("seen lock");
        assert_eq!(seen.len(), 2);
        assert_eq!(seen[0].0, "system");
        assert!(seen[0].1.contains("JSON"), "system prompt: {}", seen[0].1);
        assert_eq!(seen[1].0, "user");
        assert!(seen[1].1.contains("I was charged twice."), "prompt carries state: {}", seen[1].1);
        assert!(seen[1].1.contains("refund"), "prompt carries question: {}", seen[1].1);
        assert!(seen[1].1.contains("ONLY a JSON object"), "prompt instructs JSON: {}", seen[1].1);
    }

    #[tokio::test]
    async fn generate_decisions_unknown_model_is_model_not_found() {
        let (questions, state) = parse_decisions_request(&decisions_body()).expect("valid request");
        let (registry, _) = decisions_fake_registry("{}");
        assert_eq!(
            generate_decisions(&registry, "fake/unknown", &state, &questions).await,
            Err(GenerateError::ModelNotFound {
                providerID: "fake".into(),
                modelID: "unknown".into(),
            })
        );
    }

    #[tokio::test]
    async fn generate_decisions_invalid_reply_is_provider_error() {
        let (questions, state) = parse_decisions_request(&decisions_body()).expect("valid request");
        let (registry, _) = decisions_fake_registry("sorry, no JSON here");
        match generate_decisions(&registry, "fake/anthropic/claude-test", &state, &questions).await {
            Err(GenerateError::Provider { providerID, message }) => {
                assert_eq!(providerID, "fake");
                assert!(message.contains("not valid JSON"), "message: {message}");
            }
            other => panic!("expected Provider error, got {other:?}"),
        }
    }
}

// --- Speech / transcription / embedding provider payloads ---
//
// Pure request/response glue for the (proposed, non-upstream — see
// `docs/r3-generate-notes.md` §8 and `docs/r7-speech-notes.md` §2)
// `POST /api/experimental/generate/speech` and
// `POST /api/experimental/generate/transcription` routes, plus the
// OpenAI-compatible embeddings payload a future provider call will
// consume. Canonical provider shapes only (no envelope guessing):
//
// - Transcription (OpenAI `POST /v1/audio/transcriptions`, JSON
//   response): `{"text": "...", ...}` — only `text` is extracted;
//   `language`/`duration`/`segments`/`words`/usage are the caller's
//   concern. An empty string is a valid transcript (silent audio).
//   Non-JSON formats (srt/vtt/plain text) never reach this parser.
// - Speech request check: the HTTP body must carry `model` and a
//   non-blank `text`. `model` is either a `Model.Ref` object
//   (`{"providerID": ..., "id": ...}`, the shape every other
//   generate route uses) or a `"provider/model"` string ref; both
//   normalize to the `"provider/model"` ref string this module's
//   provider calls take (split on the first `/` downstream, so model
//   ids with slashes survive). A bare model id with no provider is
//   rejected, as is missing/blank/non-string `text`. Extra fields
//   (`voice`, `response_format`, ...) are ignored here — forwarding
//   them stays the route owner's job.
// - Embedding (OpenAI `POST /v1/embeddings`): `{"data": [{"embedding":
//   [...], ...}, ...], ...}` — the *first* `data` entry's `embedding`
//   array, positionally (entries are not re-sorted by `index`), every
//   element a finite JSON number. Numeric strings are rejected.
//
// A top-level `error` field (string, or object with a `message`
// string) in a transcription/embedding response becomes the `Err`
// (message truncated to 512 chars, as elsewhere in this file).
//
// HTTP mapping (full spec in `docs/r7-speech-notes.md`): speech
// check `Err(msg)` -> 400 `InvalidRequestError{message: msg}` before
// model resolution; transcription/embedding parser `Err(msg)` is a
// provider failure -> 502 `ProviderRequestError{providerID, ...}`;
// no provider credential -> 503 `ServiceUnavailableError` like the
// text route's no-key shape.

/// Upstream `OpenAITranscription` model capabilities (`protocols/openai-transcription.ts`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct TranscriptionCapabilities {
    pub segments: bool,
    pub words: bool,
    pub diarize: bool,
    pub languages_field: bool,
}

#[must_use]
pub(crate) fn transcription_capabilities(model_id: &str) -> TranscriptionCapabilities {
    let mut capabilities = TranscriptionCapabilities {
        segments: false,
        words: false,
        diarize: false,
        languages_field: false,
    };
    if model_id.starts_with("whisper") || model_id == "jeff-asr" {
        capabilities.segments = true;
        capabilities.words = true;
    }
    if model_id.contains("diarize") {
        capabilities.segments = true;
        capabilities.diarize = true;
    }
    if model_id.starts_with("gpt-transcribe") {
        capabilities.languages_field = true;
    }
    capabilities
}

/// Upstream `mediaTypeExtension` names for audio uploads accepted by the
/// OpenAI transcription protocol.
#[must_use]
pub(crate) fn audio_upload_extension(mime: &str) -> Option<&'static str> {
    let kind = mime.split(';').next().unwrap_or("").trim().to_ascii_lowercase();
    match kind.as_str() {
        "audio/mpeg" | "audio/mp3" => Some("mp3"),
        "audio/mp4" | "audio/m4a" | "audio/x-m4a" => Some("m4a"),
        "audio/aac" => Some("aac"),
        "audio/wav" | "audio/wave" | "audio/x-wav" => Some("wav"),
        "audio/webm" => Some("webm"),
        "audio/ogg" => Some("ogg"),
        "audio/flac" | "audio/x-flac" => Some("flac"),
        _ => None,
    }
}

/// Build the multipart transcription request shared by OpenAI-compatible
/// providers: file part (`audio.<ext>`), model, optional language/prompt, and
/// verbose timestamp fields when requested. Returns `(content_type, body)`.
pub(crate) fn transcription_form_payload(model_id: &str, input: &TranscriptionInput) -> anyhow::Result<(String, Vec<u8>)> {
    let extension = audio_upload_extension(&input.mime).ok_or_else(|| anyhow::anyhow!("unsupported audio mime type: {}", input.mime))?;
    let capabilities = transcription_capabilities(model_id);
    let boundary = go::transcription_boundary();
    let file_name = format!("audio.{extension}");
    let mut fields: Vec<(String, String)> = Vec::new();
    fields.push(("model".to_string(), model_id.to_string()));
    if let Some(language) = input.language.as_deref().filter(|value| !value.is_empty()) {
        if capabilities.languages_field {
            fields.push(("languages[]".to_string(), language.to_string()));
        } else {
            fields.push(("language".to_string(), language.to_string()));
        }
    }
    if capabilities.diarize {
        fields.push(("response_format".to_string(), "diarized_json".to_string()));
        fields.push(("chunking_strategy".to_string(), "auto".to_string()));
    } else if let Some(timestamps) = input.timestamps.as_deref().filter(|value| *value != "none") {
        fields.push(("response_format".to_string(), "verbose_json".to_string()));
        fields.push(("timestamp_granularities[]".to_string(), timestamps.to_string()));
    }
    if let Some(prompt) = input.prompt.as_deref().filter(|value| !value.is_empty()) {
        fields.push(("prompt".to_string(), prompt.to_string()));
    }
    let body = go::build_transcription_multipart_fields(&file_name, &input.mime, &input.audio, &fields, &boundary);
    Ok((format!("multipart/form-data; boundary={boundary}"), body))
}

/// Parse an OpenAI-compatible transcription JSON response into the
/// normalized result (`text`, lowercased language, duration, timings).
pub(crate) fn parse_transcription_output(v: &Value) -> Result<TranscriptionOutput, String> {
    if let Some(message) = provider_error_message(v) {
        return Err(format!("transcription response error: {message}"));
    }
    let Some(text) = v.get("text").and_then(Value::as_str) else {
        return Err("transcription response missing string `text` field".to_owned());
    };
    let language = v
        .get("language")
        .and_then(Value::as_str)
        .or_else(|| v.pointer("/languages/0/code").and_then(Value::as_str))
        .map(|value| value.to_ascii_lowercase());
    let duration = v
        .get("duration")
        .or_else(|| v.get("durationSeconds"))
        .and_then(Value::as_f64)
        .filter(|value| value.is_finite());
    let parse_timings = |key: &str, word: bool| -> Option<Vec<TranscriptionTiming>> {
        let items = v.get(key)?.as_array()?;
        if items.is_empty() {
            return None;
        }
        let mut out = Vec::with_capacity(items.len());
        for item in items {
            let text = if word {
                item.get("text").or_else(|| item.get("word")).and_then(Value::as_str)
            } else {
                item.get("text").and_then(Value::as_str)
            }?;
            let start = item.get("startSeconds").or_else(|| item.get("start")).and_then(Value::as_f64)?;
            let end = item.get("endSeconds").or_else(|| item.get("end")).and_then(Value::as_f64)?;
            if !start.is_finite() || !end.is_finite() {
                return None;
            }
            out.push(TranscriptionTiming {
                text: if word { text.to_owned() } else { text.trim().to_owned() },
                start_seconds: start,
                end_seconds: end,
            });
        }
        Some(out)
    };
    let tokens = v.get("usage").and_then(Value::as_object).and_then(|usage| {
        let input = usage
            .get("input_tokens")
            .or_else(|| usage.get("prompt_tokens"))
            .and_then(Value::as_f64);
        let output = usage
            .get("output_tokens")
            .or_else(|| usage.get("completion_tokens"))
            .and_then(Value::as_f64);
        if input.is_none() && output.is_none() {
            return None;
        }
        let mut map = serde_json::Map::new();
        let number = |value: f64| {
            if value.fract() == 0.0 && value.abs() <= 9_007_199_254_740_992.0 {
                serde_json::json!(value as i64)
            } else {
                serde_json::json!(value)
            }
        };
        if let Some(value) = input {
            map.insert("input".to_string(), number(value));
        }
        if let Some(value) = output {
            map.insert("output".to_string(), number(value));
        }
        Some(Value::Object(map))
    });
    Ok(TranscriptionOutput {
        text: text.to_owned(),
        language,
        duration,
        segments: parse_timings("segments", false),
        words: parse_timings("words", true),
        tokens,
        native: None,
    })
}

/// Speech output media type for a requested format (default mp3).
#[must_use]
pub(crate) fn speech_media_type(format: Option<&str>) -> &'static str {
    match format.unwrap_or("mp3") {
        "mp3" => "audio/mpeg",
        "wav" => "audio/wav",
        "pcm" => "audio/pcm",
        "opus" => "audio/ogg",
        "aac" => "audio/aac",
        "flac" => "audio/flac",
        _ => "application/octet-stream",
    }
}

/// Validate the requested speech format against the provider's supported
/// formats (OpenAI speech and xAI speech).
pub(crate) fn speech_format_supported(provider_id: &str, format: &str) -> bool {
    if provider_id.eq_ignore_ascii_case("xai") {
        matches!(format, "mp3" | "wav" | "pcm" | "mulaw" | "alaw")
    } else {
        matches!(format, "mp3" | "opus" | "aac" | "flac" | "wav" | "pcm")
    }
}

/// Message of a top-level `error` envelope (string, or object with a
/// `message` string), truncated to 512 chars; `None` when absent/null.
#[allow(dead_code)]
fn provider_error_message(v: &Value) -> Option<String> {
    let error = v.get("error")?;
    if error.is_null() {
        return None;
    }
    let message = match error {
        Value::String(text) if !text.trim().is_empty() => text.clone(),
        _ => error
            .get("message")
            .and_then(Value::as_str)
            .filter(|message| !message.trim().is_empty())
            .map(ToOwned::to_owned)
            .unwrap_or_else(|| error.to_string()),
    };
    Some(message.chars().take(512).collect())
}

/// Extract the transcript `text` from an OpenAI-compatible
/// transcription response (`{"text": "...", ...}`); see the section
/// notes. Empty text is `Ok`.
#[allow(dead_code)]
pub fn parse_transcription_response(v: &Value) -> Result<String, String> {
    if let Some(message) = provider_error_message(v) {
        return Err(format!("transcription response error: {message}"));
    }
    v.get("text")
        .and_then(Value::as_str)
        .map(ToOwned::to_owned)
        .ok_or_else(|| "transcription response missing string `text` field".to_owned())
}

/// Validate a generate/speech request body, returning
/// `(model_ref, text)` where `model_ref` is the normalized
/// `"provider/model"` string (from a `Model.Ref` object or a string
/// ref; see the section notes) and `text` is the request text
/// unchanged. All failures are `Err(String)`; see the section notes
/// for the documented 400 mapping.
#[allow(dead_code)]
pub fn parse_speech_request_check(body: &Value) -> Result<(String, String), String> {
    let Some(obj) = body.as_object() else {
        return Err("speech request must be a JSON object".into());
    };
    let model = match obj.get("model") {
        None | Some(Value::Null) => return Err("model is required".into()),
        Some(Value::String(model)) => {
            let trimmed = model.trim();
            let Some((provider_id, model_id)) = trimmed.split_once('/') else {
                return Err("model must be in `provider/model` form".into());
            };
            let (provider_id, model_id) = (provider_id.trim(), model_id.trim());
            if provider_id.is_empty() || model_id.is_empty() {
                return Err("model must be in `provider/model` form".into());
            }
            format!("{provider_id}/{model_id}")
        }
        Some(model) if model.is_object() => {
            let provider_id = model.get("providerID").and_then(Value::as_str).map(str::trim);
            let model_id = model.get("id").and_then(Value::as_str).map(str::trim);
            match (provider_id, model_id) {
                (Some(provider_id), Some(model_id)) if !provider_id.is_empty() && !model_id.is_empty() => {
                    format!("{provider_id}/{model_id}")
                }
                _ => return Err("model.providerID and model.id are required".into()),
            }
        }
        Some(_) => return Err("model must be a string `provider/model` ref or a Model.Ref object".into()),
    };
    let Some(text) = obj.get("text").and_then(Value::as_str) else {
        return Err("text is required and must be a string".into());
    };
    if text.trim().is_empty() {
        return Err("text must not be empty".into());
    }
    Ok((model, text.to_owned()))
}

/// Extract the first embedding from an OpenAI-compatible embeddings
/// response (`{"data": [{"embedding": [...]}, ...]}`); see the
/// section notes.
#[allow(dead_code)]
pub fn parse_embedding_response(v: &Value) -> Result<Vec<f64>, String> {
    if let Some(message) = provider_error_message(v) {
        return Err(format!("embedding response error: {message}"));
    }
    let Some(data) = v.get("data").and_then(Value::as_array) else {
        return Err("embedding response missing `data` array".into());
    };
    let Some(first) = data.first() else {
        return Err("embedding response `data` array is empty".into());
    };
    let Some(embedding) = first.get("embedding").and_then(Value::as_array) else {
        return Err("embedding response first `data` entry missing `embedding` array".into());
    };
    if embedding.is_empty() {
        return Err("embedding response first embedding is empty".into());
    }
    let mut out = Vec::with_capacity(embedding.len());
    for value in embedding {
        let Some(number) = value.as_f64().filter(|number| number.is_finite()) else {
            return Err("embedding response first embedding contains a non-numeric value".into());
        };
        out.push(number);
    }
    Ok(out)
}

#[cfg(test)]
mod speech_tests {
    use super::*;
    use serde_json::json;

    /// OpenAI whisper-style JSON transcription fixture (extra fields
    /// must be ignored).
    fn transcription_fixture() -> Value {
        json!({
            "text": "hello world",
            "language": "en",
            "duration": 1.5,
            "segments": [{"id": 0, "text": "hello world"}]
        })
    }

    #[test]
    fn parse_transcription_response_extracts_text_fixture() {
        assert_eq!(
            parse_transcription_response(&transcription_fixture()),
            Ok("hello world".to_string())
        );
        // Silent audio transcribes to an empty (but valid) string.
        assert_eq!(parse_transcription_response(&json!({"text": ""})), Ok(String::new()));
    }

    #[test]
    fn parse_transcription_response_rejects_missing_non_string_and_errors() {
        let missing = "transcription response missing string `text` field".to_string();
        for malformed in [
            Value::Null,
            json!([]),
            json!("hello"),
            json!({}),
            json!({"text": 42}),
            json!({"text": null}),
            json!({"text": ["hello"]}),
        ] {
            assert_eq!(parse_transcription_response(&malformed), Err(missing.clone()), "input: {malformed}");
        }
        assert_eq!(
            parse_transcription_response(&json!({"error": {"message": "Audio is too long", "code": "audio_too_long"}})),
            Err("transcription response error: Audio is too long".to_string())
        );
        assert_eq!(
            parse_transcription_response(&json!({"error": "boom"})),
            Err("transcription response error: boom".to_string())
        );
    }

    #[test]
    fn parse_speech_request_check_accepts_model_ref_object_and_string_ref() {
        // Model.Ref object (the shape other generate routes take)
        // normalizes to a "provider/model" ref.
        let object_body = json!({
            "model": {"providerID": "openai", "id": "tts-1"},
            "text": "Say hello",
            "voice": "alloy"
        });
        assert_eq!(
            parse_speech_request_check(&object_body),
            Ok(("openai/tts-1".to_string(), "Say hello".to_string()))
        );

        // String ref form; text is returned unchanged (not trimmed).
        let string_body = json!({"model": "openai/tts-1", "text": "  Say hello  "});
        assert_eq!(
            parse_speech_request_check(&string_body),
            Ok(("openai/tts-1".to_string(), "  Say hello  ".to_string()))
        );

        // Model ids with slashes survive: split is on the first `/`.
        let slashed = json!({"model": {"providerID": "openrouter", "id": "openai/tts-1"}, "text": "hi"});
        assert_eq!(
            parse_speech_request_check(&slashed),
            Ok(("openrouter/openai/tts-1".to_string(), "hi".to_string()))
        );
    }

    #[test]
    fn parse_speech_request_check_rejects_malformed_model_and_text() {
        for (body, message) in [
            (Value::Null, "speech request must be a JSON object"),
            (json!([]), "speech request must be a JSON object"),
            (json!({"text": "hi"}), "model is required"),
            (json!({"model": null, "text": "hi"}), "model is required"),
            (
                json!({"model": 42, "text": "hi"}),
                "model must be a string `provider/model` ref or a Model.Ref object",
            ),
            (json!({"model": {}, "text": "hi"}), "model.providerID and model.id are required"),
            (
                json!({"model": {"providerID": "openai"}, "text": "hi"}),
                "model.providerID and model.id are required",
            ),
            (
                json!({"model": {"providerID": "  ", "id": "tts-1"}, "text": "hi"}),
                "model.providerID and model.id are required",
            ),
            (
                json!({"model": {"providerID": "openai", "id": 42}, "text": "hi"}),
                "model.providerID and model.id are required",
            ),
            (json!({"model": "tts-1", "text": "hi"}), "model must be in `provider/model` form"),
            (json!({"model": "openai/", "text": "hi"}), "model must be in `provider/model` form"),
            (json!({"model": "/tts-1", "text": "hi"}), "model must be in `provider/model` form"),
            (json!({"model": "openai/tts-1"}), "text is required and must be a string"),
            (
                json!({"model": "openai/tts-1", "text": 42}),
                "text is required and must be a string",
            ),
            (json!({"model": "openai/tts-1", "text": ""}), "text must not be empty"),
            (json!({"model": "openai/tts-1", "text": "   "}), "text must not be empty"),
        ] {
            assert_eq!(parse_speech_request_check(&body), Err(message.to_string()), "input: {body}");
        }
    }

    /// OpenAI-style embeddings fixture: two vectors; only the first
    /// (positionally) may be returned.
    fn embedding_fixture() -> Value {
        json!({
            "object": "list",
            "data": [
                {"object": "embedding", "embedding": [0.1, -0.2, 3], "index": 0},
                {"object": "embedding", "embedding": [9.9, 9.9], "index": 1}
            ],
            "model": "text-embedding-3-small",
            "usage": {"prompt_tokens": 2, "total_tokens": 2}
        })
    }

    #[test]
    fn parse_embedding_response_extracts_first_embedding_fixture() {
        assert_eq!(parse_embedding_response(&embedding_fixture()), Ok(vec![0.1, -0.2, 3.0]));
    }

    #[test]
    fn parse_embedding_response_rejects_missing_data_and_bad_values() {
        let missing_data = "embedding response missing `data` array".to_string();
        for malformed in [
            Value::Null,
            json!([]),
            json!({}),
            json!({"data": {}}),
            json!({"data": "nope"}),
            // A bare embedding / single-object shape is not canonical:
            // the `data[0].embedding` envelope is required.
            json!({"embedding": [0.1, 0.2]}),
        ] {
            assert_eq!(
                parse_embedding_response(&malformed),
                Err(missing_data.clone()),
                "input: {malformed}"
            );
        }
        for (body, message) in [
            (json!({"data": []}), "embedding response `data` array is empty"),
            (
                json!({"data": [{}]}),
                "embedding response first `data` entry missing `embedding` array",
            ),
            (
                json!({"data": [{"embedding": "nope"}]}),
                "embedding response first `data` entry missing `embedding` array",
            ),
            (json!({"data": [{"embedding": []}]}), "embedding response first embedding is empty"),
            (
                json!({"data": [{"embedding": [0.1, "0.2"]}]}),
                "embedding response first embedding contains a non-numeric value",
            ),
            (
                json!({"data": [{"embedding": [true]}]}),
                "embedding response first embedding contains a non-numeric value",
            ),
            (
                json!({"data": [{"embedding": [null]}]}),
                "embedding response first embedding contains a non-numeric value",
            ),
        ] {
            assert_eq!(parse_embedding_response(&body), Err(message.to_string()), "input: {body}");
        }
        assert_eq!(
            parse_embedding_response(&json!({"error": {"message": "model not found"}})),
            Err("embedding response error: model not found".to_string())
        );
    }
}

// --- Smart decisions dispatch (`generate_decisions_smart`) ---
//
// Native decision models (SystemOne-style) do not answer chat
// prompts: they take `{model, state, questions}` and return typed
// answers directly. [`generate_decisions_smart`] resolves the model
// exactly like [`generate_text`] (trimmed `provider/model` ref, split
// on the first `/`, [`GenerateError::NoModel`] /
// [`GenerateError::ModelNotFound`] on failure), then:
//
// - decision model on `opencode-go`: call
//   `go::GoProvider::from_env().decisions_systemone(model_id, state,
//   questions_json)` (the trait-erased `registry.get("opencode-go")`
//   provider cannot be downcast to `GoProvider`, so the check is on
//   the resolved provider id and the Go provider is built from the
//   environment, as elsewhere in this module). The reply is a JSON
//   value, so it is serialized and mapped through the same
//   [`decisions_result_from_reply`] normalization the chat path uses
//   (which also handles a spec-shaped `{"answers": [...]}` envelope).
// - anything else: the existing [`generate_decisions`] chat path.
//
// Provider failures on the native path become
// [`GenerateError::Provider`], matching `generate_decisions`.

/// Whether `model` is a native decision model. Heuristic, because
/// not every catalog source carries a reliable decision marker (the
/// live Go/OpenRouter parsers in this module tag every model `chat`):
/// true when `model_type` is `"decision"`, or the model id contains
/// `"-decision"`, or starts with `"jev-"` / `"gemini-decision"`.
/// Both `id` and `model_id` are checked for the id patterns (they
/// normally agree). Matching is case-insensitive after trimming. The
/// id patterns can false-positive on unrelated models merely named
/// e.g. `foo-decision-bar`; the explicit `type == "decision"` check
/// is the precise signal when a catalog provides it.
#[must_use]
#[allow(dead_code)]
pub fn is_decision_model(model: &ModelInfo) -> bool {
    if model.model_type.trim().eq_ignore_ascii_case("decision") {
        return true;
    }
    [&model.id, &model.model_id].iter().any(|id| {
        let id = id.trim().to_ascii_lowercase();
        id.contains("-decision") || id.starts_with("jev-") || id.starts_with("gemini-decision")
    })
}

/// Build the native SystemOne `questions` JSON array from
/// `(name, payload)` pairs: each payload is parsed as serialized
/// question JSON (what [`parse_decisions_request`] produces) and used
/// verbatim, with `name` filled in only when the object lacks one.
/// A payload that is not a JSON object (a bare instructions string, as
/// hand-built pairs may carry) falls back to
/// `{"name": name, "instructions": payload}`.
#[must_use]
#[allow(dead_code)]
fn native_decisions_questions_json(questions: &[(String, String)]) -> Value {
    let items: Vec<Value> = questions
        .iter()
        .map(|(name, payload)| match serde_json::from_str::<Value>(payload) {
            Ok(Value::Object(mut obj)) => {
                if !obj.contains_key("name") {
                    obj.insert("name".to_owned(), Value::String(name.clone()));
                }
                Value::Object(obj)
            }
            Ok(Value::String(text)) => serde_json::json!({"name": name, "instructions": text}),
            _ => serde_json::json!({"name": name, "instructions": payload}),
        })
        .collect();
    Value::Array(items)
}

/// Generate typed decisions answers, dispatching native decision
/// models on `opencode-go` to the SystemOne decisions endpoint and
/// everything else to [`generate_decisions`]; see the section notes.
/// Model resolution (and its errors) matches [`generate_text`].
#[allow(dead_code)]
pub async fn generate_decisions_smart(
    registry: &Registry,
    model_ref: &str,
    state: &str,
    questions: &[(String, String)],
) -> Result<Value, GenerateError> {
    let model_ref = model_ref.trim();
    let Some((provider_id, model_id)) = model_ref.split_once('/') else {
        return Err(GenerateError::NoModel);
    };
    let (provider_id, model_id) = (provider_id.trim(), model_id.trim());
    if provider_id.is_empty() || model_id.is_empty() {
        return Err(GenerateError::NoModel);
    }
    let Some(model) = registry.model(provider_id, model_id) else {
        return Err(GenerateError::ModelNotFound {
            providerID: provider_id.to_owned(),
            modelID: model_id.to_owned(),
        });
    };
    if !is_decision_model(&model) || provider_id != "opencode-go" {
        return generate_decisions(registry, model_ref, state, questions).await;
    }
    // Native path: mirror `generate_decisions`' question guards, which
    // the chat path would otherwise have applied.
    let provider_error = |message: String| GenerateError::Provider {
        providerID: provider_id.to_owned(),
        message,
    };
    if questions.is_empty() {
        return Err(provider_error("questions must have at least one question".into()));
    }
    let mut seen: HashSet<&str> = HashSet::new();
    for (name, _) in questions {
        if !seen.insert(name.as_str()) {
            return Err(provider_error("Decision question names must be unique".into()));
        }
    }
    let questions_json = native_decisions_questions_json(questions);
    let reply = go::GoProvider::from_env()
        .decisions_systemone(model_id, state, &questions_json)
        .await
        .map_err(|e| provider_error(e.to_string()))?;
    decisions_result_from_reply(&reply.to_string(), questions).map_err(provider_error)
}

#[cfg(test)]
mod smart_decisions_tests {
    use super::*;
    use serde_json::json;

    fn smart_model(id: &str, model_type: &str) -> ModelInfo {
        ModelInfo {
            id: id.into(),
            model_id: id.into(),
            provider_id: "opencode-go".into(),
            model_type: model_type.into(),
            family: None,
            name: id.into(),
            package: None,
            settings: json!({}).into(),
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
    fn is_decision_model_table() {
        let cases: &[(&str, &str, bool)] = &[
            // Explicit catalog type is the precise signal.
            ("plain-model", "decision", true),
            ("plain-model", "Decision", true),
            ("plain-model", " decision ", true),
            // Id-pattern heuristics.
            ("jev-1", "chat", true),
            ("jev-sonnet-decision", "chat", true),
            ("gemini-decision-2", "chat", true),
            ("foo-decision", "chat", true),
            ("foo-decision-bar", "chat", true),
            // Ordinary chat models.
            ("plain-model", "chat", false),
            ("decision-model", "chat", false),
            ("jev", "chat", false),
            ("myjev-1", "chat", false),
            ("gemini-chat", "chat", false),
            ("", "chat", false),
        ];
        for &(id, model_type, expected) in cases {
            assert_eq!(
                is_decision_model(&smart_model(id, model_type)),
                expected,
                "id={id:?} type={model_type:?}"
            );
        }
    }

    #[test]
    fn native_questions_json_parses_payloads_and_falls_back_to_instructions() {
        let questions = vec![
            ("a".to_string(), r#"{"type":"predicate","name":"a","instructions":"x"}"#.to_string()),
            ("b".to_string(), "bare instructions".to_string()),
        ];
        assert_eq!(
            native_decisions_questions_json(&questions),
            json!([
                {"type": "predicate", "name": "a", "instructions": "x"},
                {"name": "b", "instructions": "bare instructions"}
            ])
        );
    }

    #[tokio::test]
    async fn generate_decisions_smart_unknown_model_errors() {
        let registry = Registry {
            providers: vec![],
            infos: vec![],
            models: std::sync::RwLock::new(vec![]),
        };
        let questions = vec![("q1".to_string(), "{}".to_string())];

        // Unknown models error before any provider/native call, even
        // for ids that look like decision models.
        for model_id in ["jev-test", "unknown"] {
            assert_eq!(
                generate_decisions_smart(&registry, &format!("opencode-go/{model_id}"), "state", &questions).await,
                Err(GenerateError::ModelNotFound {
                    providerID: "opencode-go".into(),
                    modelID: model_id.into(),
                }),
                "model {model_id:?}"
            );
        }
        for model_ref in ["", "   ", "noslash", "opencode-go/", "/jev-test"] {
            assert_eq!(
                generate_decisions_smart(&registry, model_ref, "state", &questions).await,
                Err(GenerateError::NoModel),
                "ref {model_ref:?}"
            );
        }
    }
}

// --- Generate base-config model resolution + usage-limits wire helpers ---
//
// Upstream expectations pinned from the tests/handlers:
// - `packages/server/test/generate.test.ts` ("uses base configuration
//   without depending on process.cwd()"): global config
//   `{"model": "base/default"}` wins over project config
//   `{"model": "project/default"}`; an explicit
//   `?location[directory]=<project>` and the legacy
//   `POST /api/experimental/generate` path still resolve `base/default`
//   (parsed echoed model `{providerID: "base", model: "default"}`), and
//   `global != process.cwd()` is asserted. Cause upstream:
//   `handlers/generate.ts` pins `services` to the
//   `Location.Ref {directory: global.config}` location for every
//   generate handler, so request location and cwd never enter.
// - `packages/server/test/usage.test.ts`: success is
//   `200 {data: <UsageLimits.Info>}` (`toMatchObject({data: limits})`),
//   signed-out is `200 {data: null}`, and
//   `UsageLimits.UnavailableError{message}` is
//   `503 {message, service: "opencode"}`. Cause upstream:
//   `handlers/usage.ts` maps the error to protocol
//   `ServiceUnavailableError` (503, optional `service`) with
//   `service: "opencode"`, and success `info ?? null` under `data`
//   (plus the handler's `location` wrapper).

/// Env var naming the OpenCode Console base URL (server origin/path,
/// e.g. `https://opencode.ai/console`) for [`fetch_usage_limits_http`].
pub const CONSOLE_BASE_URL_ENV: &str = "OPENCODE_CONSOLE_BASE_URL";

/// Console budgets path appended to a console base URL (upstream
/// `readBudgets`: `{server}/api/policies/current-budgets`).
const CONSOLE_BUDGETS_PATH: &str = "/api/policies/current-budgets";

/// Upstream Console-unavailable message (usage test + `readBudgets`
/// error prefix).
const USAGE_UNAVAILABLE_MESSAGE: &str = "OpenCode Console budgets are unavailable";

/// Split a short model ref (`provider/model[#variant]`, upstream
/// `ConfigModel.Short` / `Model.Ref.parse`): split on the first `/`
/// (model ids may contain `/`), strip a valid `#variant` suffix, and
/// reject empty sides / extra `#`s.
fn split_model_short(raw: &str) -> Option<(String, String)> {
    let raw = raw.trim();
    let (provider, rest) = raw.split_once('/')?;
    let provider = provider.trim();
    let (model, variant) = match rest.split_once('#') {
        Some((model, variant)) if !variant.trim().is_empty() && !variant.contains('#') => (model, Some(variant)),
        Some(_) => return None,
        None => (rest, None),
    };
    let _ = variant;
    let model = model.trim();
    if provider.is_empty() || provider.contains('#') || model.is_empty() {
        return None;
    }
    Some((provider.to_owned(), model.to_owned()))
}

/// Non-empty trimmed string under the first present provider-ish key
/// (`providerID` preferred, then the spellings this codebase accepts).
fn provider_id_field(obj: &serde_json::Map<String, Value>) -> Option<String> {
    ["providerID", "providerId", "provider_id", "provider"].iter().find_map(|key| {
        obj.get(*key)
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|text| !text.is_empty())
            .map(ToOwned::to_owned)
    })
}

/// Non-empty trimmed string under the first present model-id-ish key
/// (`id` preferred, then `modelID`/`modelId`/`model`).
fn model_id_field(obj: &serde_json::Map<String, Value>) -> Option<String> {
    ["id", "modelID", "modelId", "model"].iter().find_map(|key| {
        obj.get(*key)
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|text| !text.is_empty())
            .map(ToOwned::to_owned)
    })
}

/// `(providerID, modelID)` from one model value: a short string ref,
/// a `Model.Ref` object (`{providerID, id}`), or an explicit config
/// selection (`{providerID, model}`). Slashes inside the model id and
/// a `#variant` suffix are handled by [`split_model_short`].
fn model_pair_from_value(value: &Value) -> Result<(String, String), String> {
    match value {
        Value::String(raw) => split_model_short(raw).ok_or_else(|| "model must be in `provider/model` form".to_owned()),
        Value::Object(obj) => {
            let (Some(provider), Some(model_id)) = (provider_id_field(obj), model_id_field(obj)) else {
                return Err("model.providerID and model.id are required".to_owned());
            };
            split_model_short(&format!("{provider}/{model_id}")).ok_or_else(|| "model.providerID and model.id are required".to_owned())
        }
        _ => Err("model must be a string `provider/model` ref or a Model.Ref object".to_owned()),
    }
}

/// Default model from a *base* config value: the latest `model` in
/// config entries (array form, upstream `Config.latest`: last
/// document whose `info.model` is set), or an object's `model` field
/// (short string, explicit selection, or a bare model id combined
/// with a sibling provider field). `default_model`/`defaultModel`
/// are accepted as aliases after `model`. `None` means no default is
/// configured; a present-but-malformed model is an `Err`.
fn config_default_model(config: &Value) -> Result<Option<(String, String)>, String> {
    match config {
        Value::Array(entries) => {
            for entry in entries.iter().rev() {
                let candidate = entry
                    .get("info")
                    .and_then(|info| info.get("model"))
                    .or_else(|| entry.get("model"))
                    .filter(|value| !value.is_null());
                if let Some(candidate) = candidate {
                    return model_pair_from_value(candidate)
                        .map(Some)
                        .map_err(|err| format!("config model: {err}"));
                }
            }
            Ok(None)
        }
        Value::Object(obj) => {
            for key in ["model", "default_model", "defaultModel"] {
                let Some(candidate) = obj.get(key).filter(|value| !value.is_null()) else {
                    continue;
                };
                if let Value::String(raw) = candidate {
                    if let Some(pair) = split_model_short(raw) {
                        return Ok(Some(pair));
                    }
                    if let Some(provider) = provider_id_field(obj) {
                        if let Some(pair) = split_model_short(&format!("{provider}/{raw}")) {
                            return Ok(Some(pair));
                        }
                    }
                    return Err("config model must be in `provider/model` form".to_owned());
                }
                return match model_pair_from_value(candidate) {
                    Ok(pair) => Ok(Some(pair)),
                    Err(err) => {
                        if let (Some(provider), Some(model_id)) = (provider_id_field(obj), candidate.as_object().and_then(model_id_field)) {
                            if let Some(pair) = split_model_short(&format!("{provider}/{model_id}")) {
                                return Ok(Some(pair));
                            }
                        }
                        Err(format!("config model: {err}"))
                    }
                };
            }
            // The value itself may be a model selection.
            if obj.contains_key("providerID") || obj.contains_key("providerId") {
                return model_pair_from_value(config)
                    .map(Some)
                    .map_err(|err| format!("config model: {err}"));
            }
            if let Some(info) = obj.get("info") {
                return config_default_model(info);
            }
            Ok(None)
        }
        _ => Ok(None),
    }
}

/// Resolve the `(providerID, modelID)` for a generate request: an
/// explicit `body.model` (Model.Ref object or `provider/model`
/// string) wins; otherwise the default model from `config`.
///
/// Pure: this reads no files, env, or `process.cwd()` — `config` must
/// already be the *base* configuration value (e.g.
/// `config::load(&server_directory).raw`, or normalized config
/// entries for the base dir via `config::config_documents`). Passing
/// the request-location/project config instead would reintroduce the
/// cwd/location dependence the upstream test pins against; see the
/// section notes. A present-but-malformed explicit model is an
/// `Err` (no silent config fallback); with `body.model` absent and
/// no config default, the error is upstream's exact
/// `"No model specified and no supported model is available"`.
pub fn generate_request_model(config: &Value, body: &Value) -> Result<(String, String), String> {
    if let Some(model) = body.get("model").filter(|value| !value.is_null()) {
        return model_pair_from_value(model);
    }
    match config_default_model(config)? {
        Some(pair) => Ok(pair),
        None => Err("No model specified and no supported model is available".to_owned()),
    }
}

/// Usage-limits success wire half: `{"data": limits}` (upstream
/// `handlers/usage.ts` maps `get()` as `info ?? null` under `data`).
/// Pass `Value::Null` for the signed-out case to get
/// `{"data": null}`. Production handlers that emit the located
/// envelope add `location` around this `data` (existing
/// `located(dir, data)`); the helper intentionally carries no
/// location of its own.
#[must_use]
#[allow(dead_code)]
pub fn usage_limits_wire(limits: &Value) -> Value {
    serde_json::json!({"data": limits.clone()})
}

/// Usage-limits unavailable wire: `(503, body)` where body is exactly
/// `{_tag: "ServiceUnavailableError", message, service: "opencode"}`
/// (upstream `handlers/usage.ts` + protocol `ServiceUnavailableError`,
/// httpApiStatus 503). This is a bare error body — handlers must not
/// wrap it in the success `location` envelope. An empty/blank
/// `message` falls back to `"OpenCode Console budgets are unavailable"`.
#[must_use]
pub fn usage_unavailable_wire(message: &str) -> (u16, Value) {
    let message = message.trim();
    let message = if message.is_empty() { USAGE_UNAVAILABLE_MESSAGE } else { message };
    (
        503,
        crate::types::err_body("ServiceUnavailableError", message, vec![("service", serde_json::json!("opencode"))]),
    )
}

/// Failure mode of [`fetch_usage_limits_http`]: Console usage limits
/// could not be provided. Handlers map it through
/// [`usage_unavailable_wire`] (503).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum UsageLimitsFetchError {
    /// Console budgets/usage unavailable (no base URL/credential, or
    /// the console request failed); `message` is wire-ready.
    Unavailable { message: String },
}

impl UsageLimitsFetchError {
    /// Wire-ready unavailable message.
    #[must_use]
    pub fn message(&self) -> &str {
        match self {
            Self::Unavailable { message } => message,
        }
    }

    fn unavailable(message: String) -> Self {
        Self::Unavailable { message }
    }
}

impl std::fmt::Display for UsageLimitsFetchError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.message())
    }
}

impl std::error::Error for UsageLimitsFetchError {}

/// Console base URL resolution: first non-blank of `explicit`, then
/// `env_value` (the caller supplies `std::env::var(CONSOLE_BASE_URL_ENV)`),
/// trailing slashes trimmed. Pure.
#[must_use]
pub fn console_base_url(explicit: Option<&str>, env_value: Option<&str>) -> Option<String> {
    for value in [explicit, env_value].into_iter().flatten() {
        let trimmed = value.trim().trim_end_matches('/');
        if !trimmed.is_empty() {
            return Some(trimmed.to_owned());
        }
    }
    None
}

fn console_budgets_url(base: &str) -> String {
    let trimmed = base.trim().trim_end_matches('/');
    if trimmed.ends_with(CONSOLE_BUDGETS_PATH) {
        trimmed.to_owned()
    } else {
        format!("{trimmed}{CONSOLE_BUDGETS_PATH}")
    }
}

/// One Console budget (`GET /api/policies/current-budgets` entry) as a
/// `UsageLimits.Budget`; `None` for entries missing required fields.
fn console_budget_wire(raw: &Value) -> Option<Value> {
    let id = raw.get("ruleID").or_else(|| raw.get("id"))?.as_str()?.trim();
    if id.is_empty() {
        return None;
    }
    let limit = raw
        .get("limitDollars")
        .or_else(|| raw.get("limit"))?
        .as_f64()
        .filter(|n| n.is_finite())?;
    let spent = raw
        .get("spentDollars")
        .or_else(|| raw.get("spent"))?
        .as_f64()
        .filter(|n| n.is_finite())?;
    let scope = raw.get("scope")?.as_str().filter(|s| matches!(*s, "each" | "combined"))?;
    let per = raw.get("per")?.as_str().filter(|s| matches!(*s, "set" | "model"))?;
    let coverage = raw.get("coverage")?.as_str().filter(|s| matches!(*s, "all" | "models"))?;
    let models: Vec<Value> = raw.get("models").and_then(Value::as_array).map_or_else(Vec::new, |items| {
        items
            .iter()
            .filter_map(|item| {
                let provider_id = item.get("providerID")?.as_str()?;
                let model_id = item.get("modelID")?.as_str()?;
                let name = item.get("name")?.as_str()?;
                let mut model = serde_json::json!({"providerID": provider_id, "modelID": model_id, "name": name});
                if let Some(spent) = item
                    .get("spentDollars")
                    .or_else(|| item.get("spent"))
                    .and_then(Value::as_f64)
                    .filter(|n| n.is_finite())
                {
                    model["spent"] = json_number(spent);
                }
                Some(model)
            })
            .collect()
    });
    let vendors: Vec<Value> = raw.get("vendors").and_then(Value::as_array).map_or_else(Vec::new, |items| {
        items
            .iter()
            .filter_map(|item| {
                item.as_str()
                    .or_else(|| item.get("name").and_then(Value::as_str))
                    .or_else(|| item.get("id").and_then(Value::as_str))
                    .filter(|name| !name.trim().is_empty())
                    .map(|name| Value::String(name.to_owned()))
            })
            .collect()
    });
    let mut budget = serde_json::json!({
        "id": id,
        "limit": json_number(limit),
        "spent": json_number(spent),
        "scope": scope,
        "per": per,
        "coverage": coverage,
        "models": models,
        "vendors": vendors,
        "picked": raw.get("picked").and_then(Value::as_bool).unwrap_or(false),
        "shared": raw.get("shared").and_then(Value::as_bool).unwrap_or(false),
        "resetsAt": raw.get("resetsAt").map_or(0, resets_at_ms),
    });
    if let Some(minimum) = raw.get("inputPriceAtLeast").and_then(Value::as_f64).filter(|n| n.is_finite()) {
        budget["inputPriceAtLeast"] = json_number(minimum);
    }
    Some(budget)
}

/// Fetch Console usage limits over HTTP (design stub): `GET
/// {base}/api/policies/current-budgets` with a bearer `token`, where
/// `base` resolves via [`console_base_url`] from `base_url` or the
/// [`CONSOLE_BASE_URL_ENV`] env var. With no console base URL (param
/// and env both blank) or no token, returns
/// [`UsageLimitsFetchError::Unavailable`] *without any network call*
/// — handlers must map "not signed in" (no credential at all) to
/// `200 {"data": null}` before calling this, and reserve the 503
/// unavailable wire for "signed in but Console can't provide limits".
///
/// An array response maps each entry through
/// `UsageLimits.Budget` shaping (malformed entries skipped); an
/// already-shaped `Info` object and a Go-shaped usage payload are
/// passed through ([`usage_limits_from_go`]). Limitation: this stub
/// has no workspace credential metadata, so array responses carry an
/// empty `workspace {id: "", usageURL: ""}` (as [`empty_usage_limits`]
/// does) — a caller with credential metadata should overlay the real
/// workspace. HTTP failures become `Unavailable` with upstream's
/// `"OpenCode Console budgets are unavailable: …"` prefix (the token
/// is never in the message); a 403 yields empty budgets, mirroring
/// upstream `readBudgets`. Callers should bound the call (upstream
/// uses 15s for the whole get).
///
/// # Errors
/// Returns [`UsageLimitsFetchError::Unavailable`] (never a network
/// error type) for the no-base/no-token gates and for transport,
/// HTTP-status, JSON-parse, and unexpected-shape failures.
pub async fn fetch_usage_limits_http(
    client: &reqwest::Client,
    base_url: Option<&str>,
    token: Option<&str>,
) -> Result<Value, UsageLimitsFetchError> {
    let env_base = std::env::var(CONSOLE_BASE_URL_ENV).ok();
    let Some(base) = console_base_url(base_url, env_base.as_deref()) else {
        return Err(UsageLimitsFetchError::unavailable(USAGE_UNAVAILABLE_MESSAGE.to_owned()));
    };
    let Some(token) = token.map(str::trim).filter(|token| !token.is_empty()) else {
        return Err(UsageLimitsFetchError::unavailable(USAGE_UNAVAILABLE_MESSAGE.to_owned()));
    };
    let url = console_budgets_url(&base);
    let response = client
        .get(&url)
        .bearer_auth(token)
        .header("Accept", "application/json")
        .send()
        .await
        .map_err(|err| UsageLimitsFetchError::unavailable(format!("{USAGE_UNAVAILABLE_MESSAGE}: {err}")))?;
    let status = response.status();
    if status.as_u16() == 403 {
        return Ok(empty_usage_limits());
    }
    if !status.is_success() {
        let text: String = response.text().await.unwrap_or_default().chars().take(512).collect();
        let text = text.trim();
        return Err(UsageLimitsFetchError::unavailable(if text.is_empty() {
            format!("{USAGE_UNAVAILABLE_MESSAGE}: {status}")
        } else {
            format!("{USAGE_UNAVAILABLE_MESSAGE}: {status}: {text}")
        }));
    }
    let value: Value = response
        .json()
        .await
        .map_err(|err| UsageLimitsFetchError::unavailable(format!("{USAGE_UNAVAILABLE_MESSAGE}: {err}")))?;
    match &value {
        Value::Array(items) => Ok(serde_json::json!({
            "workspace": {"id": "", "usageURL": ""},
            "budgets": items.iter().filter_map(console_budget_wire).collect::<Vec<_>>(),
        })),
        Value::Object(obj) if obj.contains_key("workspace") && obj.contains_key("budgets") => Ok(value.clone()),
        Value::Object(_)
            if value.get("usage").is_some() || ["rolling", "weekly", "monthly"].iter().any(|key| value.get(*key).is_some()) =>
        {
            Ok(usage_limits_from_go(&value))
        }
        _ => Err(UsageLimitsFetchError::unavailable(format!(
            "{USAGE_UNAVAILABLE_MESSAGE}: unexpected console response shape"
        ))),
    }
}

#[cfg(test)]
mod generate_usage_wire_tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn generate_request_model_explicit_body_model_wins_over_base_config() {
        let config = json!({"model": "base/default"});
        // Model.Ref object (upstream payload shape).
        assert_eq!(
            generate_request_model(
                &config,
                &json!({"model": {"providerID": "openai", "id": "gpt-test"}, "prompt": "hi"})
            ),
            Ok(("openai".to_string(), "gpt-test".to_string()))
        );
        // Short string ref; variant suffix stripped, slashes in the
        // model id survive (first `/` split).
        assert_eq!(
            generate_request_model(&config, &json!({"model": "openai/gpt-test#high"})),
            Ok(("openai".to_string(), "gpt-test".to_string()))
        );
        assert_eq!(
            generate_request_model(&config, &json!({"model": "openrouter/openai/tts-1"})),
            Ok(("openrouter".to_string(), "openai/tts-1".to_string()))
        );
    }

    #[test]
    fn generate_request_model_falls_back_to_passed_base_config_only() {
        // The upstream cwd case: body carries only the prompt, so the
        // passed-in base config alone decides (`base/default`, never a
        // project/cwd `project/default` — this helper cannot read
        // either).
        let body = json!({"prompt": "hello"});
        assert_eq!(
            generate_request_model(&json!({"model": "base/default"}), &body),
            Ok(("base".to_string(), "default".to_string()))
        );
        // Normalized selection object (config_documents `info.model`).
        assert_eq!(
            generate_request_model(&json!({"model": {"providerID": "base", "model": "default"}}), &body),
            Ok(("base".to_string(), "default".to_string()))
        );
        // Bare model id + sibling provider field, and the value itself
        // being a selection.
        assert_eq!(
            generate_request_model(&json!({"model": "default", "providerID": "base"}), &body),
            Ok(("base".to_string(), "default".to_string()))
        );
        assert_eq!(
            generate_request_model(&json!({"providerID": "base", "id": "default"}), &body),
            Ok(("base".to_string(), "default".to_string()))
        );
        // Entries array: latest document wins (upstream Config.latest);
        // directory entries are skipped.
        assert_eq!(
            generate_request_model(
                &json!([
                    {"type": "document", "info": {"model": {"providerID": "base", "model": "default"}}},
                    {"type": "directory", "path": "/elsewhere"},
                ]),
                &body
            ),
            Ok(("base".to_string(), "default".to_string()))
        );
        assert_eq!(
            generate_request_model(
                &json!([
                    {"type": "document", "info": {"model": "base/default"}},
                    {"type": "document", "info": {"model": "later/model"}},
                ]),
                &body
            ),
            Ok(("later".to_string(), "model".to_string()))
        );
    }

    #[test]
    fn generate_request_model_rejects_malformed_and_missing_models() {
        let config = json!({"model": "base/default"});
        // No model anywhere: exact upstream unavailable message.
        assert_eq!(
            generate_request_model(&json!({}), &json!({"prompt": "hello"})),
            Err("No model specified and no supported model is available".to_string())
        );
        assert_eq!(
            generate_request_model(&Value::Null, &json!({"prompt": "hello"})),
            Err("No model specified and no supported model is available".to_string())
        );
        // Present-but-malformed explicit models error (no config fallback).
        for (body, message) in [
            (
                json!({"model": {"providerID": "openai"}}),
                "model.providerID and model.id are required",
            ),
            (
                json!({"model": {"providerID": "  ", "id": "x"}}),
                "model.providerID and model.id are required",
            ),
            (json!({"model": "noslash"}), "model must be in `provider/model` form"),
            (json!({"model": "openai/"}), "model must be in `provider/model` form"),
            (
                json!({"model": 42}),
                "model must be a string `provider/model` ref or a Model.Ref object",
            ),
        ] {
            assert_eq!(generate_request_model(&config, &body), Err(message.to_string()), "input: {body}");
        }
        // Malformed config default is reported as a config error.
        assert_eq!(
            generate_request_model(&json!({"model": "noslash"}), &json!({"prompt": "hi"})),
            Err("config model must be in `provider/model` form".to_string())
        );
    }

    #[test]
    fn usage_limits_wire_wraps_data_and_null() {
        // Exact upstream usage.test.ts fixture (limits :45-62).
        let limits = json!({
            "workspace": {"id": "wrk_anomaly", "usageURL": "https://opencode.ai/console/wrk_anomaly/activity/overview"},
            "budgets": [{
                "id": "rule_monthly", "limit": 50, "spent": 12.5, "scope": "each", "per": "set",
                "coverage": "all", "models": [], "vendors": [], "picked": false, "shared": false,
                "resetsAt": 1793491200000_i64,
            }],
        });
        assert_eq!(usage_limits_wire(&limits), json!({"data": limits}));
        // Signed-out: `get()` undefined -> `info ?? null`.
        assert_eq!(usage_limits_wire(&Value::Null), json!({"data": null}));
    }

    #[test]
    fn usage_unavailable_wire_is_503_service_unavailable_opencode() {
        // Exact upstream usage.test.ts expectation (:85-86).
        assert_eq!(
            usage_unavailable_wire("OpenCode Console budgets are unavailable"),
            (
                503,
                json!({"_tag": "ServiceUnavailableError", "message": "OpenCode Console budgets are unavailable", "service": "opencode"})
            )
        );
        // Blank messages fall back to the upstream default message.
        assert_eq!(
            usage_unavailable_wire("  "),
            (
                503,
                json!({"_tag": "ServiceUnavailableError", "message": "OpenCode Console budgets are unavailable", "service": "opencode"})
            )
        );
    }

    #[test]
    fn console_base_url_prefers_explicit_then_env_and_trims() {
        assert_eq!(
            console_base_url(Some("https://opencode.ai/console/"), Some("https://env.test/console")),
            Some("https://opencode.ai/console".to_string())
        );
        assert_eq!(
            console_base_url(None, Some(" https://env.test/console/ ")),
            Some("https://env.test/console".to_string())
        );
        assert_eq!(console_base_url(Some("  "), Some("")), None);
        assert_eq!(console_base_url(None, None), None);
        assert_eq!(
            console_budgets_url("https://opencode.ai/console/"),
            "https://opencode.ai/console/api/policies/current-budgets"
        );
        assert_eq!(
            console_budgets_url("https://opencode.ai/console/api/policies/current-budgets"),
            "https://opencode.ai/console/api/policies/current-budgets"
        );
    }

    #[test]
    fn console_budget_wire_maps_upstream_budget_shape() {
        let raw = json!({
            "ruleID": "rule_monthly", "limitDollars": 50, "spentDollars": 12.5, "scope": "each", "per": "set",
            "coverage": "all",
            "models": [
                {"providerID": "openai", "modelID": "gpt-test", "name": "GPT Test", "spentDollars": 3},
                {"providerID": "openai"},
            ],
            "vendors": [{"id": "v1", "name": "OpenAI"}, "Anthropic"],
            "picked": false, "shared": false, "resetsAt": "2026-09-02T15:00:00Z",
        });
        assert_eq!(
            console_budget_wire(&raw),
            Some(json!({
                "id": "rule_monthly", "limit": 50, "spent": 12.5, "scope": "each", "per": "set", "coverage": "all",
                "models": [{"providerID": "openai", "modelID": "gpt-test", "name": "GPT Test", "spent": 3}],
                "vendors": ["OpenAI", "Anthropic"], "picked": false, "shared": false,
                "resetsAt": 1_788_361_200_000_i64,
            }))
        );
        assert_eq!(console_budget_wire(&json!({"ruleID": "x"})), None);
    }

    #[tokio::test]
    async fn fetch_usage_limits_http_unavailable_without_base_or_token() {
        let client = crate::http_client();
        let expected = Err(UsageLimitsFetchError::Unavailable {
            message: USAGE_UNAVAILABLE_MESSAGE.to_owned(),
        });
        // No console base URL (param blank; env unset in practice — if
        // the runner sets it, the missing-token gate still returns
        // the same Unavailable before any network call) and no token.
        assert_eq!(fetch_usage_limits_http(&client, None, None).await, expected);
        // Base present but blank/missing token: same gate, no network.
        assert_eq!(
            fetch_usage_limits_http(&client, Some("https://opencode.ai/console"), None).await,
            expected
        );
        assert_eq!(
            fetch_usage_limits_http(&client, Some("https://opencode.ai/console"), Some("  ")).await,
            expected
        );
        assert_eq!(expected.expect_err("unavailable").message(), USAGE_UNAVAILABLE_MESSAGE);
    }
}

// --- W3C trace-context propagation (`traceparent`/`tracestate`) ---
//
// Upstream `request-tracing.test.ts:21-50`: Effect `HttpMiddleware.tracer`
// creates one server span per request, ignoring any ambient parent
// (`withoutParentSpan`, `packages/util/src/observability/tracing.ts:4-9`)
// and continuing an inbound `traceparent` header (traceId
// `1111…`, parent spanId `2222…`). The Rust server has no tracer or
// span surface to assert over HTTP (see
// `tests/official_experimental.rs::request_tracing_ignored`), so the
// wire-feasible subset is propagation: echo an inbound trace context
// on outbound provider requests so the downstream provider sees the
// same trace. Threading: HTTP handlers compute these pairs and pass
// them through `Provider::stream_chat`'s `trace_headers` param (via
// `Engine::run_prompt_with_trace` / `generate_text_traced`); the
// `go.rs`/`openrouter.rs` impls deduplicate against `model.headers`
// (Go replaces via `push_header`; OpenRouter skips the trace pair).
// Semantics: fixed output order `traceparent` then `tracestate`;
// first value only (W3C forbids multiple `traceparent` headers);
// values trimmed; absent/blank/non-visible-ASCII values dropped;
// outbound names are the lowercase wire names.

/// Echo inbound W3C `traceparent`/`tracestate` headers from `incoming`
/// as `(name, value)` pairs for an outbound provider request, in that
/// fixed order. Lookup is case-insensitive (via [`axum::http::HeaderMap`]);
/// see the section notes above for the drop/trim rules.
#[must_use]
pub fn traceparent_headers(incoming: &axum::http::HeaderMap) -> Vec<(String, String)> {
    let mut headers = Vec::new();
    for name in ["traceparent", "tracestate"] {
        if let Some(value) = incoming
            .get(name)
            .and_then(|value| value.to_str().ok())
            .map(str::trim)
            .filter(|value| !value.is_empty())
        {
            headers.push((name.to_owned(), value.to_owned()));
        }
    }
    headers
}

#[cfg(test)]
mod traceparent_headers_tests {
    use super::*;
    use axum::http::{HeaderMap, HeaderValue};

    fn incoming(pairs: &[(&str, &str)]) -> HeaderMap {
        let mut map = HeaderMap::new();
        for (name, value) in pairs {
            map.insert(
                axum::http::HeaderName::try_from(*name).unwrap(),
                HeaderValue::try_from((*value).to_owned()).unwrap(),
            );
        }
        map
    }

    #[test]
    fn traceparent_headers_empty_and_unrelated_incoming() {
        assert!(traceparent_headers(&HeaderMap::new()).is_empty());
        assert!(traceparent_headers(&incoming(&[("authorization", "Bearer x"), ("x-request-id", "r1")])).is_empty());
    }

    #[test]
    fn traceparent_headers_echoes_both_fixed_order_case_insensitive() {
        // Upstream fixture value (`request-tracing.test.ts:38`); inserted
        // tracestate-first with mixed case, echoed traceparent-first.
        let headers = traceparent_headers(&incoming(&[
            ("TRACESTATE", "vendor=value"),
            ("Traceparent", "00-11111111111111111111111111111111-2222222222222222-01"),
        ]));
        assert_eq!(
            headers,
            vec![
                (
                    "traceparent".to_string(),
                    "00-11111111111111111111111111111111-2222222222222222-01".to_string()
                ),
                ("tracestate".to_string(), "vendor=value".to_string()),
            ]
        );
    }

    #[test]
    fn traceparent_headers_single_and_blank_values() {
        assert_eq!(
            traceparent_headers(&incoming(&[("traceparent", "00-aaa-01")])),
            vec![("traceparent".to_string(), "00-aaa-01".to_string())]
        );
        assert_eq!(
            traceparent_headers(&incoming(&[("tracestate", "vendor=value")])),
            vec![("tracestate".to_string(), "vendor=value".to_string())]
        );
        // Blank values are dropped, never echoed as empty headers.
        assert_eq!(
            traceparent_headers(&incoming(&[("traceparent", ""), ("tracestate", "vendor=value")])),
            vec![("tracestate".to_string(), "vendor=value".to_string())]
        );
    }
}

#[cfg(test)]
mod retry_tests {
    use super::*;
    use reqwest::header::{HeaderMap, HeaderValue};
    use std::time::Duration;

    fn make_policy(max_retries: u8, base_delay_ms: u64) -> RetryPolicy {
        RetryPolicy {
            max_retries,
            base_delay_ms,
        }
    }

    fn headers(pairs: &[(&str, &str)]) -> HeaderMap {
        let mut map = HeaderMap::new();
        for (name, value) in pairs {
            map.insert(
                reqwest::header::HeaderName::try_from(*name).expect("header name"),
                HeaderValue::try_from(*value).expect("header value"),
            );
        }
        map
    }

    #[test]
    fn retry_delay_doubles_from_base_and_stops_when_exhausted() {
        // max_retries counts extra sends: attempts 0 and 1 are allowed here,
        // attempt 2 asks for a third retry and gets none.
        let policy = make_policy(2, 250);
        assert_eq!(retry_delay(0, None, &policy), Some(Duration::from_millis(250)));
        assert_eq!(retry_delay(1, None, &policy), Some(Duration::from_millis(500)));
        assert_eq!(retry_delay(2, None, &policy), None);
        assert_eq!(retry_delay(250, None, &policy), None);
        // Zero retries means the initial send stands alone.
        assert_eq!(retry_delay(0, None, &make_policy(0, 250)), None);
        // A zero base delay stays non-blocking (used by tests).
        assert_eq!(retry_delay(0, None, &make_policy(3, 0)), Some(Duration::ZERO));
    }

    #[test]
    fn retry_delay_honors_retry_after_as_minimum_and_caps_at_30s() {
        let policy = make_policy(6, 100);
        // Provider asks for longer than the exponential backoff.
        assert_eq!(retry_delay(0, Some(2_000), &policy), Some(Duration::from_millis(2_000)));
        assert_eq!(retry_delay(1, Some(2_000), &policy), Some(Duration::from_millis(2_000)));
        // Provider asks for less: the exponential gap wins, as upstream.
        assert_eq!(retry_delay(0, Some(25), &policy), Some(Duration::from_millis(100)));
        assert_eq!(retry_delay(2, Some(0), &policy), Some(Duration::from_millis(400)));
        // Both a hostile retry-after and long backoff stop at the cap.
        assert_eq!(retry_delay(0, Some(u64::MAX), &policy), Some(Duration::from_millis(30_000)));
        let long = make_policy(255, 1_000);
        assert_eq!(retry_delay(8, None, &long), Some(Duration::from_millis(30_000)));
        // The high-shift path must not overflow.
        assert_eq!(retry_delay(254, None, &long), Some(Duration::from_millis(30_000)));
    }

    #[test]
    fn retry_after_ms_parses_milliseconds_seconds_and_http_dates() {
        assert_eq!(retry_after_ms(&headers(&[("retry-after", "2")])), Some(2_000));
        assert_eq!(retry_after_ms(&headers(&[("retry-after", "0")])), Some(0));
        assert_eq!(retry_after_ms(&headers(&[("retry-after", " 1.5 ")])), Some(1_500));
        // `retry-after-ms` wins over `retry-after`, as upstream.
        assert_eq!(
            retry_after_ms(&headers(&[("retry-after", "9"), ("retry-after-ms", "750")])),
            Some(750)
        );
        // Invalid values fall through to no hint.
        assert_eq!(retry_after_ms(&headers(&[("retry-after", "soon")])), None);
        assert_eq!(retry_after_ms(&headers(&[("retry-after", "-1")])), None);
        assert_eq!(retry_after_ms(&HeaderMap::new()), None);
    }

    #[test]
    fn retry_after_ms_parses_http_dates() {
        // Exact upstream fixture date (IMF-fixdate).
        let past = headers(&[("retry-after", "Sun, 06 Nov 1994 08:49:37 GMT")]);
        assert_eq!(retry_after_ms(&past), Some(0));
        assert_eq!(http_date_to_epoch_ms("Sun, 06 Nov 1994 08:49:37 GMT"), Some(784_111_777_000));
        // Obsolete RFC 850 and asctime forms are accepted too.
        assert_eq!(http_date_to_epoch_ms("Sunday, 06-Nov-94 08:49:37 GMT"), Some(784_111_777_000));
        assert_eq!(http_date_to_epoch_ms("Sun Nov  6 08:49:37 1994"), Some(784_111_777_000));
        // A future date yields a positive delay; a malformed one yields none.
        assert!(retry_after_ms(&headers(&[("retry-after", "Wed, 21 Oct 2099 07:28:00 GMT")])).unwrap() > 0);
        assert_eq!(http_date_to_epoch_ms("Sun, 06 Xxx 1994 08:49:37 GMT"), None);
        assert_eq!(http_date_to_epoch_ms("Sun, 06 Nov 1994 25:49:37 GMT"), None);
    }

    #[test]
    fn retryable_statuses_cover_408_429_and_5xx_only() {
        for status in [408, 429, 500, 502, 503, 504, 529] {
            assert!(
                is_retryable_status(reqwest::StatusCode::from_u16(status).expect("status")),
                "{status}"
            );
        }
        for status in [200, 201, 400, 401, 403, 404, 409, 422] {
            assert!(
                !is_retryable_status(reqwest::StatusCode::from_u16(status).expect("status")),
                "{status}"
            );
        }
    }

    #[test]
    fn retry_max_env_values_parse_and_fall_back() {
        assert_eq!(parse_retry_max("0"), Some(0));
        assert_eq!(parse_retry_max(" 7 "), Some(7));
        assert_eq!(parse_retry_max("255"), Some(255));
        assert_eq!(parse_retry_max("256"), None);
        assert_eq!(parse_retry_max("-1"), None);
        assert_eq!(parse_retry_max(""), None);
        assert_eq!(parse_retry_max("many"), None);
        // The built-in default matches the documented upstream-ish budget.
        assert_eq!(RetryPolicy::default().max_retries, DEFAULT_RETRY_MAX);
        assert_eq!(DEFAULT_RETRY_MAX, 2);
        assert_eq!(RETRY_MAX_ENV, "OPENCODE_RUST_RETRY_MAX");
    }
}

#[cfg(test)]
mod json_body_tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn sse_chunk_buffer_preserves_utf8_split_across_chunks() {
        let bytes = "data: {\"choices\":[{\"delta\":{\"content\":\"é日\"}}]}\n".as_bytes();
        let split = bytes.iter().position(|b| *b == 0xC3).expect("multibyte lead");
        let mut buf = Vec::new();
        assert!(super::push_sse_chunk(&mut buf, &bytes[..=split]));
        assert!(super::take_complete_sse_lines(&mut buf).is_empty());
        assert!(super::push_sse_chunk(&mut buf, &bytes[split + 1..]));
        let line = super::take_complete_sse_lines(&mut buf);
        assert!(line.contains("é日"), "decoded line: {line:?}");
        assert!(!line.contains('\u{FFFD}'));
    }

    #[test]
    fn serialize_json_chunks_matches_compact_json_and_splits_large_bodies() {
        let value = json!({
            "a": "quote\"slash\\newline\n\u{0001}é",
            "big": "A".repeat(200_000),
            "arr": [1, true, null, {"x": "y"}],
        });
        let expected = serde_json::to_vec(&value).expect("reference json");
        let body = serialize_json_chunks(value).expect("chunked json");
        assert_eq!(body.len(), expected.len());
        assert_eq!(body.concat(), expected);
        let small = serialize_json_chunks(json!({})).expect("empty object");
        assert_eq!(small.len(), 2);
        assert_eq!(small.concat(), b"{}");
    }
}

#[cfg(test)]
mod new_provider_tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn builtin_provider_infos_include_vercel_and_refuseless() {
        let infos = provider_infos();
        let vercel = infos.iter().find(|info| info.id == "vercel").expect("vercel provider info");
        assert_eq!(vercel.name, "Vercel AI Gateway");
        assert_eq!(vercel.integration_id.as_deref(), Some("vercel"));
        assert_eq!(vercel.activation.as_deref(), Some("auto"));
        assert_eq!(vercel.package.as_deref(), Some("@opencode/ai/providers/vercel-ai-gateway"));
        assert_eq!(vercel.settings["baseURL"], json!("https://ai-gateway.vercel.sh/v1"));

        let refuseless = infos.iter().find(|info| info.id == "refuseless").expect("refuseless provider info");
        assert_eq!(refuseless.name, "Refuseless");
        assert_eq!(refuseless.integration_id.as_deref(), Some("refuseless"));
        assert_eq!(refuseless.activation.as_deref(), Some("auto"));
        assert_eq!(refuseless.package.as_deref(), Some("@opencode/ai/providers/openai-compatible"));
        assert_eq!(refuseless.settings["baseURL"], json!("https://api.refuseless.com/v1"));
    }

    #[test]
    fn legacy_vercel_config_info_matches_native_provider_shape() {
        let infos = config_provider_infos(&json!({
            "provider": {
                "vercel": {
                    "npm": "@ai-sdk/gateway",
                    "options": {"apiKey": "vck_test"}
                }
            }
        }));
        assert_eq!(infos.len(), 1);
        let info = &infos[0];
        assert_eq!(info.id, "vercel");
        assert_eq!(info.name, "Vercel AI Gateway");
        assert_eq!(info.integration_id.as_deref(), Some("vercel"));
        assert_eq!(info.activation.as_deref(), Some("enabled"));
        assert_eq!(info.package.as_deref(), Some("@opencode/ai/providers/vercel-ai-gateway"));
        assert_eq!(
            info.settings,
            json!({
                "apiKey": "vck_test",
                "baseURL": "https://ai-gateway.vercel.sh/v1"
            })
        );
    }

    #[test]
    fn legacy_refuseless_config_info_merges_builtin_defaults() {
        let infos = config_provider_infos(&json!({
            "provider": {
                "refuseless": {
                    "npm": "@ai-sdk/openai-compatible",
                    "options": {
                        "apiKey": "ref_test",
                        "baseURL": "http://127.0.0.1:9/v1"
                    }
                }
            }
        }));
        assert_eq!(infos.len(), 1);
        let info = &infos[0];
        assert_eq!(info.id, "refuseless");
        assert_eq!(info.name, "Refuseless");
        assert_eq!(info.integration_id.as_deref(), Some("refuseless"));
        assert_eq!(info.activation.as_deref(), Some("enabled"));
        assert_eq!(info.package.as_deref(), Some("@opencode/ai/providers/openai-compatible"));
        assert_eq!(
            info.settings,
            json!({
                "apiKey": "ref_test",
                "baseURL": "http://127.0.0.1:9/v1",
                "provider": "refuseless"
            })
        );
    }

    #[test]
    fn builtin_provider_info_matches_case_insensitively_and_aliases() {
        let upper = builtin_provider_info("Vercel").expect("vercel uppercase");
        assert_eq!(upper.id, "Vercel");
        assert_eq!(upper.name, "Vercel AI Gateway");
        assert_eq!(upper.integration_id.as_deref(), Some("vercel"));
        let alias = builtin_provider_info("vercel-ai-gateway").expect("vercel alias");
        assert_eq!(alias.name, "Vercel AI Gateway");
        assert_eq!(alias.package.as_deref(), Some("@opencode/ai/providers/vercel-ai-gateway"));
        let mixed = builtin_provider_info("Refuseless").expect("refuseless mixed case");
        assert_eq!(mixed.name, "Refuseless");
        assert_eq!(mixed.integration_id.as_deref(), Some("refuseless"));
    }

    #[test]
    fn pdf_mime_modality_matches_application_pdf_capabilities() {
        let mut model = ModelInfo {
            id: "pdf-model".into(),
            model_id: "pdf-model".into(),
            provider_id: "custom".into(),
            model_type: "chat".into(),
            family: None,
            name: "PDF Model".into(),
            package: None,
            settings: json!({}).into(),
            headers: std::collections::BTreeMap::new().into(),
            capabilities: json!({"tools": true, "input": ["text", "application/pdf"]}).into(),
            variants: Arc::from([]),
            cost: None,
            limit: None,
            enabled: true,
            status: None,
        };
        let mut messages = vec![ChatMessage {
            role: "user".into(),
            content: Some(json!([{
                "type": "file",
                "uri": "data:application/pdf;base64,JVBERi0xLjc=",
                "mime": "application/pdf",
                "name": "brief.pdf"
            }])),
            tool_calls: None,
            tool_call_id: None,
            name: None,
        }];
        filter_unsupported_media(&mut messages, &model);
        let part = &messages[0].content.as_ref().unwrap()[0];
        assert_eq!(part["type"], "file", "supported PDF must not be replaced: {part}");
        assert!(model_supports_media(&model, "application/pdf", "pdf"));
        assert!(!model_supports_media(&model, "image/png", "image"));
        model.capabilities = json!({"tools": true, "input": ["text", "image"]}).into();
        assert!(!model_supports_media(&model, "application/pdf", "pdf"));
        assert!(model_supports_media(&model, "image/jpeg", "image"));
    }

    #[test]
    fn anthropic_body_translates_reasoning_effort_and_budget() {
        let mut model = ModelInfo {
            id: "claude".into(),
            model_id: "claude-sonnet-5".into(),
            provider_id: "custom".into(),
            model_type: "chat".into(),
            family: None,
            name: "Claude".into(),
            package: None,
            settings: json!({"reasoning": {"effort": "high"}, "reasoning_effort": "high"}).into(),
            headers: std::collections::BTreeMap::new().into(),
            capabilities: json!({"tools": true}).into(),
            variants: Arc::from([]),
            cost: None,
            limit: Some(json!({"output": 4096}).into()),
            enabled: true,
            status: None,
        };
        let messages = [ChatMessage::text("user", "hi")];
        let body = config_provider::build_anthropic_body(&model, &messages, &[]).expect("body");
        assert!(body.get("reasoning").is_none(), "reasoning must not leak: {body}");
        assert!(body.get("reasoning_effort").is_none(), "reasoning_effort must not leak: {body}");
        assert_eq!(body["output_config"], json!({"effort": "high"}));
        model.settings = json!({"reasoning": {"effort": "max", "budget_tokens": 2048}}).into();
        let body = config_provider::build_anthropic_body(&model, &messages, &[]).expect("body");
        assert_eq!(body["thinking"], json!({"type": "enabled", "budget_tokens": 2048}));
        assert!(body.get("output_config").is_none());
        assert!(body.get("reasoning").is_none());
        model.settings = json!({"reasoning": {"effort": "none"}}).into();
        let body = config_provider::build_anthropic_body(&model, &messages, &[]).expect("body");
        assert!(body.get("output_config").is_none());
        assert!(body.get("reasoning").is_none());
    }

    #[test]
    fn build_registry_registers_vercel_and_refuseless_dispatch() {
        let registry = build_registry();
        assert!(registry.get("vercel").is_some(), "vercel provider registered");
        assert!(registry.get("refuseless").is_some(), "refuseless provider registered");
        assert!(registry.model("vercel", "zai/glm-5.3").is_some());
        assert!(registry.model("refuseless", "glm-5.3-abliterated").is_some());
    }
}
