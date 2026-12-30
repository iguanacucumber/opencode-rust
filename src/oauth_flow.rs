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
    /// Prefer the loopback port an earlier registered client names, falling
    /// back to an ephemeral port when it is taken (`62331`).
    EphemeralPreferred { path: String, port: u16 },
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
    /// Configured MCP server headers, sent only to that server's own origin.
    pub server_headers: Vec<(String, String)>,
    /// Canonical origin of the configured MCP server, when any.
    pub server_origin: Option<String>,
    /// Configured remote MCP server URL (OAuth target identity), when any.
    pub server_url: Option<String>,
    /// Configured authorization server metadata document URL
    /// (`oauth.auth_server_metadata_url`), when any.
    pub configured_metadata_url: Option<String>,
    /// Explicit authorize/token endpoints configured outside discovery; skips
    /// dynamic MCP OAuth discovery when true.
    pub explicit_endpoints: bool,
    /// RFC 8707 resource indicator sent on authorize/token requests.
    pub resource: Option<String>,
    /// Discovered authorization-server issuer stored on the credential.
    pub issuer: Option<String>,
    /// Discovered `{authorizationServer, resource}` stored on the credential.
    pub discovery: Option<Value>,
    /// Registered/configured client information stored on the credential.
    pub client_metadata: Option<Value>,
    /// Redirect URIs registered during dynamic client registration.
    pub registered_redirect_uris: Vec<String>,
}

fn env_nonempty(name: &str) -> Option<String> {
    crate::types::env_var_compat(name)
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
        server_headers: Vec::new(),
        server_origin: None,
        server_url: None,
        configured_metadata_url: None,
        explicit_endpoints: true,
        resource: None,
        issuer: None,
        discovery: None,
        client_metadata: None,
        registered_redirect_uris: Vec::new(),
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
                    crate::routes_misc::mcp_integration_id(name, url) == integration_id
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
    let explicit_authorize = env_override(
        integration_id,
        method_id,
        &["_AUTHORIZE_URL", "_AUTHORIZATION_URL", "_AUTHORIZE_ENDPOINT", "_AUTH_URL"],
    )
    .or_else(|| {
        string_field(
            oauth_object,
            &["authorize_url", "authorization_url", "authorize_endpoint", "auth_url"],
        )
    });
    let explicit_token = env_override(integration_id, method_id, &["_TOKEN_URL", "_TOKEN_ENDPOINT"])
        .or_else(|| string_field(oauth_object, &["token_url", "token_endpoint"]));
    let explicit_endpoints = explicit_authorize.is_some() && explicit_token.is_some();
    let authorize_url = explicit_authorize
        .or_else(|| server_url.as_ref().map(|url| format!("{url}/oauth/authorize")))
        .ok_or_else(|| format!("OAuth is not configured for integration method: {integration_id}/{method_id}"))?;
    let token_url = explicit_token
        .or_else(|| server_url.as_ref().map(|url| format!("{url}/oauth/token")))
        .ok_or_else(|| format!("OAuth is not configured for integration method: {integration_id}/{method_id}"))?;
    let refresh_url = env_override(integration_id, method_id, &["_REFRESH_URL", "_REFRESH_ENDPOINT"])
        .or_else(|| string_field(oauth_object, &["refresh_url", "refresh_endpoint"]))
        .unwrap_or_else(|| token_url.clone());
    let client_id = env_override(integration_id, method_id, &["_CLIENT_ID"])
        .or_else(|| string_field(oauth_object, &["client_id", "clientId"]))
        .unwrap_or_else(|| {
            if server_url.is_some() {
                String::new()
            } else {
                integration_id.to_owned()
            }
        });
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
    let server_headers: Vec<(String, String)> = configured
        .as_ref()
        .and_then(|(server, _)| server.get("headers"))
        .and_then(Value::as_object)
        .map(|headers| {
            headers
                .iter()
                .filter_map(|(name, value)| value.as_str().map(|value| (name.clone(), value.to_owned())))
                .collect()
        })
        .unwrap_or_default();
    let server_origin = server_url.as_deref().and_then(url_origin);
    let configured_metadata_url = env_override(integration_id, method_id, &["_AUTH_SERVER_METADATA_URL", "_METADATA_URL"])
        .or_else(|| string_field(oauth_object, &["auth_server_metadata_url", "authServerMetadataUrl"]));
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
        server_headers,
        server_origin,
        server_url,
        configured_metadata_url,
        explicit_endpoints,
        resource: None,
        issuer: None,
        discovery: None,
        client_metadata: None,
        registered_redirect_uris: Vec::new(),
    })
}

const MCP_CLIENT_METADATA_URL: &str = "https://opencode.ai/oauth/opencode/client.json";

fn extract_www_auth_param(header: &str, key: &str) -> Option<String> {
    let lower = header.to_ascii_lowercase();
    let key_lower = key.to_ascii_lowercase();
    let mut offset = 0usize;
    while let Some(index) = lower[offset..].find(&key_lower) {
        let start = offset + index;
        let before_ok = start == 0 || !lower.as_bytes()[start - 1].is_ascii_alphanumeric() && lower.as_bytes()[start - 1] != b'_';
        let mut cursor = start + key_lower.len();
        let bytes = header.as_bytes();
        while cursor < bytes.len() && bytes[cursor].is_ascii_whitespace() {
            cursor += 1;
        }
        let after_ok = cursor < bytes.len() && bytes[cursor] == b'=';
        if before_ok && after_ok {
            cursor += 1;
            while cursor < bytes.len() && bytes[cursor].is_ascii_whitespace() {
                cursor += 1;
            }
            if cursor < bytes.len() && bytes[cursor] == b'"' {
                cursor += 1;
                let value_start = cursor;
                while cursor < bytes.len() && bytes[cursor] != b'"' {
                    cursor += 1;
                }
                return Some(header[value_start..cursor].to_string());
            }
            let value_start = cursor;
            while cursor < bytes.len() && bytes[cursor] != b',' && !bytes[cursor].is_ascii_whitespace() {
                cursor += 1;
            }
            let value = &header[value_start..cursor];
            if !value.is_empty() {
                return Some(value.to_string());
            }
        }
        offset = start + key_lower.len();
    }
    None
}

fn parse_www_authenticate(header: &str) -> (Option<String>, Option<String>) {
    (
        extract_www_auth_param(header, "resource_metadata"),
        extract_www_auth_param(header, "scope"),
    )
}

fn tenant_template(expected: &str, received: &str) -> bool {
    let Ok(url) = reqwest::Url::parse(expected) else {
        return false;
    };
    if url.scheme() != "https" && url.scheme() != "http" {
        return false;
    }
    if !url.username().is_empty() || url.password().is_some() || url.query().is_some() || url.fragment().is_some() {
        return false;
    }
    let segments: Vec<&str> = url.path().split('/').collect();
    if segments.len() < 2 || segments[1].is_empty() {
        return false;
    }
    let mut suffix = String::from("/{tenantid}");
    for segment in &segments[2..] {
        suffix.push('/');
        suffix.push_str(segment);
    }
    format!("{}{}", url.origin().ascii_serialization(), suffix) == received
}

fn issuers_match(expected: &str, received: &str) -> bool {
    let trim_slash = |value: &str| value.trim_end_matches('/').to_string();
    trim_slash(expected) == trim_slash(received) || tenant_template(expected, received)
}

fn parse_authorization_server_metadata(value: &Value) -> Result<Value, String> {
    let Some(object) = value.as_object() else {
        return Err("authorization server metadata was not a JSON object".to_owned());
    };
    for key in ["issuer", "authorization_endpoint", "token_endpoint"] {
        if !object.get(key).and_then(Value::as_str).is_some_and(|text| !text.is_empty()) {
            return Err(format!("authorization server metadata is missing `{key}`"));
        }
    }
    for key in ["authorization_endpoint", "token_endpoint", "registration_endpoint"] {
        if let Some(endpoint) = object.get(key).and_then(Value::as_str) {
            validate_oauth_endpoint(endpoint)?;
        }
    }
    Ok(value.clone())
}

fn canonical_resource_url(raw: &str) -> Option<String> {
    let mut url = reqwest::Url::parse(raw).ok()?;
    url.set_fragment(None);
    Some(url.to_string())
}

fn resource_covers(requested: &str, configured: &str) -> bool {
    let (Ok(requested), Ok(configured)) = (reqwest::Url::parse(requested), reqwest::Url::parse(configured)) else {
        return false;
    };
    if requested.origin() != configured.origin() {
        return false;
    }
    let wanted = configured.path().trim_end_matches('/');
    let actual = requested.path().trim_end_matches('/');
    wanted.is_empty() || actual == wanted || actual.starts_with(&format!("{wanted}/"))
}

fn without_dial_params(resource: &str, configured: &str) -> Option<String> {
    let mut url = reqwest::Url::parse(resource).ok()?;
    let configured = reqwest::Url::parse(configured).ok()?;
    let configured_has_codemode = configured.query_pairs().any(|(key, _)| key == "codemode");
    let result_has_codemode = url.query_pairs().any(|(key, _)| key == "codemode");
    if url.origin() == configured.origin() && url.path() == configured.path() && !configured_has_codemode && result_has_codemode {
        let pairs: Vec<(String, String)> = url
            .query_pairs()
            .filter(|(key, _)| key != "codemode")
            .map(|(key, value)| (key.into_owned(), value.into_owned()))
            .collect();
        url.set_query(None);
        if !pairs.is_empty() {
            let mut query = url.query_pairs_mut();
            for (key, value) in pairs {
                query.append_pair(&key, &value);
            }
        }
    }
    Some(url.to_string())
}

fn select_resource(configured_url: &str, published: Option<&str>) -> Result<String, String> {
    let Some(published) = published.filter(|value| !value.is_empty()) else {
        return canonical_resource_url(configured_url).ok_or_else(|| format!("Invalid MCP server URL: {configured_url}"));
    };
    let mut requested = reqwest::Url::parse(configured_url).map_err(|_| format!("Invalid MCP server URL: {configured_url}"))?;
    requested.set_fragment(None);
    let requested_text = requested.to_string();
    if !resource_covers(&requested_text, published) {
        return Err(format!("Protected resource {published} does not cover {requested_text}"));
    }
    without_dial_params(published, &requested_text).ok_or_else(|| format!("Protected resource {published} is not a valid URL"))
}

fn mcp_registered_redirects(provider: &OAuthProviderConfig, redirect_uri: &str) -> Vec<String> {
    if let Some(explicit) = provider.redirect_uri.as_deref().filter(|value| !value.is_empty()) {
        return vec![explicit.to_owned()];
    }
    let localhost = redirect_uri.replacen("http://127.0.0.1:", "http://localhost:", 1);
    if localhost != redirect_uri {
        vec![redirect_uri.to_owned(), localhost]
    } else {
        vec![redirect_uri.to_owned()]
    }
}

fn existing_client_for_issuer(existing: Option<&Value>, issuer: &str, registered: &[String]) -> Option<Value> {
    let object = existing?.as_object()?;
    let client_id = object.get("client_id").and_then(Value::as_str).filter(|value| !value.is_empty())?;
    if let Some(client_issuer) = object.get("issuer").and_then(Value::as_str) {
        if !issuers_match(issuer, client_issuer) {
            return None;
        }
    }
    if let Some(redirect_uris) = object.get("redirect_uris").and_then(Value::as_array) {
        let listed: Vec<&str> = redirect_uris.iter().filter_map(Value::as_str).collect();
        if !registered.iter().all(|uri| listed.contains(&uri.as_str())) {
            return None;
        }
    }
    let mut client = object.clone();
    client.insert("client_id".to_owned(), Value::String(client_id.to_owned()));
    Some(Value::Object(client))
}

async fn discover_get_json(client: &reqwest::Client, provider: &OAuthProviderConfig, url: &str) -> Result<(u16, Option<Value>), String> {
    validate_oauth_endpoint_resolved(url).await?;
    let mut request = client.get(url).header(reqwest::header::ACCEPT, "application/json");
    for (name, value) in oauth_request_headers(provider, url) {
        request = request.header(name, value);
    }
    let response = request.send().await.map_err(|_| format!("request failed for {url}"))?;
    let status = response.status().as_u16();
    const MAX_OAUTH_METADATA_BYTES: usize = 1024 * 1024;
    let bytes = crate::upload::read_response_bounded(response, MAX_OAUTH_METADATA_BYTES)
        .await
        .map_err(|error| format!("failed to read OAuth metadata from {url}: {error}"))?;
    let text = String::from_utf8_lossy(&bytes);
    Ok((status, serde_json::from_str::<Value>(&text).ok()))
}

/// Validate OAuth discovery/authorization/token/registration endpoints:
/// HTTPS only, except loopback HTTP for local servers/tests; reject
/// credentials, fragments, link-local/private/metadata addresses.
fn oauth_ip_disallowed(ip: std::net::IpAddr) -> bool {
    match ip {
        std::net::IpAddr::V4(v4) => {
            let [a, b, ..] = v4.octets();
            v4.is_loopback()
                || v4.is_private()
                || v4.is_link_local()
                || v4.is_unspecified()
                || v4.is_multicast()
                || v4.is_broadcast()
                || a == 0
                || (a == 100 && (64..=127).contains(&b))
                || (a == 192 && b == 0)
                || (a == 198 && (18..=19).contains(&b))
                || (a == 198 && b == 51)
                || (a == 203 && b == 0)
                || a >= 240
        }
        std::net::IpAddr::V6(v6) => {
            if let Some(v4) = v6.to_ipv4_mapped() {
                return oauth_ip_disallowed(std::net::IpAddr::V4(v4));
            }
            if let Some(v4) = v6.to_ipv4() {
                return oauth_ip_disallowed(std::net::IpAddr::V4(v4));
            }
            let segments = v6.segments();
            v6.is_loopback()
                || v6.is_unspecified()
                || v6.is_unique_local()
                || v6.is_unicast_link_local()
                || v6.is_multicast()
                || (segments[0] == 0x2001 && segments[1] == 0x0db8)
                || (segments[0] == 0x0064 && segments[1] == 0xff9b)
                || segments[0] == 0x2002
        }
    }
}

fn validate_oauth_endpoint(raw: &str) -> Result<(), String> {
    let parsed = reqwest::Url::parse(raw).map_err(|_| format!("Invalid OAuth endpoint URL: {raw}"))?;
    if !parsed.username().is_empty() || parsed.password().is_some() || parsed.fragment().is_some() {
        return Err(format!("Invalid OAuth endpoint URL: {raw}"));
    }
    let Some(host) = parsed.host_str() else {
        return Err(format!("Invalid OAuth endpoint URL: {raw}"));
    };
    if host.ends_with('.') {
        return Err(format!("Invalid OAuth endpoint URL: {raw}"));
    }
    let host_lower = host.trim_matches(['[', ']']).to_ascii_lowercase();
    let parsed_ip = host_lower.parse::<std::net::IpAddr>().ok();
    let is_loopback = host_lower == "localhost"
        || parsed_ip.is_some_and(|ip| match ip {
            std::net::IpAddr::V4(v4) => v4.is_loopback(),
            std::net::IpAddr::V6(v6) => v6.is_loopback() || v6.to_ipv4_mapped().is_some_and(|v4| v4.is_loopback()),
        });
    match parsed.scheme() {
        "https" => {}
        "http" if is_loopback => {}
        _ => return Err(format!("OAuth endpoint must use HTTPS: {raw}")),
    }
    if let Some(ip) = parsed_ip {
        if !is_loopback && oauth_ip_disallowed(ip) {
            return Err(format!("OAuth endpoint uses a disallowed address: {raw}"));
        }
    }
    Ok(())
}

/// Like [`validate_oauth_endpoint`], also resolving non-literal hostnames
/// and rejecting any answer that points at loopback/private/link-local/
/// metadata addresses.
async fn validate_oauth_endpoint_resolved(raw: &str) -> Result<(), String> {
    validate_oauth_endpoint(raw)?;
    let parsed = reqwest::Url::parse(raw).map_err(|_| format!("Invalid OAuth endpoint URL: {raw}"))?;
    let Some(host) = parsed.host_str() else {
        return Err(format!("Invalid OAuth endpoint URL: {raw}"));
    };
    let normalized = host.trim_matches(['[', ']']).to_ascii_lowercase();
    if normalized == "localhost" || normalized.parse::<std::net::IpAddr>().is_ok() {
        return Ok(());
    }
    let port = parsed.port_or_known_default().unwrap_or(443);
    let addresses = tokio::net::lookup_host((normalized.as_str(), port))
        .await
        .map_err(|_| format!("OAuth endpoint host could not be resolved: {raw}"))?;
    let mut resolved_any = false;
    for address in addresses {
        resolved_any = true;
        let ip = address.ip();
        if ip.is_loopback() || oauth_ip_disallowed(ip) {
            return Err(format!("OAuth endpoint resolves to a disallowed address: {raw}"));
        }
    }
    if !resolved_any {
        return Err(format!("OAuth endpoint host could not be resolved: {raw}"));
    }
    Ok(())
}

async fn discover_authorization_server_metadata(
    client: &reqwest::Client,
    provider: &OAuthProviderConfig,
    auth_server_url: &str,
) -> Result<(Value, String), String> {
    validate_oauth_endpoint(auth_server_url)?;
    let parsed = reqwest::Url::parse(auth_server_url).map_err(|_| format!("Invalid authorization server URL: {auth_server_url}"))?;
    let origin = parsed.origin().ascii_serialization();
    let path = parsed.path().trim_end_matches('/').to_string();
    let encoded_path = if path.is_empty() && parsed.path() == "/" {
        String::new()
    } else {
        path.clone()
    };
    let mut candidates = vec![format!("{origin}/.well-known/oauth-authorization-server{encoded_path}")];
    if encoded_path.is_empty() {
        candidates.push(format!("{origin}/.well-known/openid-configuration"));
    } else {
        candidates.push(format!("{origin}{encoded_path}/.well-known/openid-configuration"));
        candidates.push(format!("{origin}/.well-known/openid-configuration{encoded_path}"));
    }
    let mut last_status = None;
    for candidate in candidates {
        match discover_get_json(client, provider, &candidate).await {
            Ok((200, Some(value))) => {
                let metadata = parse_authorization_server_metadata(&value)?;
                let issuer = metadata.get("issuer").and_then(Value::as_str).unwrap_or_default().to_string();
                if !issuers_match(auth_server_url, &issuer) {
                    return Err(format!("Issuer mismatch: expected {auth_server_url}, received {issuer}"));
                }
                return Ok((metadata, auth_server_url.to_owned()));
            }
            Ok((status, _)) => last_status = Some(status),
            Err(_) => last_status = Some(0),
        }
    }
    Err(match last_status {
        Some(status) if status != 0 => format!("Failed to discover authorization server metadata: HTTP {status}"),
        _ => "Failed to discover authorization server metadata".to_owned(),
    })
}

async fn probe_mcp_challenge(
    client: &reqwest::Client,
    provider: &OAuthProviderConfig,
    server_url: &str,
) -> (Option<String>, Option<String>) {
    let body = serde_json::json!({
        "jsonrpc": "2.0",
        "id": 0,
        "method": "initialize",
        "params": {
            "protocolVersion": "2025-11-25",
            "capabilities": {},
            "clientInfo": {"name": "opencode"}
        }
    })
    .to_string();
    let mut request = client
        .post(server_url)
        .header(reqwest::header::CONTENT_TYPE, "application/json")
        .header(reqwest::header::ACCEPT, "application/json, text/event-stream")
        .body(body);
    for (name, value) in oauth_request_headers(provider, server_url) {
        request = request.header(name, value);
    }
    let fut = async move {
        let response = request.send().await.ok()?;
        response
            .headers()
            .get(reqwest::header::WWW_AUTHENTICATE)
            .and_then(|value| value.to_str().ok())
            .map(str::to_owned)
    };
    let header: Option<String> = tokio::time::timeout(Duration::from_secs(5), fut).await.ok().flatten();
    header.map(|value| parse_www_authenticate(&value)).unwrap_or((None, None))
}

async fn discover_protected_resource(
    client: &reqwest::Client,
    provider: &OAuthProviderConfig,
    server_url: &str,
    challenge_resource_metadata: Option<&str>,
) -> Result<(Option<String>, Option<String>), String> {
    let mut candidates: Vec<String> = Vec::new();
    let mut explicit_challenge = false;
    if let Some(url) = challenge_resource_metadata.filter(|value| !value.is_empty()) {
        candidates.push(url.to_owned());
        explicit_challenge = true;
    } else if let Ok(parsed) = reqwest::Url::parse(server_url) {
        let origin = parsed.origin().ascii_serialization();
        let path = parsed.path().trim_end_matches('/');
        if !path.is_empty() {
            candidates.push(format!("{origin}/.well-known/oauth-protected-resource{path}"));
        }
        candidates.push(format!("{origin}/.well-known/oauth-protected-resource"));
    }
    let mut last_status = None;
    for candidate in candidates {
        match discover_get_json(client, provider, &candidate).await {
            Ok((200, Some(value))) if value.is_object() => {
                let resource = value.get("resource").and_then(Value::as_str).map(str::to_owned);
                let authorization_server = value
                    .get("authorization_servers")
                    .and_then(Value::as_array)
                    .and_then(|servers| servers.first())
                    .and_then(Value::as_str)
                    .map(str::to_owned);
                return Ok((resource, authorization_server));
            }
            Ok((status, _)) => {
                last_status = Some(status);
                if explicit_challenge && status != 200 {
                    return Err(format!("Failed to fetch protected resource metadata: HTTP {status}"));
                }
            }
            Err(error) => {
                if explicit_challenge {
                    return Err(error);
                }
            }
        }
    }
    if explicit_challenge {
        return Err(match last_status {
            Some(status) => format!("Failed to fetch protected resource metadata: HTTP {status}"),
            None => "Failed to fetch protected resource metadata".to_owned(),
        });
    }
    Ok((None, None))
}

async fn register_mcp_client(
    client: &reqwest::Client,
    provider: &OAuthProviderConfig,
    metadata: &Value,
    redirect_uri: &str,
    registered_redirects: &[String],
) -> Result<(String, Option<String>, Value), String> {
    let registration_endpoint = metadata
        .get("registration_endpoint")
        .and_then(Value::as_str)
        .filter(|value| !value.is_empty())
        .ok_or_else(|| "Authorization server does not support dynamic client registration".to_owned())?;
    validate_oauth_endpoint_resolved(registration_endpoint).await?;
    let mut body = serde_json::json!({
        "client_name": "opencode",
        "client_uri": "https://opencode.ai",
        "logo_uri": "https://opencode.ai/web-app-manifest-512x512.png",
        "redirect_uris": registered_redirects,
        "grant_types": ["authorization_code", "refresh_token"],
        "response_types": ["code"],
        "token_endpoint_auth_method": "none",
    });
    if !provider.scope.is_empty() {
        body["scope"] = Value::String(provider.scope.clone());
    }
    let mut request = client
        .post(registration_endpoint)
        .header(reqwest::header::ACCEPT, "application/json")
        .header(reqwest::header::CONTENT_TYPE, "application/json")
        .body(body.to_string());
    for (name, value) in oauth_request_headers(provider, registration_endpoint) {
        request = request.header(name, value);
    }
    let response = request
        .send()
        .await
        .map_err(|_| "dynamic client registration request failed".to_owned())?;
    let status = response.status().as_u16();
    const MAX_REGISTRATION_RESPONSE_BYTES: usize = 1024 * 1024;
    let bytes = crate::upload::read_response_bounded(response, MAX_REGISTRATION_RESPONSE_BYTES)
        .await
        .map_err(|error| format!("failed to read dynamic client registration response: {error}"))?;
    let text = String::from_utf8_lossy(&bytes);
    if status != 200 && status != 201 {
        return Err(format!("dynamic client registration failed: HTTP {status}"));
    }
    let value: Value = serde_json::from_str(&text).map_err(|_| "dynamic client registration returned invalid JSON".to_owned())?;
    let object = value
        .as_object()
        .ok_or_else(|| "dynamic client registration response was not an object".to_owned())?;
    let client_id = object
        .get("client_id")
        .and_then(Value::as_str)
        .filter(|value| !value.is_empty())
        .ok_or_else(|| "dynamic client registration missing client_id".to_owned())?
        .to_owned();
    let client_secret = object
        .get("client_secret")
        .and_then(Value::as_str)
        .filter(|value| !value.is_empty())
        .map(str::to_owned);
    let mut stored = object.clone();
    stored.insert("client_id".to_owned(), Value::String(client_id.clone()));
    let _ = registered_redirects;
    let _ = redirect_uri;
    Ok((client_id, client_secret, Value::Object(stored)))
}

impl OAuthProviderConfig {
    /// Resolve dynamic MCP OAuth metadata, client registration and resource
    /// indicator once the callback listener has chosen `redirect_uri`
    /// (upstream `McpOAuth.authorize`: challenge probe, RFC 9728 protected
    /// resource metadata, RFC 8414/OIDC authorization server metadata with
    /// trailing-slash and Entra `{tenantid}` issuer tolerance, CIMD/DCR).
    pub async fn resolve_mcp_discovery(&mut self, redirect_uri: &str, existing_client: Option<&Value>) -> Result<(), String> {
        let Some(server_url) = self.server_url.clone() else {
            return Ok(());
        };
        if self.explicit_endpoints {
            return Ok(());
        }
        let client = oauth_http_client();
        // Probe the MCP endpoint's 401 challenge for `resource_metadata` and
        // requested scope; unreachable/unauthenticated endpoints are tolerated.
        let challenge_header = probe_mcp_challenge(&client, self, &server_url).await;
        let challenge_scope = challenge_header.1.clone();
        let (published_resource, auth_server_option, metadata, auth_server_url, configured_metadata) =
            if let Some(metadata_url) = self.configured_metadata_url.clone() {
                let (status, value) = discover_get_json(&client, self, &metadata_url).await?;
                if status != 200 {
                    return Err(format!("HTTP {status} trying to load OAuth authorization server metadata"));
                }
                let metadata = parse_authorization_server_metadata(
                    value
                        .as_ref()
                        .ok_or_else(|| "authorization server metadata was not valid JSON".to_owned())?,
                )?;
                let issuer = metadata.get("issuer").and_then(Value::as_str).unwrap_or_default().to_owned();
                (None, None, metadata, issuer, true)
            } else {
                let (published_resource, authorization_server) =
                    discover_protected_resource(&client, self, &server_url, challenge_header.0.as_deref()).await?;
                let auth_server = authorization_server.unwrap_or_else(|| {
                    reqwest::Url::parse(&server_url)
                        .map(|url| format!("{}/", url.origin().ascii_serialization()))
                        .unwrap_or_else(|_| server_url.clone())
                });
                let (metadata, auth_server_url) = match discover_authorization_server_metadata(&client, self, &auth_server).await {
                    Ok(found) => found,
                    Err(error) => return Err(error),
                };
                (published_resource, Some(auth_server), metadata, auth_server_url, false)
            };
        let resource = select_resource(&server_url, published_resource.as_deref())?;
        let issuer = metadata.get("issuer").and_then(Value::as_str).unwrap_or_default().to_owned();
        let authorize_url = metadata
            .get("authorization_endpoint")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_owned();
        let token_url = metadata
            .get("token_endpoint")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_owned();
        if let Ok(parsed) = reqwest::Url::parse(&authorize_url) {
            if parsed.scheme() != "http" && parsed.scheme() != "https" {
                return Err(format!(
                    "MCP server \"{server_url}\" returned a {}: authorization URL; only http and https are supported",
                    parsed.scheme()
                ));
            }
            validate_oauth_endpoint(&authorize_url)?;
            validate_oauth_endpoint(&token_url)?;
        } else {
            return Err(format!("MCP server \"{server_url}\" returned an invalid authorization URL"));
        }

        let registered = mcp_registered_redirects(self, redirect_uri);
        self.registered_redirect_uris = registered.clone();
        if self.client_id.is_empty() {
            if let Some(client) = existing_client_for_issuer(existing_client, &issuer, &registered) {
                if let Some(client_id) = client.get("client_id").and_then(Value::as_str) {
                    self.client_id = client_id.to_owned();
                }
                if self.client_secret.is_none() {
                    self.client_secret = client.get("client_secret").and_then(Value::as_str).map(str::to_owned);
                }
                self.client_metadata = Some(client);
            } else {
                let supports_none = metadata
                    .get("token_endpoint_auth_methods_supported")
                    .and_then(Value::as_array)
                    .is_some_and(|methods| methods.iter().any(|method| method.as_str() == Some("none")));
                let cimd_supported = metadata.get("client_id_metadata_document_supported").and_then(Value::as_bool) == Some(true);
                if self.redirect_uri.is_none() && cimd_supported && supports_none {
                    self.client_id = MCP_CLIENT_METADATA_URL.to_owned();
                    self.client_metadata = Some(serde_json::json!({
                        "client_id": MCP_CLIENT_METADATA_URL,
                        "issuer": issuer,
                    }));
                } else {
                    let (client_id, client_secret, mut stored) =
                        register_mcp_client(&client, self, &metadata, redirect_uri, &registered).await?;
                    if let Some(object) = stored.as_object_mut() {
                        object.insert("issuer".to_owned(), Value::String(issuer.clone()));
                    }
                    self.client_id = client_id;
                    self.client_secret = client_secret;
                    self.client_metadata = Some(stored);
                }
            }
        }

        let mut scope = if self.scope.trim().is_empty() {
            challenge_scope.clone().unwrap_or_default()
        } else {
            self.scope.clone()
        };
        let supports_offline = metadata
            .get("scopes_supported")
            .and_then(Value::as_array)
            .is_some_and(|scopes| scopes.iter().any(|scope| scope == "offline_access"));
        if supports_offline && !scope.split_whitespace().any(|item| item == "offline_access") {
            if scope.is_empty() {
                scope = "offline_access".to_owned();
            } else {
                scope.push_str(" offline_access");
            }
        }
        self.scope = scope;
        self.authorize_url = authorize_url;
        self.token_url = token_url.clone();
        self.refresh_url = token_url;
        self.resource = Some(resource.clone());
        self.issuer = Some(issuer);
        self.discovery = if configured_metadata {
            None
        } else {
            Some(serde_json::json!({
                "authorizationServer": auth_server_option.unwrap_or(auth_server_url),
                "resource": resource,
            }))
        };
        Ok(())
    }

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
                    server_headers: Vec::new(),
                    server_origin: None,
                    server_url: None,
                    configured_metadata_url: None,
                    explicit_endpoints: true,
                    resource: None,
                    issuer: None,
                    discovery: None,
                    client_metadata: None,
                    registered_redirect_uris: Vec::new(),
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
    if let Some(resource) = provider.resource.as_deref().filter(|value| !value.is_empty()) {
        fields.push(("resource", resource.to_owned()));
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
    if provider.integration_id.starts_with("mcp_") && !provider.scope.is_empty() {
        fields.push(("scope", provider.scope.clone()));
    }
    if let Some(resource) = provider.resource.as_deref().filter(|value| !value.is_empty()) {
        fields.push(("resource", resource.to_owned()));
    }
    form_encode_owned(&fields)
}

fn random_bytes(count: usize) -> Vec<u8> {
    use ring::rand::SecureRandom as _;
    let mut buffer = vec![0u8; count];
    let rng = ring::rand::SystemRandom::new();
    rng.fill(&mut buffer).expect("system RNG must provide OAuth entropy");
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
        if let Some(resource) = provider.resource.as_deref().filter(|value| !value.is_empty()) {
            params.push(("resource", resource));
        }
        params.push(("code_challenge", code_challenge));
        params.push(("code_challenge_method", "S256"));
        params.push(("state", state));
        let google_offline = reqwest::Url::parse(&provider.authorize_url)
            .ok()
            .is_some_and(|url| url.host_str() == Some("accounts.google.com") && !url.query_pairs().any(|(key, _)| key == "access_type"));
        if google_offline {
            params.push(("access_type", "offline"));
        }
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
    if let Some(error) = value.get("error") {
        let detail = error
            .as_str()
            .or_else(|| error.get("message").and_then(Value::as_str))
            .or_else(|| error.get("code").and_then(Value::as_str))?;
        let detail = truncate_detail(detail);
        return (!detail.is_empty()).then_some(detail);
    }
    // Some authorization servers (awork) name the OAuth error in `code` instead of `error`:
    // `{code, description}`. Accept it so a rejected refresh still signs out.
    let code = value.get("code").and_then(Value::as_str).filter(|code| !code.is_empty())?;
    let description = value
        .get("description")
        .or_else(|| value.get("error_description"))
        .and_then(Value::as_str)
        .filter(|description| !description.is_empty());
    let detail = match description {
        Some(description) => format!("{code}: {description}"),
        None => code.to_owned(),
    };
    let detail = truncate_detail(&detail);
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
    crate::client_builder()
        .timeout(Duration::from_secs(DEFAULT_TOKEN_TIMEOUT_SECS))
        .redirect(reqwest::redirect::Policy::none())
        .user_agent(format!("opencode-rust/{}", env!("CARGO_PKG_VERSION")))
        .build()
        .unwrap_or_default()
}

fn url_origin(raw: &str) -> Option<String> {
    let url = reqwest::Url::parse(raw).ok()?;
    if url.scheme() != "http" && url.scheme() != "https" {
        return None;
    }
    Some(url.origin().ascii_serialization())
}

fn oauth_request_headers<'a>(provider: &'a OAuthProviderConfig, url: &str) -> Vec<(&'a str, &'a str)> {
    let same_origin = provider
        .server_origin
        .as_deref()
        .is_some_and(|origin| url_origin(url).as_deref() == Some(origin));
    if !same_origin {
        return Vec::new();
    }
    provider
        .server_headers
        .iter()
        .map(|(name, value)| (name.as_str(), value.as_str()))
        .collect()
}

async fn post_token_form(
    client: &reqwest::Client,
    provider: &OAuthProviderConfig,
    token_url: &str,
    form: String,
    fallback_refresh: Option<&str>,
    secrets: &[&str],
) -> Result<OAuthTokens, String> {
    if token_url.trim().is_empty() {
        return Err("token endpoint is not configured".to_owned());
    }
    validate_oauth_endpoint_resolved(token_url).await?;
    let mut headers = reqwest::header::HeaderMap::new();
    for (name, value) in oauth_request_headers(provider, token_url) {
        if let (Ok(name), Ok(value)) = (
            reqwest::header::HeaderName::from_bytes(name.as_bytes()),
            reqwest::header::HeaderValue::from_str(value),
        ) {
            headers.insert(name, value);
        }
    }
    headers.insert(
        reqwest::header::ACCEPT,
        reqwest::header::HeaderValue::from_static("application/json"),
    );
    headers.insert(
        reqwest::header::CONTENT_TYPE,
        reqwest::header::HeaderValue::from_static("application/x-www-form-urlencoded"),
    );
    let response = client
        .post(token_url)
        .headers(headers)
        .body(form)
        .send()
        .await
        .map_err(|_| "token request failed".to_owned())?;
    let status = response.status();
    const MAX_TOKEN_RESPONSE_BYTES: usize = 1024 * 1024;
    let bytes = crate::upload::read_response_bounded(response, MAX_TOKEN_RESPONSE_BYTES)
        .await
        .map_err(|error| {
            if error.starts_with("response exceeded") {
                error
            } else {
                "token response could not be read".to_owned()
            }
        })?;
    let text = String::from_utf8_lossy(&bytes);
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
    let mut tokens = post_token_form(client, provider, &provider.token_url, form, None, &secrets).await?;
    enrich_oauth_tokens(provider, &mut tokens);
    Ok(tokens)
}

fn enrich_oauth_tokens(provider: &OAuthProviderConfig, tokens: &mut OAuthTokens) {
    if !tokens.metadata.is_object() {
        tokens.metadata = serde_json::json!({});
    }
    let Some(metadata) = tokens.metadata.as_object_mut() else {
        return;
    };
    if let Some(server_url) = provider.server_url.as_deref().filter(|value| !value.is_empty()) {
        metadata.entry("serverUrl".to_owned()).or_insert_with(|| json!(server_url));
    }
    if let Some(issuer) = provider.issuer.as_deref().filter(|value| !value.is_empty()) {
        metadata.insert("issuer".to_owned(), json!(issuer));
    }
    if let Some(discovery) = &provider.discovery {
        metadata.insert("discovery".to_owned(), discovery.clone());
    }
    if let Some(client) = &provider.client_metadata {
        metadata.insert("client".to_owned(), client.clone());
    }
    if provider.integration_id.starts_with("mcp_") && !provider.scope.is_empty() && !metadata.contains_key("scope") {
        metadata.insert("scope".to_owned(), json!(provider.scope));
    }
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
    post_token_form(client, provider, &provider.refresh_url, form, Some(refresh_token), &secrets).await
}

#[derive(Debug, Clone)]
pub(crate) enum RefreshCredentialError {
    /// No client registration/secret information is stored; an active OAuth
    /// credential in this state cannot refresh and must be discarded on 401.
    NoClient,
    /// The authorization server rejected the refresh token or client
    /// (`invalid_grant`/`invalid_client`); the credential must be removed.
    Revoked { client: bool },
    /// Transport, HTTP 5xx, timeout, malformed response, or issuer mismatch:
    /// keep the stored credential.
    Unavailable,
}

/// Refresh an MCP credential value using its saved discovery/client/scope
/// metadata (upstream `McpOAuth.connectProvider` token refresh v2.6.6).
/// Refreshes through the authorization server metadata discovered from the
/// stored `discovery.authorizationServer`, falling back to the stored issuer.
/// `server_headers` are sent only to the MCP target's own origin by the
/// existing OAuth request-header helper.
pub(crate) async fn refresh_mcp_credential(
    credential_value: &Value,
    server_url: &str,
    server_headers: &[(String, String)],
) -> Result<OAuthTokens, RefreshCredentialError> {
    let refresh = credential_value
        .get("refresh")
        .and_then(Value::as_str)
        .filter(|refresh| !refresh.is_empty())
        .ok_or(RefreshCredentialError::NoClient)?;
    let metadata = credential_value
        .get("metadata")
        .filter(|metadata| metadata.is_object())
        .cloned()
        .unwrap_or_else(|| serde_json::json!({}));
    let client = metadata.get("client").filter(|client| client.is_object());
    let client_id = client
        .and_then(|client| client.get("client_id"))
        .and_then(Value::as_str)
        .filter(|id| !id.is_empty())
        .ok_or(RefreshCredentialError::NoClient)?
        .to_owned();
    let client_secret = client
        .and_then(|client| client.get("client_secret"))
        .and_then(Value::as_str)
        .filter(|secret| !secret.is_empty())
        .map(str::to_owned);
    let discovery = metadata.get("discovery").filter(|value| value.is_object());
    let auth_server = discovery
        .and_then(|value| value.get("authorizationServer"))
        .and_then(Value::as_str)
        .filter(|value| !value.is_empty())
        .map(str::to_owned)
        .or_else(|| {
            metadata
                .get("issuer")
                .and_then(Value::as_str)
                .filter(|value| !value.is_empty())
                .map(str::to_owned)
        })
        .or_else(|| {
            reqwest::Url::parse(server_url)
                .ok()
                .map(|url| format!("{}/", url.origin().ascii_serialization()))
        })
        .ok_or(RefreshCredentialError::Unavailable)?;
    let resource = discovery
        .and_then(|value| value.get("resource"))
        .and_then(Value::as_str)
        .filter(|value| !value.is_empty())
        .map(str::to_owned)
        .or_else(|| {
            metadata
                .get("resource")
                .and_then(Value::as_str)
                .filter(|value| !value.is_empty())
                .map(str::to_owned)
        });
    let scope = match metadata.get("scope") {
        Some(Value::String(scope)) => scope.clone(),
        Some(Value::Array(items)) => items.iter().filter_map(Value::as_str).collect::<Vec<_>>().join(" "),
        _ => String::new(),
    };
    let provider = OAuthProviderConfig {
        integration_id: "mcp_refresh".to_owned(),
        method_id: credential_value
            .get("methodID")
            .and_then(Value::as_str)
            .unwrap_or("oauth")
            .to_owned(),
        mode: "code",
        paste: false,
        instructions: String::new(),
        authorize_url: String::new(),
        token_url: String::new(),
        refresh_url: String::new(),
        client_id,
        client_secret,
        scope,
        redirect_uri: None,
        callback: OAuthCallbackPlan::None,
        server_headers: server_headers.to_vec(),
        server_origin: url_origin(server_url),
        server_url: Some(server_url.to_owned()),
        configured_metadata_url: None,
        explicit_endpoints: false,
        resource,
        issuer: metadata.get("issuer").and_then(Value::as_str).map(str::to_owned),
        discovery: metadata.get("discovery").cloned(),
        client_metadata: metadata.get("client").cloned(),
        registered_redirect_uris: Vec::new(),
    };
    let client = oauth_http_client();
    let (server_metadata, _) = discover_authorization_server_metadata(&client, &provider, &auth_server)
        .await
        .map_err(|_| RefreshCredentialError::Unavailable)?;
    let discovered_issuer = server_metadata.get("issuer").and_then(Value::as_str).unwrap_or_default();
    if let Some(stored_issuer) = metadata.get("issuer").and_then(Value::as_str).filter(|value| !value.is_empty()) {
        if !issuers_match(discovered_issuer, stored_issuer) && !issuers_match(stored_issuer, discovered_issuer) {
            return Err(RefreshCredentialError::Unavailable);
        }
    }
    let token_url = server_metadata
        .get("token_endpoint")
        .and_then(Value::as_str)
        .filter(|value| !value.is_empty())
        .ok_or(RefreshCredentialError::Unavailable)?;
    let mut provider = provider;
    provider.token_url = token_url.to_owned();
    provider.refresh_url = token_url.to_owned();
    let secrets = [refresh, provider.client_secret.as_deref().unwrap_or("")];
    let form = build_refresh_form(&provider, refresh);
    let result = post_token_form(&client, &provider, token_url, form, Some(refresh), &secrets).await;
    // Some authorization servers (Microsoft Entra ID) refuse a refresh that names no scope, and others
    // (Samokat) one that names any. Retry once without scope when the server explicitly refuses it.
    let result = match result {
        Err(error) if !provider.scope.is_empty() && error.to_ascii_lowercase().contains("invalid_scope") => {
            let mut unscoped = provider.clone();
            unscoped.scope.clear();
            let form = build_refresh_form(&unscoped, refresh);
            post_token_form(&client, &unscoped, token_url, form, Some(refresh), &secrets).await
        }
        other => other,
    };
    match result {
        Ok(mut tokens) => {
            if !tokens.metadata.is_object() {
                tokens.metadata = serde_json::json!({});
            }
            Ok(tokens)
        }
        Err(error) => {
            let lower = error.to_ascii_lowercase();
            let client = lower.contains("invalid_client") || lower.contains("unauthorized_client");
            if lower.contains("invalid_grant") || client {
                Err(RefreshCredentialError::Revoked { client })
            } else {
                Err(RefreshCredentialError::Unavailable)
            }
        }
    }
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

pub(crate) fn percent_decode_pub(input: &str, plus_as_space: bool) -> String {
    percent_decode(input, plus_as_space)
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
            server_headers: Vec::new(),
            server_origin: None,
            server_url: None,
            configured_metadata_url: None,
            explicit_endpoints: true,
            resource: None,
            issuer: None,
            discovery: None,
            client_metadata: None,
            registered_redirect_uris: Vec::new(),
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
    fn oauth_error_from_text_accepts_misnamed_code_shape_and_redacts() {
        let detail =
            oauth_error_from_text(r#"{"code":"invalid_grant","description":"echo refresh-secret"}"#).expect("misnamed code recognized");
        assert!(detail.contains("invalid_grant"), "detail: {detail}");
        assert_eq!(redact(&detail, &["refresh-secret"]), detail.replace("refresh-secret", "[redacted]"));
        assert!(!redact(&detail, &["refresh-secret"]).contains("refresh-secret"));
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
    #[test]
    fn issuer_tolerance_matches_only_trailing_slash_and_entra_template() {
        assert!(issuers_match("https://login.example/as", "https://login.example/as/"));
        assert!(issuers_match(
            "http://127.0.0.1:9/organizations/v2.0",
            "http://127.0.0.1:9/{tenantid}/v2.0"
        ));
        for bad in [
            "http://127.0.0.1:9/other/v2.0",
            "http://127.0.0.1:9/{tenant}/v2.0",
            "http://127.0.0.1:9/{tenantid}/v1.0",
            "http://127.0.0.1:9/{tenantid}",
            "http://127.0.0.1:9/{tenantid}/v2.0/",
            "http://127.0.0.1:9/{tenantid}/v2.0?x=1",
            "http://127.0.0.1:9/{tenantid}/v2.0#x",
            "https://login.example/{tenantid}/v2.0",
            "http://user@127.0.0.1:9/{tenantid}/v2.0",
        ] {
            assert!(
                !issuers_match("http://127.0.0.1:9/organizations/v2.0", bad),
                "unexpectedly accepted {bad}"
            );
        }
        assert!(!issuers_match("http://127.0.0.1:9/", "http://127.0.0.1:9/{tenantid}"));
        assert!(select_resource("http://127.0.0.1:9/mcp?oauth=initialize", Some("http://127.0.0.1:9/mcp")).is_ok());
        assert!(select_resource("http://127.0.0.1:9/mcp", Some("http://127.0.0.1:9/")).is_ok());
        assert!(select_resource("http://127.0.0.1:9/mcp", Some("http://127.0.0.1:9/other")).is_err());
    }

    #[tokio::test]
    async fn mcp_discovery_registers_client_and_sends_resource_scope() {
        use std::io::{Read, Write};
        use std::sync::{Arc, Mutex as StdMutex};
        let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("bind discovery mock");
        let port = listener.local_addr().unwrap().port();
        let origin = format!("http://127.0.0.1:{port}");
        let captured = Arc::new(StdMutex::new(Vec::<String>::new()));
        let sink = captured.clone();
        let origin_thread = origin.clone();
        std::thread::spawn(move || {
            for _ in 0..5 {
                let Ok((mut stream, _)) = listener.accept() else { break };
                let _ = stream.set_read_timeout(Some(Duration::from_secs(2)));
                let mut raw = Vec::new();
                let mut buf = [0u8; 4096];
                loop {
                    let Ok(read) = stream.read(&mut buf) else { break };
                    if read == 0 {
                        break;
                    }
                    raw.extend_from_slice(&buf[..read]);
                    if let Some(pos) = raw.windows(4).position(|w| w == b"\r\n\r\n") {
                        let headers = String::from_utf8_lossy(&raw[..pos]).to_string();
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
                let text = String::from_utf8_lossy(&raw).into_owned();
                sink.lock().unwrap().push(text.clone());
                let first = text.lines().next().unwrap_or("").to_string();
                let path = first.split_whitespace().nth(1).unwrap_or("").to_string();
                let path = path.split('?').next().unwrap_or("").to_string();
                let (status, extra_headers, body) = match (first.split_whitespace().next().unwrap_or(""), path.as_str()) {
                    ("POST", "/mcp") => (
                        401,
                        vec![(
                            "WWW-Authenticate",
                            format!("Bearer resource_metadata=\"{origin_thread}/prm\", scope=\"read\""),
                        )],
                        String::new(),
                    ),
                    ("GET", "/prm") => (
                        200,
                        vec![],
                        json!({
                            "resource": format!("{origin_thread}/mcp"),
                            "authorization_servers": [format!("{origin_thread}/as")]
                        })
                        .to_string(),
                    ),
                    ("GET", "/.well-known/oauth-authorization-server/as") => (
                        200,
                        vec![],
                        json!({
                            "issuer": format!("{origin_thread}/as"),
                            "authorization_endpoint": format!("{origin_thread}/as/authorize"),
                            "token_endpoint": format!("{origin_thread}/as/token"),
                            "registration_endpoint": format!("{origin_thread}/as/register"),
                            "response_types_supported": ["code"],
                            "token_endpoint_auth_methods_supported": ["client_secret_post"],
                            "scopes_supported": ["read", "offline_access"]
                        })
                        .to_string(),
                    ),
                    ("POST", "/as/register") => (200, vec![], json!({"client_id": "registered", "redirect_uris": []}).to_string()),
                    ("POST", "/as/token") => (
                        200,
                        vec![],
                        json!({"access_token": "a2", "token_type": "Bearer", "refresh_token": "r2", "expires_in": 3600}).to_string(),
                    ),
                    _ => (404, vec![], String::new()),
                };
                let mut response = format!(
                    "HTTP/1.1 {status} OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n",
                    body.len()
                );
                for (name, value) in extra_headers {
                    response.push_str(&format!("{name}: {value}\r\n"));
                }
                response.push_str("\r\n");
                response.push_str(&body);
                let _ = stream.write_all(response.as_bytes());
            }
        });

        let mut provider = test_provider("mcp_test", "oauth");
        provider.client_id.clear();
        provider.server_url = Some(format!("{origin}/mcp"));
        provider.server_origin = Some(origin.clone());
        provider.explicit_endpoints = false;
        provider.scope = "read".to_owned();
        provider
            .resolve_mcp_discovery("http://127.0.0.1:1234/callback", None)
            .await
            .expect("discovery");
        assert_eq!(provider.authorize_url, format!("{origin}/as/authorize"));
        assert_eq!(provider.token_url, format!("{origin}/as/token"));
        assert_eq!(provider.resource.as_deref(), Some(format!("{origin}/mcp").as_str()));
        assert_eq!(provider.issuer.as_deref(), Some(format!("{origin}/as").as_str()));
        assert_eq!(provider.scope, "read offline_access");
        assert_eq!(provider.client_id, "registered");
        assert_eq!(
            provider.discovery,
            Some(json!({"authorizationServer": format!("{origin}/as"), "resource": format!("{origin}/mcp")}))
        );
        let url = build_authorize_url(&provider, "http://127.0.0.1:1234/callback", "challenge", "state");
        assert!(
            url.contains(&format!("resource={}", form_encode(&format!("{origin}/mcp")))),
            "url: {url}"
        );
        assert!(url.contains("scope=read%20offline_access"), "url: {url}");

        let client = oauth_http_client();
        let tokens = exchange_code(&client, &provider, "code", "verifier", "http://127.0.0.1:1234/callback")
            .await
            .expect("exchange");
        assert_eq!(tokens.metadata["issuer"], json!(format!("{origin}/as")));
        assert_eq!(tokens.metadata["client"]["client_id"], json!("registered"));
        assert_eq!(tokens.metadata["scope"], json!("read offline_access"));
        assert_eq!(tokens.metadata["serverUrl"], json!(format!("{origin}/mcp")));
        let requests = captured.lock().unwrap().clone();
        let token_request = requests.last().expect("token request captured");
        assert!(
            token_request.contains("resource=http%3A%2F%2F127.0.0.1"),
            "token request: {token_request}"
        );
    }
}

#[cfg(test)]
mod endpoint_security_tests {
    use super::*;

    #[test]
    fn oauth_endpoint_rejects_mapped_metadata_private_and_trailing_dot_hosts() {
        assert!(validate_oauth_endpoint("https://[::ffff:169.254.169.254]/token").is_err());
        assert!(validate_oauth_endpoint("https://10.0.0.5/token").is_err());
        assert!(validate_oauth_endpoint("https://169.254.169.254/token").is_err());
        assert!(validate_oauth_endpoint("https://api.example.com./token").is_err());
        assert!(validate_oauth_endpoint("http://api.example.com/token").is_err());
        assert!(validate_oauth_endpoint("http://127.0.0.1:8080/token").is_ok());
        assert!(validate_oauth_endpoint("http://localhost:8080/token").is_ok());
        assert!(validate_oauth_endpoint("https://api.example.com/token").is_ok());
    }
}
