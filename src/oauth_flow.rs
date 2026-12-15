//! OAuth provider configuration, PKCE, code exchange, and token refresh.
//!
//! Known integrations (`opencode` / `oauth`, `openai` / `chatgpt-browser`)
//! carry default authorize/token endpoints matching upstream. Every endpoint
//! can be overridden through environment variables (per integration, per
//! integration+method, or globally) so tests can point at a local mock token
//! server without touching the network:
//!
//! - `OPENCODE_RUST_OAUTH_TOKEN_URL`
//! - `OPENCODE_RUST_OAUTH_AUTHORIZE_URL`
//! - `OPENCODE_RUST_OAUTH_REFRESH_URL`
//! - `OPENCODE_RUST_OAUTH_CLIENT_ID` / `_CLIENT_SECRET` / `_SCOPE`
//! - `OPENCODE_RUST_OAUTH_<INTEGRATION>_TOKEN_URL` (and method-specific
//!   `<INTEGRATION>_<METHOD>` variants)
//!
//! Secret material (authorization codes, PKCE verifiers, tokens, client
//! secrets) is only sent in request bodies and stored in the credential;
//! it is never included in error messages or logs.

use serde_json::{Map, Value, json};
use std::time::Duration;

pub const DEFAULT_ATTEMPT_TTL_MS: i64 = 600_000;
const MAX_ATTEMPT_TTL_MS: i64 = 86_400_000;
const DEFAULT_TOKEN_TIMEOUT_SECS: u64 = 15;

const OPENAI_TOKEN_DEFAULT: &str = "https://auth.openai.com/oauth/token";
const OPENCODE_AUTHORIZE_DEFAULT: &str = "https://opencode.ai/oauth/authorize";
const OPENCODE_TOKEN_DEFAULT: &str = "https://opencode.ai/oauth/token";
const OPENCODE_CLIENT_ID_DEFAULT: &str = "opencode";
const OPENCODE_SCOPE_DEFAULT: &str = "openid profile email";

/// How the attempt obtains its authorization code.
#[derive(Clone)]
pub enum OAuthCallbackPlan {
    /// Code-based flow with no local listener; `complete` receives the code
    /// or pasted redirect URL.
    None,
    /// Bind `127.0.0.1:0`, use the assigned ephemeral port in `redirect_uri`.
    Ephemeral { path: String },
    /// OpenAI browser flow: fixed callback ports with stale-server cancel,
    /// bounded retry, and fallback (`openai.ts:122-178`).
    OpenAi { path: String, ports: Vec<u16> },
    /// MCP-style configured callback port.
    Fixed { path: String, port: u16 },
}

/// Resolved provider settings for one integration method.
#[derive(Clone)]
pub struct OAuthProviderConfig {
    pub integration_id: String,
    pub method_id: String,
    pub mode: &'static str,
    pub paste: bool,
    pub instructions: String,
    pub authorize_url: String,
    pub token_url: String,
    pub refresh_url: String,
    pub client_id: String,
    pub client_secret: Option<String>,
    pub scope: String,
    /// Explicit redirect URI when no local listener is used.
    pub redirect_uri: Option<String>,
    pub callback: OAuthCallbackPlan,
}

fn env_nonempty(name: &str) -> Option<String> {
    std::env::var(name)
        .ok()
        .map(|value| value.trim().to_owned())
        .filter(|value| !value.is_empty())
}

fn env_prefixes(integration_id: &str, method_id: &str) -> Vec<String> {
    let norm = |value: &str| -> String {
        value
            .chars()
            .map(|ch| if ch.is_ascii_alphanumeric() { ch.to_ascii_uppercase() } else { '_' })
            .collect()
    };
    let integration = norm(integration_id);
    let method = norm(method_id);
    let mut prefixes = vec![
        format!("OPENCODE_RUST_OAUTH_{integration}_{method}"),
        format!("OPENCODE_RUST_OAUTH_{method}"),
        format!("OPENCODE_RUST_{integration}_{method}_OAUTH"),
        format!("OPENCODE_RUST_{integration}_OAUTH_{method}"),
        format!("OPENCODE_RUST_OAUTH_{integration}"),
        format!("OPENCODE_RUST_{integration}_OAUTH"),
        "OPENCODE_RUST_OAUTH".to_owned(),
        "OPENCODE_OAUTH".to_owned(),
    ];
    prefixes.dedup();
    prefixes
}

fn env_override(integration_id: &str, method_id: &str, suffixes: &[&str]) -> Option<String> {
    let prefixes = env_prefixes(integration_id, method_id);
    for suffix in suffixes {
        for prefix in &prefixes {
            if let Some(value) = env_nonempty(&format!("{prefix}{suffix}")) {
                return Some(value);
            }
        }
    }
    None
}

fn env_bool(integration_id: &str, method_id: &str, suffixes: &[&str]) -> Option<bool> {
    let raw = env_override(integration_id, method_id, suffixes)?;
    match raw.to_ascii_lowercase().as_str() {
        "1" | "true" | "yes" | "on" => Some(true),
        "0" | "false" | "no" | "off" => Some(false),
        _ => None,
    }
}

/// Lifetime for a pending OAuth attempt (bounded; overridable for tests).
#[must_use]
pub fn attempt_ttl_ms() -> i64 {
    for key in [
        "OPENCODE_RUST_OAUTH_ATTEMPT_TTL_MS",
        "OPENCODE_RUST_OAUTH_TTL_MS",
        "OPENCODE_RUST_OAUTH_ATTEMPT_TIMEOUT_MS",
    ] {
        if let Some(value) = env_nonempty(key).and_then(|value| value.parse::<i64>().ok()) {
            if value > 0 {
                return value.min(MAX_ATTEMPT_TTL_MS);
            }
        }
    }
    DEFAULT_ATTEMPT_TTL_MS
}

/// OpenAI browser callback ports, primary first. Defaults to upstream
/// `[1455, 1457]` (`docs/r10-fetch-notes.md` §3.1); overridable through
/// `OPENCODE_RUST_OPENAI_OAUTH_CALLBACK_PORTS` (comma/space separated) or
/// `OPENCODE_RUST_OPENAI_OAUTH_CALLBACK_PORT` / `OPENCODE_RUST_OAUTH_CALLBACK_PORT`.
#[must_use]
pub fn openai_callback_ports() -> Vec<u16> {
    for key in [
        "OPENCODE_RUST_OPENAI_OAUTH_CALLBACK_PORTS",
        "OPENCODE_RUST_OAUTH_OPENAI_CALLBACK_PORTS",
        "OPENCODE_RUST_OAUTH_CALLBACK_PORTS",
        "OPENCODE_RUST_OPENAI_CALLBACK_PORTS",
        "OPENCODE_RUST_OPENAI_OAUTH_PORTS",
    ] {
        if let Some(raw) = env_nonempty(key) {
            let ports: Vec<u16> = raw
                .split(|ch: char| ch == ',' || ch.is_whitespace())
                .filter_map(|part| part.trim().parse::<u16>().ok())
                .filter(|port| *port > 0)
                .collect();
            if !ports.is_empty() {
                return ports;
            }
        }
    }
    for key in [
        "OPENCODE_RUST_OPENAI_OAUTH_CALLBACK_PORT",
        "OPENCODE_RUST_OAUTH_OPENAI_CALLBACK_PORT",
        "OPENCODE_RUST_OAUTH_CALLBACK_PORT",
        "OPENCODE_RUST_OPENAI_CALLBACK_PORT",
    ] {
        if let Some(port) = env_nonempty(key)
            .and_then(|value| value.parse::<u16>().ok())
            .filter(|port| *port > 0)
        {
            return vec![port];
        }
    }
    crate::oauth_callback::OPENAI_CALLBACK_PORTS.to_vec()
}

/// Delay between OpenAI callback bind retries (upstream 200 ms).
#[must_use]
pub fn bind_retry_delay() -> Duration {
    for key in [
        "OPENCODE_RUST_OAUTH_BIND_RETRY_MS",
        "OPENCODE_RUST_OPENAI_OAUTH_BIND_RETRY_MS",
        "OPENCODE_RUST_OAUTH_BIND_RETRY_DELAY_MS",
    ] {
        if let Some(value) = env_nonempty(key).and_then(|value| value.parse::<u64>().ok()) {
            return Duration::from_millis(value.min(10_000));
        }
    }
    Duration::from_millis(200)
}

fn openai_std_config(
    integration_id: &str,
    method_id: &str,
    mode: &'static str,
    paste: bool,
    callback: OAuthCallbackPlan,
    redirect_uri: Option<String>,
    instructions: &str,
) -> OAuthProviderConfig {
    let authorize_url = env_override(
        integration_id,
        method_id,
        &["_AUTHORIZE_URL", "_AUTHORIZATION_URL", "_AUTHORIZE_ENDPOINT", "_AUTH_URL"],
    )
    .unwrap_or_else(|| crate::oauth_callback::OPENAI_AUTHORIZE_BASE.to_owned());
    let token_url =
        env_override(integration_id, method_id, &["_TOKEN_URL", "_TOKEN_ENDPOINT"]).unwrap_or_else(|| OPENAI_TOKEN_DEFAULT.to_owned());
    let refresh_url = env_override(integration_id, method_id, &["_REFRESH_URL", "_REFRESH_ENDPOINT"]).unwrap_or_else(|| token_url.clone());
    let client_id =
        env_override(integration_id, method_id, &["_CLIENT_ID"]).unwrap_or_else(|| crate::oauth_callback::OPENAI_CLIENT_ID.to_owned());
    let client_secret = env_override(integration_id, method_id, &["_CLIENT_SECRET"]);
    let scope = env_override(integration_id, method_id, &["_SCOPE"]).unwrap_or_else(|| crate::oauth_callback::OPENAI_SCOPE.to_owned());
    OAuthProviderConfig {
        integration_id: integration_id.to_owned(),
        method_id: method_id.to_owned(),
        mode,
        paste,
        instructions: instructions.to_owned(),
        authorize_url,
        token_url,
        refresh_url,
        client_id,
        client_secret,
        scope,
        redirect_uri,
        callback,
    }
}

fn configured_mcp_oauth(directory: &str, integration_id: &str, mcp_name: Option<&str>) -> Option<(Value, Option<Value>)> {
    let raw = crate::config::load(directory).raw;
    let servers = raw.pointer("/mcp/servers").and_then(Value::as_object)?;
    let target_name = mcp_name.map(str::to_owned).or_else(|| {
        if integration_id.starts_with("mcp_") {
            servers
                .keys()
                .find(|name| {
                    let Some(url) = servers
                        .get(*name)
                        .and_then(|cfg| cfg.get("url"))
                        .and_then(Value::as_str)
                        .filter(|url| !url.is_empty())
                    else {
                        return false;
                    };
                    let hash = crate::storage::sha256_hex(format!("{name}\u{0}{url}").as_bytes());
                    format!("mcp_{}", &hash[..16]) == integration_id
                })
                .cloned()
        } else {
            None
        }
    })?;
    let server = servers.get(&target_name)?.clone();
    let oauth = server.get("oauth").filter(|value| value.is_object()).cloned();
    Some((server, oauth))
}

fn string_field(object: Option<&Map<String, Value>>, keys: &[&str]) -> Option<String> {
    let object = object?;
    for key in keys {
        if let Some(value) = object
            .get(*key)
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|value| !value.is_empty())
        {
            return Some(value.to_owned());
        }
    }
    None
}

fn generic_config(integration_id: &str, method_id: &str, directory: &str, mcp_name: Option<&str>) -> Result<OAuthProviderConfig, String> {
    let configured = configured_mcp_oauth(directory, integration_id, mcp_name);
    let oauth_object = configured.as_ref().and_then(|(_, oauth)| oauth.as_ref()).and_then(Value::as_object);
    let server_url = configured
        .as_ref()
        .and_then(|(server, _)| server.get("url"))
        .and_then(Value::as_str)
        .map(|url| url.trim_end_matches('/').to_owned());
    let authorize_url = env_override(
        integration_id,
        method_id,
        &["_AUTHORIZE_URL", "_AUTHORIZATION_URL", "_AUTHORIZE_ENDPOINT", "_AUTH_URL"],
    )
    .or_else(|| {
        string_field(
            oauth_object,
            &["authorize_url", "authorization_url", "authorize_endpoint", "auth_url"],
        )
    })
    .or_else(|| server_url.as_ref().map(|url| format!("{url}/oauth/authorize")))
    .ok_or_else(|| format!("OAuth is not configured for integration method: {integration_id}/{method_id}"))?;
    let token_url = env_override(integration_id, method_id, &["_TOKEN_URL", "_TOKEN_ENDPOINT"])
        .or_else(|| string_field(oauth_object, &["token_url", "token_endpoint"]))
        .or_else(|| server_url.as_ref().map(|url| format!("{url}/oauth/token")))
        .ok_or_else(|| format!("OAuth is not configured for integration method: {integration_id}/{method_id}"))?;
    let refresh_url = env_override(integration_id, method_id, &["_REFRESH_URL", "_REFRESH_ENDPOINT"])
        .or_else(|| string_field(oauth_object, &["refresh_url", "refresh_endpoint"]))
        .unwrap_or_else(|| token_url.clone());
    let client_id = env_override(integration_id, method_id, &["_CLIENT_ID"])
        .or_else(|| string_field(oauth_object, &["client_id", "clientId"]))
        .unwrap_or_else(|| integration_id.to_owned());
    let client_secret = env_override(integration_id, method_id, &["_CLIENT_SECRET"])
        .or_else(|| string_field(oauth_object, &["client_secret", "clientSecret"]));
    let scope = env_override(integration_id, method_id, &["_SCOPE"])
        .or_else(|| string_field(oauth_object, &["scope"]))
        .unwrap_or_default();
    let redirect_override = env_override(integration_id, method_id, &["_REDIRECT_URI"])
        .or_else(|| string_field(oauth_object, &["redirect_uri", "redirectUri"]));
    let callback_port = env_override(integration_id, method_id, &["_CALLBACK_PORT"])
        .and_then(|value| value.parse::<u16>().ok())
        .filter(|port| *port > 0)
        .or_else(|| {
            oauth_object
                .and_then(|object| object.get("callback_port"))
                .and_then(Value::as_u64)
                .and_then(|port| u16::try_from(port).ok())
                .filter(|port| *port > 0)
        });
    let mode_override = env_override(integration_id, method_id, &["_MODE"]);
    let (mode, paste, callback, redirect_uri) = if mode_override.as_deref() == Some("code") {
        (
            "code",
            env_bool(integration_id, method_id, &["_PASTE"]).unwrap_or(false),
            OAuthCallbackPlan::None,
            redirect_override.or_else(|| Some("http://127.0.0.1:4096/callback".to_owned())),
        )
    } else if let Some(port) = callback_port {
        (
            "auto",
            env_bool(integration_id, method_id, &["_PASTE"]).unwrap_or(true),
            OAuthCallbackPlan::Fixed {
                path: "/callback".to_owned(),
                port,
            },
            redirect_override,
        )
    } else if let Some(redirect_uri) = redirect_override {
        (
            "code",
            env_bool(integration_id, method_id, &["_PASTE"]).unwrap_or(true),
            OAuthCallbackPlan::None,
            Some(redirect_uri),
        )
    } else {
        (
            "auto",
            env_bool(integration_id, method_id, &["_PASTE"]).unwrap_or(true),
            OAuthCallbackPlan::Ephemeral {
                path: "/callback".to_owned(),
            },
            None,
        )
    };
    Ok(OAuthProviderConfig {
        integration_id: integration_id.to_owned(),
        method_id: method_id.to_owned(),
        mode,
        paste,
        instructions: if mode == "auto" {
            "Complete authorization in your browser. This window will close automatically.".to_owned()
        } else {
            "Open the authorization URL in your browser, then paste the code or redirect URL to complete sign-in.".to_owned()
        },
        authorize_url,
        token_url,
        refresh_url,
        client_id,
        client_secret,
        scope,
        redirect_uri,
        callback,
    })
}

impl OAuthProviderConfig {
    /// Resolve provider settings for a validated OAuth method.
    ///
    /// # Errors
    /// Returns a human-readable error when no endpoint configuration exists
    /// for an unknown integration method.
    pub fn for_method(integration_id: &str, method_id: &str, directory: &str, mcp_name: Option<&str>) -> Result<Self, String> {
        match (integration_id, method_id) {
            ("opencode", "oauth") => {
                let authorize_url = env_override(
                    integration_id,
                    method_id,
                    &["_AUTHORIZE_URL", "_AUTHORIZATION_URL", "_AUTHORIZE_ENDPOINT", "_AUTH_URL"],
                )
                .unwrap_or_else(|| OPENCODE_AUTHORIZE_DEFAULT.to_owned());
                let token_url = env_override(integration_id, method_id, &["_TOKEN_URL", "_TOKEN_ENDPOINT"])
                    .unwrap_or_else(|| OPENCODE_TOKEN_DEFAULT.to_owned());
                let refresh_url =
                    env_override(integration_id, method_id, &["_REFRESH_URL", "_REFRESH_ENDPOINT"]).unwrap_or_else(|| token_url.clone());
                let client_id =
                    env_override(integration_id, method_id, &["_CLIENT_ID"]).unwrap_or_else(|| OPENCODE_CLIENT_ID_DEFAULT.to_owned());
                let client_secret = env_override(integration_id, method_id, &["_CLIENT_SECRET"]);
                let scope = env_override(integration_id, method_id, &["_SCOPE"]).unwrap_or_else(|| OPENCODE_SCOPE_DEFAULT.to_owned());
                let mode = match env_override(integration_id, method_id, &["_MODE"]).as_deref() {
                    Some("auto") => "auto",
                    _ => "code",
                };
                let paste = env_bool(integration_id, method_id, &["_PASTE"]).unwrap_or(mode == "auto");
                let redirect_override = env_override(integration_id, method_id, &["_REDIRECT_URI"]);
                let (callback, redirect_uri) = match redirect_override {
                    Some(redirect_uri) => (OAuthCallbackPlan::None, Some(redirect_uri)),
                    None => (
                        OAuthCallbackPlan::Ephemeral {
                            path: "/callback".to_owned(),
                        },
                        None,
                    ),
                };
                Ok(Self {
                    integration_id: integration_id.to_owned(),
                    method_id: method_id.to_owned(),
                    mode,
                    paste,
                    instructions: "Open the authorization URL in your browser, then paste the code or redirect URL to complete sign-in."
                        .to_owned(),
                    authorize_url,
                    token_url,
                    refresh_url,
                    client_id,
                    client_secret,
                    scope,
                    redirect_uri,
                    callback,
                })
            }
            ("openai", "chatgpt-browser") => Ok(openai_std_config(
                integration_id,
                method_id,
                "auto",
                env_bool(integration_id, method_id, &["_PASTE"]).unwrap_or(true),
                OAuthCallbackPlan::OpenAi {
                    path: crate::oauth_callback::OPENAI_CALLBACK_PATH.to_owned(),
                    ports: openai_callback_ports(),
                },
                None,
                "Complete authorization in your browser. This window will close automatically.",
            )),
            _ => generic_config(integration_id, method_id, directory, mcp_name),
        }
    }
}

/// Percent-encode an `application/x-www-form-urlencoded` component.
fn form_encode(input: &str) -> String {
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

fn form_body(fields: &[(&str, &str)]) -> String {
    fields
        .iter()
        .map(|(name, value)| format!("{}={}", form_encode(name), form_encode(value)))
        .collect::<Vec<_>>()
        .join("&")
}

fn form_encode_owned(fields: &[(&str, String)]) -> String {
    let borrowed: Vec<(&str, &str)> = fields.iter().map(|(name, value)| (*name, value.as_str())).collect();
    form_body(&borrowed)
}

/// Build the token-exchange form body for an authorization code.
#[must_use]
pub fn build_exchange_form(provider: &OAuthProviderConfig, code: &str, verifier: &str, redirect_uri: &str) -> String {
    let mut fields: Vec<(&str, String)> = vec![
        ("grant_type", "authorization_code".to_owned()),
        ("code", code.to_owned()),
        ("redirect_uri", redirect_uri.to_owned()),
    ];
    if !verifier.is_empty() {
        fields.push(("code_verifier", verifier.to_owned()));
    }
    if !provider.client_id.is_empty() {
        fields.push(("client_id", provider.client_id.clone()));
    }
    if let Some(secret) = provider.client_secret.as_deref().filter(|secret| !secret.is_empty()) {
        fields.push(("client_secret", secret.to_owned()));
    }
    form_encode_owned(&fields)
}

/// Build the token-refresh form body.
#[must_use]
pub fn build_refresh_form(provider: &OAuthProviderConfig, refresh_token: &str) -> String {
    let mut fields: Vec<(&str, String)> = vec![
        ("grant_type", "refresh_token".to_owned()),
        ("refresh_token", refresh_token.to_owned()),
    ];
    if !provider.client_id.is_empty() {
        fields.push(("client_id", provider.client_id.clone()));
    }
    if let Some(secret) = provider.client_secret.as_deref().filter(|secret| !secret.is_empty()) {
        fields.push(("client_secret", secret.to_owned()));
    }
    form_encode_owned(&fields)
}

fn random_bytes(count: usize) -> Vec<u8> {
    let mut buffer = vec![0u8; count];
    if let Ok(mut file) = std::fs::File::open("/dev/urandom") {
        use std::io::Read;
        let _ = file.read_exact(&mut buffer);
    }
    buffer
}

fn base64url(bytes: &[u8]) -> String {
    const TABLE: &[u8] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789-_";
    let mut out = String::new();
    for chunk in bytes.chunks(3) {
        let b = [chunk[0], *chunk.get(1).unwrap_or(&0), *chunk.get(2).unwrap_or(&0)];
        out.push(TABLE[(b[0] >> 2) as usize] as char);
        out.push(TABLE[(((b[0] & 3) << 4) | (b[1] >> 4)) as usize] as char);
        if chunk.len() > 1 {
            out.push(TABLE[(((b[1] & 15) << 2) | (b[2] >> 6)) as usize] as char);
        }
        if chunk.len() > 2 {
            out.push(TABLE[(b[2] & 63) as usize] as char);
        }
    }
    out
}

/// Generate a PKCE verifier and its S256 challenge (base64url, unpadded).
#[must_use]
pub fn pkce_pair() -> (String, String) {
    use sha2::{Digest, Sha256};
    let verifier = base64url(&random_bytes(32));
    let digest = Sha256::digest(verifier.as_bytes());
    (verifier, base64url(&digest))
}

/// Generate a random OAuth `state` (32 bytes, base64url).
#[must_use]
pub fn random_state() -> String {
    base64url(&random_bytes(32))
}

/// Build the authorization URL for a provider with PKCE and state.
#[must_use]
pub fn build_authorize_url(provider: &OAuthProviderConfig, redirect_uri: &str, code_challenge: &str, state: &str) -> String {
    if provider.integration_id == "openai" && provider.method_id == "chatgpt-browser" {
        crate::oauth_callback::authorize_url_with_params(
            &provider.authorize_url,
            &[
                ("response_type", "code"),
                ("client_id", &provider.client_id),
                ("redirect_uri", redirect_uri),
                ("scope", &provider.scope),
                ("code_challenge", code_challenge),
                ("code_challenge_method", "S256"),
                ("id_token_add_organizations", "true"),
                ("codex_cli_simplified_flow", "true"),
                ("state", state),
                ("originator", "opencode"),
            ],
        )
    } else {
        let mut params: Vec<(&str, &str)> = vec![
            ("response_type", "code"),
            ("client_id", &provider.client_id),
            ("redirect_uri", redirect_uri),
        ];
        if !provider.scope.is_empty() {
            params.push(("scope", &provider.scope));
        }
        params.push(("code_challenge", code_challenge));
        params.push(("code_challenge_method", "S256"));
        params.push(("state", state));
        crate::oauth_callback::authorize_url_with_params(&provider.authorize_url, &params)
    }
}

/// Token endpoint result normalized for `Credential.OAuth`.
#[derive(Clone, Debug)]
pub struct OAuthTokens {
    pub access: String,
    pub refresh: String,
    pub expires: i64,
    pub metadata: Value,
}

impl OAuthTokens {
    /// Build a schema-conformant `Credential.OAuth` value.
    #[must_use]
    pub fn credential_value(&self, method_id: &str) -> Value {
        json!({
            "type": "oauth",
            "methodID": method_id,
            "refresh": self.refresh,
            "access": self.access,
            "expires": self.expires,
            "metadata": self.metadata,
        })
    }
}

fn truncate_detail(detail: &str) -> String {
    let mut out: String = detail.chars().take(512).collect();
    if out.len() < detail.len() {
        out.push('…');
    }
    out
}

fn redact(detail: &str, secrets: &[&str]) -> String {
    let mut out = truncate_detail(detail);
    for secret in secrets {
        if !secret.is_empty() {
            out = out.replace(secret, "[redacted]");
        }
    }
    out.replace(['\r', '\n'], " ")
}

fn oauth_error_field(value: &Value) -> Option<String> {
    let error = value.get("error")?;
    let detail = error
        .as_str()
        .or_else(|| error.get("message").and_then(Value::as_str))
        .or_else(|| error.get("code").and_then(Value::as_str))?;
    let detail = truncate_detail(detail);
    (!detail.is_empty()).then_some(detail)
}

fn oauth_error_from_text(text: &str) -> Option<String> {
    let value: Value = serde_json::from_str(text).ok()?;
    oauth_error_field(&value)
}

fn clamp_expiry(value: i64) -> i64 {
    value.clamp(0, 9_007_199_254_740_991)
}

fn parse_expires_ms(value: &Value, now_ms: i64) -> i64 {
    if let Some(raw) = value.get("expires").or_else(|| value.get("expires_at")) {
        let numeric = raw
            .as_i64()
            .or_else(|| raw.as_f64().filter(|number| number.is_finite()).map(|number| number as i64))
            .or_else(|| raw.as_str().and_then(|text| text.trim().parse::<i64>().ok()));
        if let Some(number) = numeric {
            if number <= 0 {
                return 0;
            }
            // Epoch seconds (before ~year 5138) are converted to milliseconds;
            // already-millisecond values and small relative values pass through.
            if (1_000_000_000..100_000_000_000).contains(&number) {
                return clamp_expiry(number.saturating_mul(1000));
            }
            return clamp_expiry(number);
        }
    }
    let expires_in = value
        .get("expires_in")
        .and_then(|raw| {
            raw.as_i64()
                .map(|number| number as f64)
                .or_else(|| raw.as_f64())
                .or_else(|| raw.as_str().and_then(|text| text.trim().parse::<f64>().ok()))
        })
        .filter(|seconds| seconds.is_finite() && *seconds >= 0.0);
    match expires_in {
        Some(seconds) => clamp_expiry(now_ms.saturating_add((seconds * 1000.0) as i64)),
        None => clamp_expiry(now_ms.saturating_add(3_600_000)),
    }
}

fn token_metadata(value: &Value) -> Value {
    let mut metadata = Map::new();
    if let Some(object) = value.get("metadata").and_then(Value::as_object) {
        for (key, item) in object {
            metadata.insert(key.clone(), item.clone());
        }
    }
    for key in ["token_type", "scope"] {
        if let Some(text) = value.get(key).and_then(Value::as_str).filter(|text| !text.is_empty()) {
            metadata.insert(key.to_owned(), json!(text));
        }
    }
    for key in [
        "orgID",
        "orgId",
        "org_id",
        "organizationID",
        "organizationId",
        "workspaceID",
        "workspaceId",
        "workspace_id",
    ] {
        if let Some(text) = value.get(key).and_then(Value::as_str).filter(|text| !text.is_empty()) {
            metadata.entry("orgID".to_owned()).or_insert_with(|| json!(text));
        }
    }
    if let Some(id) = value
        .get("workspace")
        .and_then(|workspace| workspace.get("id"))
        .and_then(Value::as_str)
        .filter(|id| !id.is_empty())
    {
        metadata.entry("orgID".to_owned()).or_insert_with(|| json!(id));
    }
    if let Some(email) = value.get("email").and_then(Value::as_str).filter(|email| !email.is_empty()) {
        metadata.entry("email".to_owned()).or_insert_with(|| json!(email));
    }
    Value::Object(metadata)
}

/// Normalize a token endpoint JSON response. Rejects OAuth error payloads
/// even on HTTP 200. Errors never contain token material.
pub fn normalize_token_response(
    value: &Value,
    fallback_refresh: Option<&str>,
    secrets: &[&str],
    now_ms: i64,
) -> Result<OAuthTokens, String> {
    if let Some(detail) = oauth_error_field(value) {
        return Err(format!("token endpoint returned an error: {}", redact(&detail, secrets)));
    }
    let access = value
        .get("access_token")
        .or_else(|| value.get("access"))
        .and_then(Value::as_str)
        .filter(|access| !access.is_empty())
        .ok_or_else(|| "token response missing access token".to_owned())?
        .to_owned();
    let refresh = value
        .get("refresh_token")
        .or_else(|| value.get("refresh"))
        .and_then(Value::as_str)
        .filter(|refresh| !refresh.is_empty())
        .map(str::to_owned)
        .or_else(|| fallback_refresh.map(str::to_owned))
        .unwrap_or_default();
    Ok(OAuthTokens {
        access,
        refresh,
        expires: parse_expires_ms(value, now_ms),
        metadata: token_metadata(value),
    })
}

fn oauth_http_client() -> reqwest::Client {
    reqwest::Client::builder()
        .timeout(Duration::from_secs(DEFAULT_TOKEN_TIMEOUT_SECS))
        .redirect(reqwest::redirect::Policy::none())
        .user_agent(format!("opencode-rust/{}", env!("CARGO_PKG_VERSION")))
        .build()
        .unwrap_or_default()
}

async fn post_token_form(
    client: &reqwest::Client,
    token_url: &str,
    form: String,
    fallback_refresh: Option<&str>,
    secrets: &[&str],
) -> Result<OAuthTokens, String> {
    if token_url.trim().is_empty() {
        return Err("token endpoint is not configured".to_owned());
    }
    let response = client
        .post(token_url)
        .header(reqwest::header::ACCEPT, "application/json")
        .header(reqwest::header::CONTENT_TYPE, "application/x-www-form-urlencoded")
        .body(form)
        .send()
        .await
        .map_err(|_| "token request failed".to_owned())?;
    let status = response.status();
    let text = response.text().await.map_err(|_| "token response could not be read".to_owned())?;
    if !status.is_success() {
        let message = match oauth_error_from_text(&text) {
            Some(detail) => format!("token endpoint returned status {}: {}", status.as_u16(), redact(&detail, secrets)),
            None => format!("token endpoint returned status {}", status.as_u16()),
        };
        return Err(message);
    }
    let value: Value = serde_json::from_str(&text).map_err(|_| "token response was not valid JSON".to_owned())?;
    normalize_token_response(&value, fallback_refresh, secrets, crate::types::now_ms())
}

/// Exchange an authorization code at the provider token endpoint.
///
/// # Errors
/// Returns a sanitized error (never containing the code, verifier, client
/// secret, or token material) for transport, HTTP, JSON, or shape failures.
pub async fn exchange_code(
    client: &reqwest::Client,
    provider: &OAuthProviderConfig,
    code: &str,
    verifier: &str,
    redirect_uri: &str,
) -> Result<OAuthTokens, String> {
    let form = build_exchange_form(provider, code, verifier, redirect_uri);
    let client_secret = provider.client_secret.as_deref().unwrap_or("");
    let secrets = [code, verifier, client_secret];
    post_token_form(client, &provider.token_url, form, None, &secrets).await
}

/// Refresh an access token at the provider refresh endpoint, preserving the
/// supplied refresh token when the response omits a replacement.
///
/// # Errors
/// Returns a sanitized error (never containing refresh/access token or
/// client secret material).
pub async fn refresh_token(client: &reqwest::Client, provider: &OAuthProviderConfig, refresh_token: &str) -> Result<OAuthTokens, String> {
    let form = build_refresh_form(provider, refresh_token);
    let client_secret = provider.client_secret.as_deref().unwrap_or("");
    let secrets = [refresh_token, client_secret];
    post_token_form(client, &provider.refresh_url, form, Some(refresh_token), &secrets).await
}

/// Convenience exchange using a fresh bounded client.
pub async fn exchange_code_default(
    provider: &OAuthProviderConfig,
    code: &str,
    verifier: &str,
    redirect_uri: &str,
) -> Result<OAuthTokens, String> {
    let client = oauth_http_client();
    exchange_code(&client, provider, code, verifier, redirect_uri).await
}

/// Convenience refresh using a fresh bounded client.
pub async fn refresh_token_default(provider: &OAuthProviderConfig, current_refresh: &str) -> Result<OAuthTokens, String> {
    let client = oauth_http_client();
    refresh_token(&client, provider, current_refresh).await
}

fn percent_decode(input: &str, plus_as_space: bool) -> String {
    let bytes = input.as_bytes();
    let mut out: Vec<u8> = Vec::with_capacity(bytes.len());
    let mut index = 0;
    while index < bytes.len() {
        match bytes[index] {
            b'%' if index + 2 < bytes.len() => {
                let high = (bytes[index + 1] as char).to_digit(16);
                let low = (bytes[index + 2] as char).to_digit(16);
                if let (Some(high), Some(low)) = (high, low) {
                    out.push(((high << 4) | low) as u8);
                    index += 3;
                } else {
                    out.push(b'%');
                    index += 1;
                }
            }
            b'+' if plus_as_space => {
                out.push(b' ');
                index += 1;
            }
            byte => {
                out.push(byte);
                index += 1;
            }
        }
    }
    String::from_utf8_lossy(&out).into_owned()
}

/// Parsed pasted authorization input: a raw code or redirect URL.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CodeInput {
    pub code: String,
    pub state: Option<String>,
}

/// Accept either a raw authorization code or a pasted redirect URL
/// (`http://.../?code=...&state=...` or a relative callback target).
///
/// # Errors
/// Returns a sanitized error for provider `error` parameters or missing
/// codes.
pub fn parse_code_input(input: &str) -> Result<CodeInput, String> {
    let trimmed = input.trim();
    if trimmed.is_empty() {
        return Err("authorization code is required".to_owned());
    }
    let looks_like_url = trimmed.starts_with("http://")
        || trimmed.starts_with("https://")
        || trimmed.starts_with('/')
        || trimmed.contains("code=")
        || trimmed.contains("error=");
    if !looks_like_url {
        return Ok(CodeInput {
            code: trimmed.to_owned(),
            state: None,
        });
    }
    let mut code: Option<String> = None;
    let mut state: Option<String> = None;
    let mut error: Option<String> = None;
    let query_sources = {
        let mut sources: Vec<&str> = Vec::new();
        if let Some((_, rest)) = trimmed.split_once('?') {
            sources.push(rest.split('#').next().unwrap_or(rest));
        }
        if let Some((_, fragment)) = trimmed.split_once('#') {
            if fragment.contains('=') {
                sources.push(fragment);
            }
        }
        sources
    };
    if query_sources.is_empty() {
        return Err("Missing authorization code".to_owned());
    }
    for query in query_sources {
        for pair in query.split('&') {
            if pair.is_empty() {
                continue;
            }
            let (key, value) = pair.split_once('=').unwrap_or((pair, ""));
            let key = percent_decode(key, true);
            let value = percent_decode(value, true);
            match key.as_str() {
                "code" if code.is_none() => code = Some(value),
                "state" if state.is_none() => state = Some(value),
                "error" if error.is_none() => error = Some(value),
                _ => {}
            }
        }
    }
    if let Some(error) = error.filter(|error| !error.is_empty()) {
        return Err(format!("OAuth callback error: {}", truncate_detail(&error)));
    }
    let Some(code) = code.filter(|code| !code.is_empty()) else {
        return Err("Missing authorization code".to_owned());
    };
    Ok(CodeInput {
        code,
        state: state.filter(|state| !state.is_empty()),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn test_provider(integration: &str, method: &str) -> OAuthProviderConfig {
        OAuthProviderConfig {
            integration_id: integration.to_owned(),
            method_id: method.to_owned(),
            mode: "auto",
            paste: true,
            instructions: String::new(),
            authorize_url: "https://auth.example.com/oauth/authorize".to_owned(),
            token_url: "http://127.0.0.1:1/token".to_owned(),
            refresh_url: "http://127.0.0.1:1/token".to_owned(),
            client_id: "client-1".to_owned(),
            client_secret: None,
            scope: "openid profile".to_owned(),
            redirect_uri: None,
            callback: OAuthCallbackPlan::None,
        }
    }

    #[test]
    fn sha256_known_pkce_vector() {
        use sha2::{Digest, Sha256};
        let verifier = "dBjftJeZ4CVP-mB92K27uhbUJU1p1r_wW1gFWFOEjXk";
        let challenge = base64url(&Sha256::digest(verifier.as_bytes()));
        assert_eq!(challenge, "E9Melhoa2OwvFrEMTJguCHaoeK1t8URWbuGJSstw-cM");
    }

    #[test]
    fn pkce_and_state_are_unpadded_base64url() {
        let (verifier, challenge) = pkce_pair();
        assert!(verifier.len() >= 43, "verifier length: {verifier}");
        assert!(!verifier.contains('=') && !challenge.contains('='));
        assert!(verifier.chars().all(|ch| ch.is_ascii_alphanumeric() || ch == '-' || ch == '_'));
        assert!(challenge.chars().all(|ch| ch.is_ascii_alphanumeric() || ch == '-' || ch == '_'));
        assert_ne!(verifier, challenge);
        let state = random_state();
        assert!(state.len() >= 43);
        assert!(state.chars().all(|ch| ch.is_ascii_alphanumeric() || ch == '-' || ch == '_'));
    }

    #[test]
    fn authorize_url_includes_pkce_and_state() {
        let provider = test_provider("opencode", "oauth");
        let url = build_authorize_url(&provider, "http://127.0.0.1:9/callback", "challenge-1", "state-1");
        assert!(url.starts_with("https://auth.example.com/oauth/authorize?response_type=code&"));
        assert!(url.contains("client_id=client-1"));
        assert!(url.contains("redirect_uri=http%3A%2F%2F127.0.0.1%3A9%2Fcallback"));
        assert!(url.contains("scope=openid%20profile"));
        assert!(url.contains("code_challenge=challenge-1"));
        assert!(url.contains("code_challenge_method=S256"));
        assert!(url.ends_with("state=state-1"));
    }

    #[test]
    fn openai_authorize_url_order_matches_upstream_helper() {
        let provider = OAuthProviderConfig {
            integration_id: "openai".to_owned(),
            method_id: "chatgpt-browser".to_owned(),
            authorize_url: crate::oauth_callback::OPENAI_AUTHORIZE_BASE.to_owned(),
            client_id: crate::oauth_callback::OPENAI_CLIENT_ID.to_owned(),
            scope: crate::oauth_callback::OPENAI_SCOPE.to_owned(),
            ..test_provider("openai", "chatgpt-browser")
        };
        let url = build_authorize_url(&provider, "http://localhost:1455/auth/callback", "challenge", "state");
        assert_eq!(
            url,
            crate::oauth_callback::openai_authorize_url("http://localhost:1455/auth/callback", "challenge", "state")
        );
    }

    #[test]
    fn exchange_and_refresh_forms_encode_and_omit_empty_optional() {
        let mut provider = test_provider("opencode", "oauth");
        provider.client_secret = Some("sec ret+".to_owned());
        assert_eq!(
            build_exchange_form(&provider, "co de+1", "verifier-xyz~", "http://127.0.0.1:9/cb?x=1&y=2"),
            "grant_type=authorization_code&code=co+de%2B1&redirect_uri=http%3A%2F%2F127.0.0.1%3A9%2Fcb%3Fx%3D1%26y%3D2&code_verifier=verifier-xyz~&client_id=client-1&client_secret=sec+ret%2B"
        );
        let refresh = build_refresh_form(&provider, "refresh+1");
        assert_eq!(
            refresh,
            "grant_type=refresh_token&refresh_token=refresh%2B1&client_id=client-1&client_secret=sec+ret%2B"
        );
    }

    #[test]
    fn parse_code_input_accepts_raw_url_and_rejects_errors() {
        let raw = parse_code_input("  code-123  ").expect("raw code");
        assert_eq!(raw.code, "code-123");
        assert_eq!(raw.state, None);

        let url = parse_code_input("http://127.0.0.1:1455/auth/callback?code=a%20b&state=s%2F1#frag").expect("redirect url");
        assert_eq!(url.code, "a b");
        assert_eq!(url.state.as_deref(), Some("s/1"));

        let relative = parse_code_input("/callback?code=abc&state=xyz").expect("relative callback");
        assert_eq!(relative.code, "abc");
        assert_eq!(relative.state.as_deref(), Some("xyz"));

        let fragment = parse_code_input("http://localhost/cb#code=frag-code&state=st").expect("fragment");
        assert_eq!(fragment.code, "frag-code");

        assert_eq!(parse_code_input("").unwrap_err(), "authorization code is required");
        assert_eq!(
            parse_code_input("http://localhost/cb?error=access_denied").unwrap_err(),
            "OAuth callback error: access_denied"
        );
        assert_eq!(
            parse_code_input("http://localhost/cb?state=x").unwrap_err(),
            "Missing authorization code"
        );
    }

    #[test]
    fn normalize_token_response_maps_schema_fields_and_metadata() {
        let value = json!({
            "access_token": "access-secret",
            "refresh_token": "refresh-secret",
            "expires_in": 3600,
            "token_type": "Bearer",
            "scope": "openid",
            "orgID": "wrk_1",
            "metadata": {"server": "https://console.test"},
        });
        let tokens = normalize_token_response(&value, None, &["access-secret"], 1_000).expect("normalize");
        assert_eq!(tokens.access, "access-secret");
        assert_eq!(tokens.refresh, "refresh-secret");
        assert_eq!(tokens.expires, 3_601_000);
        assert_eq!(tokens.metadata["orgID"], json!("wrk_1"));
        assert_eq!(tokens.metadata["server"], json!("https://console.test"));
        assert_eq!(tokens.metadata["token_type"], json!("Bearer"));
        let credential = tokens.credential_value("oauth");
        assert_eq!(credential["type"], json!("oauth"));
        assert_eq!(credential["methodID"], json!("oauth"));
        assert_eq!(credential["access"], json!("access-secret"));
        assert_eq!(credential["refresh"], json!("refresh-secret"));
        assert_eq!(credential["expires"], json!(3_601_000));
        assert!(credential.get("metadata").is_some_and(Value::is_object));

        // Explicit millisecond expiry is preserved; epoch seconds convert.
        let ms = normalize_token_response(&json!({"access_token": "a", "expires": 1_700_000_000_000i64}), None, &[], 1).unwrap();
        assert_eq!(ms.expires, 1_700_000_000_000);
        let secs = normalize_token_response(&json!({"access_token": "a", "expires_at": 1_700_000_000i64}), None, &[], 1).unwrap();
        assert_eq!(secs.expires, 1_700_000_000_000);
    }

    #[test]
    fn normalize_token_error_redacts_secrets() {
        let value = json!({"error": "invalid_grant", "error_description": "echo code-secret"});
        let err = normalize_token_response(&value, None, &["code-secret"], 1).expect_err("error field must fail");
        assert!(err.contains("invalid_grant"), "error: {err}");
        assert!(!err.contains("code-secret"), "error leaked secret: {err}");
    }

    async fn spawn_mock(status: u16, body: String, captured: std::sync::Arc<std::sync::Mutex<String>>) -> u16 {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("bind mock");
        let port = listener.local_addr().expect("mock addr").port();
        std::thread::spawn(move || {
            let Ok((mut stream, _)) = listener.accept() else {
                return;
            };
            use std::io::{Read, Write};
            let mut raw = Vec::new();
            let mut buf = [0u8; 4096];
            let _ = stream.set_read_timeout(Some(Duration::from_secs(2)));
            loop {
                let Ok(read) = stream.read(&mut buf) else {
                    break;
                };
                if read == 0 {
                    break;
                }
                raw.extend_from_slice(&buf[..read]);
                if let Some(pos) = raw.windows(4).position(|window| window == b"\r\n\r\n") {
                    let headers = String::from_utf8_lossy(&raw[..pos]);
                    let len = headers
                        .lines()
                        .find_map(|line| {
                            let (name, value) = line.split_once(':')?;
                            name.trim()
                                .eq_ignore_ascii_case("content-length")
                                .then(|| value.trim().parse::<usize>().ok())
                                .flatten()
                        })
                        .unwrap_or(0);
                    if raw.len() >= pos + 4 + len {
                        break;
                    }
                }
            }
            *captured.lock().expect("capture lock") = String::from_utf8_lossy(&raw).into_owned();
            let response = format!(
                "HTTP/1.1 {status} OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            );
            let _ = stream.write_all(response.as_bytes());
        });
        port
    }

    #[tokio::test]
    async fn exchange_code_posts_form_and_parses_tokens() {
        let captured = std::sync::Arc::new(std::sync::Mutex::new(String::new()));
        let port = spawn_mock(
            200,
            json!({
                "access_token": "access-1",
                "refresh_token": "refresh-1",
                "expires_in": 60,
                "orgID": "wrk_1"
            })
            .to_string(),
            captured.clone(),
        )
        .await;
        let mut provider = test_provider("opencode", "oauth");
        provider.token_url = format!("http://127.0.0.1:{port}/oauth/token");
        let client = oauth_http_client();
        let tokens = exchange_code(&client, &provider, "code-1", "verifier-1", "http://localhost/cb")
            .await
            .expect("exchange");
        assert_eq!(tokens.access, "access-1");
        assert_eq!(tokens.refresh, "refresh-1");
        let request = captured.lock().expect("capture").clone();
        assert!(request.starts_with("POST /oauth/token HTTP/1.1"), "request: {request}");
        assert!(
            request
                .to_ascii_lowercase()
                .contains("content-type: application/x-www-form-urlencoded")
        );
        assert!(request.contains("grant_type=authorization_code"));
        assert!(request.contains("code=code-1"));
        assert!(request.contains("code_verifier=verifier-1"));
        assert!(request.contains("client_id=client-1"));
        assert!(!request.to_ascii_lowercase().contains("authorization:"));
    }

    #[tokio::test]
    async fn refresh_posts_refresh_grant_and_keeps_old_refresh() {
        let captured = std::sync::Arc::new(std::sync::Mutex::new(String::new()));
        let port = spawn_mock(
            200,
            json!({"access_token": "access-2", "expires_in": 120}).to_string(),
            captured.clone(),
        )
        .await;
        let mut provider = test_provider("opencode", "oauth");
        provider.refresh_url = format!("http://127.0.0.1:{port}/oauth/token");
        let client = oauth_http_client();
        let tokens = refresh_token(&client, &provider, "refresh-old").await.expect("refresh");
        assert_eq!(tokens.access, "access-2");
        assert_eq!(tokens.refresh, "refresh-old");
        let request = captured.lock().expect("capture").clone();
        assert!(request.contains("grant_type=refresh_token"));
        assert!(request.contains("refresh_token=refresh-old"));
        assert!(request.contains("client_id=client-1"));
    }
}
