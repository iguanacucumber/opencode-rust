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

pub(crate) fn codemode_invalid_uri(raw_url: &str) -> axum::response::Response {
    (
        StatusCode::BAD_REQUEST,
        Json(json!({
            "status": 400,
            "body": {"message": format!("Invalid opencode URI \"{raw_url}\": use opencode:///api/..., for example \"opencode:///api/session\".")}
        })),
    )
        .into_response()
}

pub(crate) async fn codemode_dispatch_inner(
    s: &crate::AppState,
    method: &str,
    path: &str,
    query: &str,
    headers: HeaderMap,
    body: Value,
) -> (StatusCode, Value) {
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
    let text = String::from_utf8_lossy(&bytes).into_owned();
    let value: Value = serde_json::from_str(&text).unwrap_or(Value::String(text));
    (status, value)
}

pub(crate) async fn codemode_fetch(State(s): State<crate::AppState>, body: Option<Json<Value>>) -> impl IntoResponse {
    let b = body.map(|j| j.0).unwrap_or(json!({}));
    let raw_url = b.get("url").and_then(|v| v.as_str()).unwrap_or("").to_string();
    // Only `opencode:///api/...` is accepted (codemode/api.ts:34-37):
    // no host, nothing outside /api/.
    let Some(rest) = raw_url.strip_prefix("opencode:///") else {
        return codemode_invalid_uri(&raw_url);
    };
    let full = format!("/{rest}");
    let (mut path, query) = match full.split_once('?') {
        Some((p, q)) => (p.to_string(), q.to_string()),
        None => (full, String::new()),
    };
    if !path.starts_with("/api/") {
        return codemode_invalid_uri(&raw_url);
    }
    let method = b.get("method").and_then(|v| v.as_str()).unwrap_or("GET").to_uppercase();
    let session_id = b.get("sessionID").and_then(|v| v.as_str()).map(|x| x.to_string());
    // `/api/session/current` names the calling session (api.ts:38).
    if let Some(tail) = path.strip_prefix("/api/session/current") {
        if tail.is_empty() || tail.starts_with('/') {
            match &session_id {
                Some(id) => path = format!("/api/session/{id}{tail}"),
                None => {
                    return (
                        StatusCode::BAD_REQUEST,
                        Json(json!({
                            "status": 400,
                            "body": {"message": "opencode:///api/session/current requires sessionID (the calling session)"}
                        })),
                    )
                        .into_response();
                }
            }
        }
    }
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
    // Without a directory the server would answer for its own default
    // location, not the session's (fetch.ts:124-127).
    if !headers.contains_key("x-opencode-directory")
        && !query.contains("location[directory]=")
        && !query.contains("location%5Bdirectory%5D=")
    {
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
    // The script never sees the credential; the server adds its own
    // after handover (routes.ts:176,187).
    if let Some(pw) = &s.password {
        let cred = format!("Basic {}", base64_encode(format!("opencode:{pw}").as_bytes()));
        if let Ok(val) = axum::http::HeaderValue::try_from(cred) {
            headers.insert("authorization", val);
        }
    }
    let inner_body = b.get("body").cloned().unwrap_or(json!({}));
    let (status, value) = codemode_dispatch_inner(&s, &method, &path, &query, headers, inner_body).await;
    (status, Json(json!({"status": status.as_u16(), "body": value}))).into_response()
}
