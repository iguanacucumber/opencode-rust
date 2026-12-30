use super::*;

// ---- CodeMode `opencode://` self-router (minimal HTTP transport) ----
//
// Upstream has no HTTP endpoint for this: Code Mode JS `fetch` is
// intercepted in-process (core/src/codemode/fetch.ts:45,107-136),
// `CodeModeApi.path` rewrites `/api/session/current` to the calling
// session (core/src/codemode/api.ts:32-40), the server router injects
// its own Basic credential after handover (server/src/routes.ts:
// 176,187-191), and the session's directory is sent as
// `x-opencode-directory` (fetch.ts:124-127). POST /api/codemode/fetch
// is the black-box transport for that same dispatch: the outer auth
// gate still applies, the credential/directory are re-injected for
// the inner request, and it dispatches to the existing main.rs
// handlers. Only the routes codemode-api.test.ts calls are
// dispatchable; anything else is an honest 404 envelope, not a
// stubbed success. Executing arbitrary Code Mode JS remains
// unported (no JS runtime).

pub(crate) fn codemode_percent_encode(value: &str) -> String {
    let mut out = String::with_capacity(value.len());
    for b in value.bytes() {
        match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => out.push(b as char),
            _ => out.push_str(&format!("%{b:02X}")),
        }
    }
    out
}

pub(crate) fn codemode_invalid_uri_message(raw_url: &str) -> String {
    format!("Invalid opencode URI \"{raw_url}\": use opencode:///api/..., for example \"opencode:///api/session\".")
}

pub(crate) fn codemode_invalid_uri(raw_url: &str) -> axum::response::Response {
    (
        StatusCode::BAD_REQUEST,
        Json(json!({
            "status": 400,
            "body": {"message": codemode_invalid_uri_message(raw_url)}
        })),
    )
        .into_response()
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct CodemodeUrl {
    pub(crate) pathname: String,
    /// Raw query without the leading `?`; empty when no `?` is present.
    pub(crate) query: String,
    pub(crate) has_query: bool,
}

impl CodemodeUrl {
    pub(crate) fn search(&self) -> String {
        if self.has_query {
            format!("?{}", self.query)
        } else {
            String::new()
        }
    }
    pub(crate) fn full(&self) -> String {
        format!("{}{}", self.pathname, self.search())
    }
}

fn codemode_hex(b: u8) -> Option<u8> {
    match b {
        b'0'..=b'9' => Some(b - b'0'),
        b'a'..=b'f' => Some(b - b'a' + 10),
        b'A'..=b'F' => Some(b - b'A' + 10),
        _ => None,
    }
}

fn codemode_safe_subdelim(byte: u8) -> bool {
    matches!(
        byte,
        0x21 | 0x24 | 0x26 | 0x27 | 0x28 | 0x29 | 0x2A | 0x2B | 0x2C | 0x3A | 0x3D | 0x40 | 0x5B | 0x5D | 0x7C
    )
}

fn codemode_unreserved(byte: u8) -> bool {
    byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'.' | b'_' | b'~')
}

/// Canonicalize an `opencode:///api/...` URL exactly like upstream
/// `CodeModeApi.path` (api.ts): reject hosts, non-`/api/` paths, `\`/`;` in
/// the path, duplicate/trailing slashes, encoded unreserved characters and
/// invalid percent escapes; resolve dot segments; decode safe sub-delims and
/// uppercase other percent escapes.
pub(crate) fn codemode_canonical_url(raw_url: &str) -> Result<CodemodeUrl, String> {
    let invalid = || codemode_invalid_uri_message(raw_url);
    let rest = raw_url.strip_prefix("opencode://").ok_or_else(invalid)?;
    if !raw_url.starts_with("opencode:///") {
        return Err(invalid());
    }
    let rest_no_fragment = rest.split('#').next().unwrap_or("");
    let (raw_path, query, has_query) = match rest_no_fragment.split_once('?') {
        Some((path, query)) => (path, query, true),
        None => (rest_no_fragment, "", false),
    };
    if raw_path.contains(['\\', ';']) {
        return Err(invalid());
    }
    // Decode and validate percent escapes, then normalize safe sub-delims and
    // remaining escape casing.
    let bytes = raw_path.as_bytes();
    let mut decoded = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' {
            let hi = bytes.get(i + 1).copied().and_then(codemode_hex).ok_or_else(invalid)?;
            let lo = bytes.get(i + 2).copied().and_then(codemode_hex).ok_or_else(invalid)?;
            let byte = (hi << 4) | lo;
            if codemode_unreserved(byte) {
                return Err(invalid());
            }
            decoded.push(byte);
            i += 3;
        } else {
            decoded.push(bytes[i]);
            i += 1;
        }
    }
    if String::from_utf8(decoded).is_err() {
        return Err(invalid());
    }
    let mut canonical = String::with_capacity(raw_path.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' {
            let hi = codemode_hex(bytes[i + 1]).unwrap();
            let lo = codemode_hex(bytes[i + 2]).unwrap();
            let byte = (hi << 4) | lo;
            if codemode_safe_subdelim(byte) {
                canonical.push(byte as char);
            } else {
                canonical.push('%');
                canonical.push((bytes[i + 1] as char).to_ascii_uppercase());
                canonical.push((bytes[i + 2] as char).to_ascii_uppercase());
            }
            i += 3;
        } else {
            canonical.push(bytes[i] as char);
            i += 1;
        }
    }
    // Normalize literal `.`/`..` path segments like WHATWG URL parsing.
    let mut segments: Vec<&str> = Vec::new();
    for segment in canonical.split('/') {
        match segment {
            "." => {}
            ".." => {
                if segments.len() > 1 {
                    segments.pop();
                }
            }
            other => segments.push(other),
        }
    }
    let pathname = segments.join("/");
    if !pathname.starts_with("/api/") || pathname.contains("//") || pathname.ends_with('/') || pathname.is_empty() {
        return Err(invalid());
    }
    Ok(CodemodeUrl {
        pathname,
        query: query.to_string(),
        has_query,
    })
}

/// URLSearchParams pairs for a raw query string as stored in
/// [`CodemodeUrl::query`]. Mirrors `new URLSearchParams(search)` where
/// `search` includes its leading `?` (so `??auth_token=` has key
/// `?auth_token`).
fn codemode_query_pairs(query: &str) -> Vec<(String, String)> {
    let search = format!("?{query}");
    let body = search.strip_prefix('?').unwrap_or(&search);
    let decode = |raw: &str| -> String {
        let raw = raw.replace('+', " ");
        let bytes = raw.as_bytes();
        let mut out = Vec::with_capacity(bytes.len());
        let mut i = 0;
        while i < bytes.len() {
            if bytes[i] == b'%'
                && let (Some(hi), Some(lo)) = (
                    bytes.get(i + 1).copied().and_then(codemode_hex),
                    bytes.get(i + 2).copied().and_then(codemode_hex),
                )
            {
                out.push((hi << 4) | lo);
                i += 3;
                continue;
            }
            out.push(bytes[i]);
            i += 1;
        }
        String::from_utf8_lossy(&out).into_owned()
    };
    body.split('&')
        .filter(|piece| !piece.is_empty())
        .map(|piece| match piece.split_once('=') {
            Some((key, value)) => (decode(key), decode(value)),
            None => (decode(piece), String::new()),
        })
        .collect()
}

pub(crate) fn codemode_query_values(query: &str, key: &str) -> Vec<String> {
    codemode_query_pairs(query)
        .into_iter()
        .filter(|(candidate, _)| candidate == key)
        .map(|(_, value)| value)
        .collect()
}

pub(crate) fn codemode_query_get(query: &str, key: &str) -> Option<String> {
    codemode_query_values(query, key).into_iter().next()
}

pub(crate) fn codemode_query_has(query: &str, key: &str) -> bool {
    codemode_query_get(query, key).is_some()
}

/// Upstream `CodeModeApi.allowed` (api.ts): curated `METHOD /path` patterns.
const CODEMODE_ALLOWED: &[&str] = &[
    "GET /api/session",
    "POST /api/session",
    "GET /api/session/active",
    "GET /api/session/{sessionID}",
    "PATCH /api/session/{sessionID}",
    "DELETE /api/session/{sessionID}",
    "POST /api/session/{sessionID}/fork",
    "POST /api/session/{sessionID}/agent",
    "POST /api/session/{sessionID}/model",
    "POST /api/session/{sessionID}/prompt",
    "POST /api/session/{sessionID}/command",
    "POST /api/session/{sessionID}/synthetic",
    "POST /api/session/{sessionID}/compact",
    "POST /api/session/{sessionID}/interrupt",
    "POST /api/session/{sessionID}/generate",
    "POST /api/experimental/session/{sessionID}/wait",
    "GET /api/session/{sessionID}/context",
    "GET /api/session/{sessionID}/diff",
    "* /api/session/{sessionID}/inbox*",
    "GET /api/session/{sessionID}/message*",
    "GET /api/session/{sessionID}/form*",
    "POST /api/session/{sessionID}/form/{formID}/reply",
    "GET /api/session/{sessionID}/permission*",
    "GET /api/form",
    "GET /api/permission/request",
    "* /api/experimental/automation*",
    "GET /api/experimental/job",
    "POST /api/experimental/job/{id}/cancel",
    "* /api/location*",
    "* /api/project*",
    "* /api/worktree*",
    "* /api/vcs*",
    "GET /api/info",
    "GET /api/agent*",
    "GET /api/command",
    "GET /api/skill",
    "GET /api/model*",
    "GET /api/provider*",
    "GET /api/reference",
    "GET /api/experimental/usage/limits",
    "GET /api/mcp",
    "GET /api/mcp/resource",
    "POST /api/experimental/mcp/{server}/connect",
    "POST /api/experimental/mcp/{server}/disconnect",
    "GET /api/plugin",
    "POST /api/plugin/check",
    "* /api/experimental/generate/*",
    "* /api/experimental/blob*",
];

const CODEMODE_ALLOWED_METHODS: &[&str] = &["GET", "POST", "PUT", "PATCH", "DELETE"];
const CODEMODE_API_METHODS: &[&str] = &["DELETE", "GET", "HEAD", "OPTIONS", "PATCH", "POST", "PUT"];

pub(crate) fn codemode_api_method_allowed(method: &str) -> bool {
    CODEMODE_API_METHODS.contains(&method)
}

fn codemode_find_pattern(method: &str, target: &str, template: bool) -> Option<&'static str> {
    if !CODEMODE_ALLOWED_METHODS.contains(&method) {
        return None;
    }
    let actual = target.split('/').collect::<Vec<_>>();
    for &pattern in CODEMODE_ALLOWED {
        let (entry_method, raw) = pattern.split_once(' ')?;
        if entry_method != "*" && entry_method != method {
            continue;
        }
        let child_only = raw.ends_with("/*");
        let prefix = child_only || raw.ends_with('*');
        let base = if child_only {
            &raw[..raw.len() - 2]
        } else if prefix {
            &raw[..raw.len() - 1]
        } else {
            raw
        };
        let segments = base.split('/').collect::<Vec<_>>();
        let min = segments.len() + usize::from(child_only);
        if if prefix {
            actual.len() < min
        } else {
            actual.len() != segments.len()
        } {
            continue;
        }
        let matches = segments.iter().enumerate().all(|(i, expected)| {
            let segment = actual.get(i).copied().unwrap_or("");
            if !expected.starts_with('{') {
                return segment == *expected;
            }
            if template {
                return segment == *expected || segment == format!(":{}", &expected[1..expected.len() - 1]);
            }
            !segment.is_empty()
        });
        if matches {
            return Some(pattern);
        }
    }
    None
}

pub(crate) fn codemode_matched_pattern(method: &str, pathname: &str) -> Option<String> {
    let pattern = codemode_find_pattern(method, pathname, false)?;
    let (_, raw) = pattern.split_once(' ')?;
    let mut replaced = String::with_capacity(raw.len());
    let mut rest = raw;
    while let Some(start) = rest.find('{') {
        let Some(end_rel) = rest[start..].find('}') else {
            break;
        };
        let end = start + end_rel;
        replaced.push_str(&rest[..start]);
        replaced.push('*');
        rest = &rest[end + 1..];
    }
    replaced.push_str(rest);
    Some(format!("{method} {replaced}"))
}

pub(crate) fn codemode_disallowed(method: &str, route: &str) -> String {
    format!(
        "opencode:// does not expose {method} {route}. It only exposes a curated subset of the OpenCode API (see skill://opencode/api.md); use a built-in tool instead."
    )
}

/// Static routes whose case-folded spelling the upstream router resolves to
/// a route whose canonical static segments differ (the internal gate rejects
/// those with 403).
const CODEMODE_STATIC_ROUTES: &[&str] = &[
    "/api",
    "/api/info",
    "/api/location",
    "/api/location/reload",
    "/api/session",
    "/api/session/active",
    "/api/session/stats",
    "/api/credential",
    "/api/pair",
    "/api/vcs",
    "/api/vcs/status",
    "/api/vcs/diff",
    "/api/experimental/generate",
    "/api/experimental/session/stats",
    "/api/experimental/session/import",
    "/api/form",
    "/api/permission/request",
    "/api/mcp",
    "/api/mcp/resource",
    "/api/plugin",
    "/api/plugin/check",
];

fn codemode_static_noncanonical(pathname: &str) -> bool {
    if !pathname.bytes().any(|byte| byte.is_ascii_uppercase()) {
        return false;
    }
    let lower = pathname.to_ascii_lowercase();
    CODEMODE_STATIC_ROUTES.iter().any(|route| *route == lower)
}

fn codemode_strip_headers(headers: &mut HeaderMap) {
    for name in ["authorization", "cookie", "host", "origin"] {
        headers.remove(name);
    }
}

pub(crate) fn codemode_session_write_forbids_permissions(method: &str, pathname: &str, body: &Value) -> bool {
    let session_write = (method == "POST" && pathname == "/api/session")
        || (method == "PATCH" && {
            let mut parts = pathname.split('/');
            matches!(parts.next(), Some(""))
                && matches!(parts.next(), Some("api"))
                && matches!(parts.next(), Some("session"))
                && parts.next().is_some_and(|id| !id.is_empty() && !id.contains('/'))
                && parts.next().is_none()
        });
    session_write && body.as_object().is_some_and(|object| object.contains_key("permissions"))
}

pub(crate) async fn codemode_dispatch_inner(
    s: &crate::AppState,
    method: &str,
    path: &str,
    query: &str,
    headers: HeaderMap,
    body: Value,
) -> (StatusCode, Value) {
    if method != "OPTIONS" && (codemode_matched_pattern(method, path).is_none() || codemode_static_noncanonical(path)) {
        return (
            StatusCode::FORBIDDEN,
            json!({"_tag": "ForbiddenError", "message": codemode_disallowed(method, path)}),
        );
    }
    let resp = match (method, path) {
        ("GET", "/api/info") => crate::info(State(s.clone())).await.into_response(),
        ("GET", "/api/location") => crate::location(
            State(s.clone()),
            axum::extract::RawQuery(if query.is_empty() { None } else { Some(query.to_string()) }),
            headers,
        )
        .await
        .into_response(),
        ("POST", "/api/session") => crate::create_session(State(s.clone()), Some(Json(body))).await.into_response(),
        ("GET", _) if path.starts_with("/api/session/") && !path["/api/session/".len()..].contains('/') => {
            crate::get_session(State(s.clone()), Path(path["/api/session/".len()..].to_string()))
                .await
                .into_response()
        }
        _ => {
            return (
                StatusCode::NOT_FOUND,
                json!({"_tag": "NotFoundError", "message": format!("unsupported codemode path: {method} {path}")}),
            );
        }
    };
    let status = resp.status();
    let bytes = axum::body::to_bytes(resp.into_body(), usize::MAX).await.unwrap_or_default();
    let text = crate::simd::lossy_utf8_owned(&bytes);
    let value: Value = serde_json::from_str(&text).unwrap_or(Value::String(text));
    (status, value)
}

pub(crate) async fn codemode_fetch(State(s): State<crate::AppState>, body: Option<Json<Value>>) -> impl IntoResponse {
    let b = body.map(|j| j.0).unwrap_or(json!({}));
    let raw_url = b.get("url").and_then(|v| v.as_str()).unwrap_or("").to_string();
    let url = match codemode_canonical_url(&raw_url) {
        Ok(url) => url,
        Err(message) => return codemode_invalid_uri(&raw_url).into_response(),
    };
    if codemode_query_has(&url.query, "auth_token") {
        return (
            StatusCode::BAD_REQUEST,
            Json(json!({
                "status": 400,
                "body": {"message": "opencode:// URLs cannot include the auth_token query parameter."}
            })),
        )
            .into_response();
    }
    let method = match b.get("method") {
        None | Some(Value::Null) => "GET".to_string(),
        Some(Value::String(value)) => value.to_uppercase(),
        Some(_) => {
            return (
                StatusCode::BAD_REQUEST,
                Json(json!({
                    "status": 400,
                    "body": {"message": "Unsupported HTTP method for opencode:// URLs."}
                })),
            )
                .into_response();
        }
    };
    if !codemode_api_method_allowed(&method) {
        return (
            StatusCode::BAD_REQUEST,
            Json(json!({
                "status": 400,
                "body": {"message": format!("Unsupported HTTP method \"{method}\" for opencode:// URLs.")}
            })),
        )
            .into_response();
    }
    let session_id = b.get("sessionID").and_then(|v| v.as_str()).map(|x| x.to_string());
    let mut headers = HeaderMap::new();
    if let Some(obj) = b.get("headers").and_then(|v| v.as_object()) {
        for (k, v) in obj {
            if let Some(vs) = v.as_str() {
                if let Ok(name) = axum::http::HeaderName::try_from(k.as_str()) {
                    if let Ok(val) = axum::http::HeaderValue::try_from(vs) {
                        headers.insert(name, val);
                    }
                }
            }
        }
    }
    codemode_strip_headers(&mut headers);
    // Without a directory the server would answer for its own default
    // location, not the session's (fetch.ts:124-127).
    let header_directory_empty = headers
        .get("x-opencode-directory")
        .and_then(|value| value.to_str().ok())
        .is_none_or(str::is_empty);
    let query_directory = codemode_query_get(&url.query, "location[directory]");
    if header_directory_empty && query_directory.as_deref().is_none_or(str::is_empty) {
        if let Some(id) = &session_id {
            if let Some(info) = s.engine.get(id) {
                if let Some(dir) = info.get("location").and_then(|l| l.get("directory")).and_then(|d| d.as_str()) {
                    if let Ok(val) = axum::http::HeaderValue::try_from(codemode_percent_encode(dir)) {
                        headers.insert("x-opencode-directory", val);
                    }
                }
            }
        }
    }
    if method != "GET" && method != "HEAD" && !headers.contains_key("content-type") {
        if let Ok(val) = axum::http::HeaderValue::try_from("application/json") {
            headers.insert("content-type", val);
        }
    }
    // The script never sees the credential; the server adds its own
    // after handover (routes.ts:176,187).
    if let Some(pw) = &s.password {
        let cred = format!("Basic {}", base64_encode(format!("opencode:{pw}").as_bytes()));
        if let Ok(val) = axum::http::HeaderValue::try_from(cred) {
            headers.insert("authorization", val);
        }
    }
    let inner_body = if method == "GET" || method == "HEAD" {
        json!({})
    } else {
        b.get("body").cloned().unwrap_or(json!({}))
    };
    if codemode_session_write_forbids_permissions(&method, &url.pathname, &inner_body) {
        return (
            StatusCode::BAD_REQUEST,
            Json(json!({
                "status": 400,
                "body": {"message": "opencode:// cannot set session permissions."}
            })),
        )
            .into_response();
    }
    let (status, value) = codemode_dispatch_inner(&s, &method, &url.pathname, &url.query, headers, inner_body).await;
    (status, Json(json!({"status": status.as_u16(), "body": value}))).into_response()
}

/// In-process `opencode:///api/...` dispatch used by the Code Mode JS runtime
/// (`fetch`). Mirrors `codemode_fetch`'s rewrite/header/credential handling and
/// returns the Response payload shape the JS host builds its `Response` from.
pub(crate) async fn codemode_host_fetch(
    engine: &crate::session::Engine,
    raw_url: &str,
    method: &str,
    header_values: Value,
    body_value: Option<Value>,
    session_id: Option<&str>,
) -> Result<Value, String> {
    let url = codemode_canonical_url(raw_url)?;
    if codemode_query_has(&url.query, "auth_token") {
        return Err("opencode:// URLs cannot include the auth_token query parameter.".to_string());
    }
    let method = method.to_uppercase();
    if !codemode_api_method_allowed(&method) {
        return Err(format!("Unsupported HTTP method \"{method}\" for opencode:// URLs."));
    }
    if codemode_matched_pattern(&method, &url.pathname).is_none() {
        return Err(codemode_disallowed(&method, &url.pathname));
    }
    let directory = session_id
        .map(|id| engine.session_directory(id))
        .unwrap_or_else(|| engine.directory.clone());
    let Some(engine_arc) = engine.self_arc() else {
        return Err("opencode:// URLs are unavailable in this environment.".to_string());
    };
    let Some(state) = crate::app_state_for_engine(&engine_arc) else {
        return Err("opencode:// URLs are unavailable in this environment.".to_string());
    };
    let mut headers = HeaderMap::new();
    if let Some(obj) = header_values.as_object() {
        for (key, value) in obj {
            if let Some(value) = value.as_str() {
                if let Ok(name) = axum::http::HeaderName::try_from(key.as_str()) {
                    if let Ok(value) = axum::http::HeaderValue::try_from(value) {
                        headers.insert(name, value);
                    }
                }
            }
        }
    }
    codemode_strip_headers(&mut headers);
    let header_directory_empty = headers
        .get("x-opencode-directory")
        .and_then(|value| value.to_str().ok())
        .is_none_or(str::is_empty);
    let query_directory = codemode_query_get(&url.query, "location[directory]");
    if header_directory_empty && query_directory.as_deref().is_none_or(str::is_empty) {
        if let Some(id) = session_id {
            let want = engine
                .find_info_public(id)
                .and_then(|info| info.pointer("/location/directory").and_then(Value::as_str).map(str::to_string))
                .unwrap_or_else(|| directory.clone());
            if let Ok(value) = axum::http::HeaderValue::try_from(codemode_percent_encode(&want)) {
                headers.insert("x-opencode-directory", value);
            }
        }
    }
    if method != "GET" && method != "HEAD" && !headers.contains_key("content-type") {
        if let Ok(value) = axum::http::HeaderValue::try_from("application/json") {
            headers.insert("content-type", value);
        }
    }
    if let Some(password) = &state.password {
        let credential = format!("Basic {}", base64_encode(format!("opencode:{password}").as_bytes()));
        if let Ok(value) = axum::http::HeaderValue::try_from(credential) {
            headers.insert("authorization", value);
        }
    }
    let inner_body = match body_value {
        Some(Value::Object(obj)) if obj.contains_key("encoding") && obj.contains_key("value") => {
            let encoding = obj.get("encoding").and_then(Value::as_str).unwrap_or("text");
            let value = obj.get("value").and_then(Value::as_str).unwrap_or("");
            let text = if encoding == "base64" {
                let bytes = crate::session::base64_decode(value).unwrap_or_default();
                crate::simd::lossy_utf8_owned(&bytes)
            } else {
                value.to_string()
            };
            serde_json::from_str::<Value>(&text).unwrap_or(Value::String(text))
        }
        Some(other) => other,
        None => json!({}),
    };
    let inner_body = if method == "GET" || method == "HEAD" {
        json!({})
    } else {
        inner_body
    };
    if codemode_session_write_forbids_permissions(&method, &url.pathname, &inner_body) {
        return Err("opencode:// cannot set session permissions.".to_string());
    }
    let (status, value) = codemode_dispatch_inner(&state, &method, &url.pathname, &url.query, headers, inner_body).await;
    let body_text = serde_json::to_string(&value).unwrap_or_else(|_| "null".to_string());
    let body_b64 = base64_encode(body_text.as_bytes());
    Ok(json!({
        "status": status.as_u16(),
        "statusText": status.canonical_reason().unwrap_or(""),
        "headers": {"content-type": "application/json"},
        "bodyText": body_text,
        "bodyBase64": body_b64,
        "url": format!("http://opencode.local{}", url.full()),
    }))
}
