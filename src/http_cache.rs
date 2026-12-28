//! HTTP cache validators and compression parity middleware.
//!
//! Mirrors upstream `packages/server/src/middleware/etag.ts` and the explicit
//! `compressEventStream` wrapper in `process.ts`: weak SHA-256 ETags for the
//! allowlisted buffered JSON catalog endpoints, 304 handling, gzip response
//! compression (including per-frame flushed SSE gzip on `/api/event`), and the
//! 60 second HTTP/1.1 keep-alive advertisement.

use axum::{
    body::Body,
    extract::Request,
    http::{HeaderMap, HeaderName, HeaderValue, Method, StatusCode, header},
    middleware::Next,
    response::Response,
};
use base64::Engine as _;
use flate2::{Compression, write::GzEncoder};
use futures_util::StreamExt as _;
use hyper::body::Body as _;
use sha2::{Digest as _, Sha256};
use std::io::Write as _;

const MAX_ETAG_BYTES: usize = 2 * 1024 * 1024;
const CACHEABLE_PATHS: &[&str] = &[
    "/api/config",
    "/api/config/shell",
    "/api/model",
    "/api/provider",
    "/api/agent",
    "/api/skill",
    "/api/project",
    "/api/location",
];

fn cacheable_path(path: &str) -> bool {
    CACHEABLE_PATHS.contains(&path)
}

fn is_json_content_type(value: &str) -> bool {
    let media = value.split(';').next().unwrap_or("").trim().to_ascii_lowercase();
    media == "application/json" || media.ends_with("+json")
}

fn is_event_stream(value: &str) -> bool {
    value
        .split(';')
        .next()
        .unwrap_or("")
        .trim()
        .eq_ignore_ascii_case("text/event-stream")
}

/// RFC 9110 §5.2: repeated list fields are equivalent to one comma-separated
/// field in wire order. Keep the single-field path allocation-free.
pub(crate) fn list_header(headers: &HeaderMap, name: HeaderName) -> Option<HeaderValue> {
    let mut values = headers.get_all(name).iter().peekable();
    let first = values.next()?;
    if values.peek().is_none() {
        return Some(first.clone());
    }
    let mut combined = first.to_str().ok()?.to_owned();
    for value in values {
        combined.push_str(", ");
        combined.push_str(value.to_str().ok()?);
    }
    HeaderValue::from_str(&combined).ok()
}

fn cache_directive(headers: &HeaderMap, directive: &str) -> bool {
    headers
        .get_all(header::CACHE_CONTROL)
        .iter()
        .filter_map(|value| value.to_str().ok())
        .any(|value| {
            value
                .split(|c: char| c.is_ascii_whitespace() || c == ',' || c == '=')
                .any(|part| part.eq_ignore_ascii_case(directive))
        })
}

fn strip_weak(tag: &str) -> &str {
    let trimmed = tag.trim();
    if trimmed.starts_with("W/") || trimmed.starts_with("w/") {
        &trimmed[2..]
    } else {
        trimmed
    }
}

/// RFC 9110 weak If-None-Match comparison matching upstream's strict list
/// parser (an invalid member makes the whole header a miss).
pub(crate) fn matches_if_none_match(header: Option<&str>, etag: &str) -> bool {
    let Some(raw) = header else {
        return false;
    };
    let trimmed = raw.trim();
    if trimmed == "*" {
        return true;
    }
    let target = strip_weak(etag);
    let bytes = trimmed.as_bytes();
    let mut i = 0usize;
    let mut matched = false;
    while i < bytes.len() {
        while i < bytes.len() && matches!(bytes[i], b' ' | b'\t' | b',') {
            i += 1;
        }
        if i >= bytes.len() {
            break;
        }
        if matches!(bytes[i], b'W' | b'w') && bytes.get(i + 1) == Some(&b'/') {
            i += 2;
        }
        if bytes.get(i) != Some(&b'"') {
            return false;
        }
        let Some(close_rel) = bytes[i + 1..].iter().position(|b| *b == b'"') else {
            return false;
        };
        let close = i + 1 + close_rel;
        if &trimmed[i..=close] == target {
            matched = true;
        }
        i = close + 1;
        while i < bytes.len() && matches!(bytes[i], b' ' | b'\t') {
            i += 1;
        }
        if i < bytes.len() {
            if bytes[i] != b',' {
                return false;
            }
            i += 1;
        }
    }
    matched
}

fn merge_vary(existing: Option<&str>, additions: &[&str]) -> String {
    let Some(existing) = existing.filter(|v| !v.trim().is_empty()) else {
        return additions.join(", ");
    };
    let mut tokens: Vec<String> = existing
        .split(',')
        .map(|token| token.trim().to_string())
        .filter(|token| !token.is_empty())
        .collect();
    if tokens.iter().any(|token| token == "*") {
        return "*".to_string();
    }
    let seen: Vec<String> = tokens.iter().map(|t| t.to_ascii_lowercase()).collect();
    for addition in additions {
        if !seen.iter().any(|token| token == &addition.to_ascii_lowercase()) {
            tokens.push((*addition).to_string());
        }
    }
    tokens.join(", ")
}

pub(crate) fn set_vary(headers: &mut HeaderMap, additions: &[&str]) {
    let existing = list_header(headers, header::VARY);
    let merged = merge_vary(existing.as_ref().and_then(|v| v.to_str().ok()), additions);
    if let Ok(value) = HeaderValue::from_str(&merged) {
        headers.insert(header::VARY, value);
    }
}

fn accepts_explicit_gzip(header: Option<&str>) -> bool {
    let Some(header) = header else {
        return false;
    };
    let mut quality: Option<f64> = None;
    for part in header.split(',') {
        let member = part
            .trim()
            .to_ascii_lowercase()
            .split(';')
            .map(str::trim)
            .collect::<Vec<_>>()
            .join(";");
        if member.is_empty() {
            continue;
        }
        let (name, params) = match member.split_once(';') {
            Some((name, params)) => (name, Some(params)),
            None => (member.as_str(), None),
        };
        if name.is_empty()
            || !name.bytes().all(|b| {
                b.is_ascii_alphanumeric()
                    || matches!(
                        b,
                        b'!' | b'#' | b'$' | b'%' | b'&' | b'\'' | b'*' | b'+' | b'-' | b'.' | b'^' | b'_' | b'`' | b'|' | b'~'
                    )
            })
        {
            return false;
        }
        let mut q = 1.0f64;
        if let Some(params) = params {
            let mut valid = false;
            for param in params.split(';') {
                let param = param.trim();
                if param.is_empty() {
                    continue;
                }
                let Some(value) = param.strip_prefix("q=") else {
                    // Unknown parameters are tolerated by HTTP Accept-Encoding.
                    continue;
                };
                if !matches!(value, "0" | "1")
                    && !(value.starts_with("0.") && value[2..].len() <= 3 && value[2..].bytes().all(|b| b.is_ascii_digit()))
                    && !(value.starts_with("1.") && value[2..].len() <= 3 && value[2..].bytes().all(|b| b == b'0'))
                {
                    return false;
                }
                q = value.parse::<f64>().unwrap_or(0.0);
                valid = true;
            }
            let _ = valid;
        }
        if name == "gzip" {
            quality = Some(q);
        }
    }
    quality.is_some_and(|q| q > 0.0)
}

fn compressible_content_type(value: &str) -> bool {
    let media = value.split(';').next().unwrap_or("").trim().to_ascii_lowercase();
    media.starts_with("text/")
        || media == "application/json"
        || media.ends_with("+json")
        || media == "application/javascript"
        || media == "application/xml"
        || media.ends_with("+xml")
        || media == "image/svg+xml"
}

/// Weak SHA-256 ETag matching the middleware's buffered-JSON format.
pub(crate) fn weak_etag(bytes: &[u8]) -> String {
    let digest = Sha256::digest(bytes);
    let encoded = base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(digest);
    format!("W/\"{encoded}\"")
}

fn gzip_bytes(bytes: &[u8]) -> Option<Vec<u8>> {
    let mut encoder = GzEncoder::new(Vec::new(), Compression::new(6));
    encoder.write_all(bytes).ok()?;
    encoder.finish().ok()
}

fn gzip_event_stream(body: Body) -> Body {
    struct State {
        stream: futures_util::stream::BoxStream<'static, Result<bytes::Bytes, axum::Error>>,
        encoder: Option<GzEncoder<Vec<u8>>>,
        done: bool,
    }
    let state = State {
        stream: body.into_data_stream().boxed(),
        encoder: Some(GzEncoder::new(Vec::new(), Compression::new(6))),
        done: false,
    };
    let out = futures_util::stream::unfold(state, |mut state| async move {
        if state.done {
            return None;
        }
        match state.stream.next().await {
            Some(Ok(chunk)) => {
                let encoder = state.encoder.as_mut()?;
                if encoder.write_all(&chunk).is_err() || encoder.flush().is_err() {
                    return None;
                }
                let buf = encoder.get_mut();
                let bytes = std::mem::take(buf);
                if bytes.is_empty() {
                    // Keep pulling until the sync flush produced bytes.
                    return Some((Ok::<_, std::convert::Infallible>(bytes::Bytes::new()), state));
                }
                Some((Ok::<_, std::convert::Infallible>(bytes::Bytes::from(bytes)), state))
            }
            Some(Err(_)) => {
                state.done = true;
                None
            }
            None => {
                state.done = true;
                let encoder = state.encoder.take()?;
                let bytes = encoder.finish().ok()?;
                Some((Ok(bytes::Bytes::from(bytes)), state))
            }
        }
    });
    Body::from_stream(out)
}

/// Combined middleware equivalent to upstream `compressEventStream` +
/// `etagMiddleware` + buffered response compression.
pub async fn cache_compression_middleware(req: Request, next: Next) -> Response {
    let method = req.method().clone();
    let accept_encoding = list_header(req.headers(), header::ACCEPT_ENCODING);
    let if_none_match_header = list_header(req.headers(), header::IF_NONE_MATCH);
    let path = req.uri().path();
    let raw_origin_form = req.uri().scheme().is_none() && req.uri().authority().is_none() && path.starts_with('/');
    let is_event_path = path == "/api/event";
    let cacheable = cacheable_path(path);
    let is_head = method == Method::HEAD;
    let mut req = req;
    // Axum's `get()` method router answers HEAD by stripping the GET body
    // before outer middleware runs, which would hash an empty body into a
    // different ETag. Re-run the GET handler for allowlisted cacheable
    // HEADs and strip the body again after validators/compression.
    if is_head && raw_origin_form && cacheable {
        *req.method_mut() = Method::GET;
    }

    let mut resp = next.run(req).await;

    // `/api/event`: add Vary: Accept-Encoding always; gzip explicitly with
    // per-frame sync flush when the client asks for gzip by name.
    if method == Method::GET && raw_origin_form && is_event_path {
        let is_sse = resp
            .headers()
            .get(header::CONTENT_TYPE)
            .and_then(|v| v.to_str().ok())
            .is_some_and(is_event_stream);
        if resp.status() == StatusCode::OK && is_sse {
            set_vary(resp.headers_mut(), &["Accept-Encoding"]);
            let accept_gzip = accepts_explicit_gzip(accept_encoding.as_ref().and_then(|v| v.to_str().ok()));
            if accept_gzip && !resp.headers().contains_key(header::CONTENT_ENCODING) {
                let body = std::mem::replace(resp.body_mut(), Body::empty());
                *resp.body_mut() = gzip_event_stream(body);
                resp.headers_mut().remove(header::CONTENT_LENGTH);
                resp.headers_mut()
                    .insert(header::CONTENT_ENCODING, HeaderValue::from_static("gzip"));
                set_vary(resp.headers_mut(), &["Accept-Encoding"]);
            }
        }
        return resp;
    }

    // Weak ETag + conditional 304 for buffered JSON catalog responses <= 2 MiB.
    let etag_allowed = matches!(method, Method::GET | Method::HEAD)
        && raw_origin_form
        && cacheable
        && resp.status() == StatusCode::OK
        && !resp.headers().contains_key(header::ETAG)
        && !resp.headers().contains_key(header::CONTENT_ENCODING)
        && !cache_directive(resp.headers(), "no-store");
    let mut skip_etag = !etag_allowed;
    if etag_allowed {
        let ct = resp.headers().get(header::CONTENT_TYPE).and_then(|v| v.to_str().ok()).unwrap_or("");
        if !is_json_content_type(ct) {
            skip_etag = true;
        }
    }
    if !skip_etag {
        let body_len = resp.body().size_hint().exact();
        if body_len.is_none_or(|len| len as usize > MAX_ETAG_BYTES) {
            skip_etag = true;
        }
    }
    if !skip_etag {
        let body = std::mem::replace(resp.body_mut(), Body::empty());
        match axum::body::to_bytes(body, MAX_ETAG_BYTES + 1).await {
            Ok(bytes) if bytes.len() <= MAX_ETAG_BYTES => {
                let etag = weak_etag(&bytes);
                let cache_control_was_set = resp.headers().contains_key(header::CACHE_CONTROL);
                let headers = resp.headers_mut();
                headers.insert(header::ETAG, HeaderValue::from_str(&etag).expect("etag ascii"));
                if !cache_control_was_set {
                    headers.insert(header::CACHE_CONTROL, HeaderValue::from_static("no-cache"));
                }
                set_vary(headers, &["Accept-Encoding", "Authorization", "X-OpenCode-Directory"]);
                let if_none_match = if_none_match_header.as_ref().and_then(|v| v.to_str().ok());
                if matches_if_none_match(if_none_match, &etag) {
                    *resp.status_mut() = StatusCode::NOT_MODIFIED;
                    *resp.body_mut() = Body::empty();
                    resp.headers_mut().remove(header::CONTENT_TYPE);
                    resp.headers_mut().remove(header::CONTENT_LENGTH);
                    return resp;
                }
                *resp.body_mut() = Body::from(bytes);
            }
            Ok(bytes) => {
                *resp.body_mut() = Body::from(bytes);
            }
            Err(_) => {
                resp.headers_mut().remove(header::CONTENT_LENGTH);
            }
        }
    }

    // Buffered gzip compression (upstream `HttpMiddleware.compression()`):
    // ETag already hashed the uncompressed body; 304 has returned above.
    let can_compress = resp.status() == StatusCode::OK
        && !resp.headers().contains_key(header::CONTENT_ENCODING)
        && !cache_directive(resp.headers(), "no-transform")
        && resp.body().size_hint().exact().is_some()
        && resp
            .headers()
            .get(header::CONTENT_TYPE)
            .and_then(|v| v.to_str().ok())
            .is_some_and(compressible_content_type)
        && accepts_explicit_gzip(accept_encoding.as_ref().and_then(|v| v.to_str().ok()));
    if can_compress {
        const MAX_BUFFERED_COMPRESS_BYTES: usize = 8 * 1024 * 1024;
        let content_length = resp
            .headers()
            .get(header::CONTENT_LENGTH)
            .and_then(|v| v.to_str().ok())
            .and_then(|v| v.parse::<usize>().ok());
        let size_hint = resp.body().size_hint();
        let known_too_large = content_length.is_some_and(|len| len > MAX_BUFFERED_COMPRESS_BYTES)
            || size_hint.exact().is_some_and(|len| len > MAX_BUFFERED_COMPRESS_BYTES as u64);
        if !known_too_large {
            let body = std::mem::replace(resp.body_mut(), Body::empty());
            match axum::body::to_bytes(body, MAX_BUFFERED_COMPRESS_BYTES).await {
                Ok(bytes) if !bytes.is_empty() => {
                    if let Some(compressed) = gzip_bytes(&bytes) {
                        let len = compressed.len();
                        *resp.body_mut() = Body::from(compressed);
                        resp.headers_mut()
                            .insert(header::CONTENT_ENCODING, HeaderValue::from_static("gzip"));
                        if let Ok(v) = HeaderValue::from_str(&len.to_string()) {
                            resp.headers_mut().insert(header::CONTENT_LENGTH, v);
                        }
                        set_vary(resp.headers_mut(), &["Accept-Encoding"]);
                    } else {
                        *resp.body_mut() = Body::from(bytes);
                    }
                }
                Ok(bytes) => *resp.body_mut() = Body::from(bytes),
                Err(_) => {
                    resp.headers_mut().remove(header::CONTENT_LENGTH);
                }
            }
        }
    }
    if is_head && cacheable && resp.status() != StatusCode::NOT_MODIFIED {
        if raw_origin_form
            && !resp.headers().contains_key(header::CONTENT_LENGTH)
            && let Some(len) = resp.body().size_hint().exact()
            && let Ok(value) = HeaderValue::from_str(&len.to_string())
        {
            resp.headers_mut().insert(header::CONTENT_LENGTH, value);
        }
        *resp.body_mut() = Body::empty();
    }
    resp
}

/// Advertise the 60 second HTTP/1.1 keep-alive timeout on regular responses.
pub async fn keepalive_middleware(req: Request, next: Next) -> Response {
    let http11 = req.version() == axum::http::Version::HTTP_11;
    let mut resp = next.run(req).await;
    if http11 && resp.status() != StatusCode::SWITCHING_PROTOCOLS {
        let has_close = resp
            .headers()
            .get(header::CONNECTION)
            .and_then(|v| v.to_str().ok())
            .is_some_and(|v| v.to_ascii_lowercase().contains("close"));
        if !has_close {
            resp.headers_mut()
                .insert(header::CONNECTION, HeaderValue::from_static("keep-alive"));
            resp.headers_mut()
                .insert(HeaderName::from_static("keep-alive"), HeaderValue::from_static("timeout=60"));
        }
    }
    resp
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn weak_etag_is_url_safe_sha256_quoted() {
        let etag = weak_etag(b"hello");
        assert!(etag.starts_with("W/\""));
        assert!(etag.ends_with('"'));
        let inner = &etag[3..etag.len() - 1];
        assert_eq!(inner.len(), 43);
        assert!(inner.bytes().all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_')));
    }

    #[test]
    fn if_none_match_matches_upstream_list_rules() {
        let etag = weak_etag(b"payload");
        let strong = &etag[2..];
        for value in [
            etag.clone(),
            strong.to_string(),
            "*".to_string(),
            format!("\"other\", {etag}"),
            format!("w/{strong}"),
        ] {
            assert!(matches_if_none_match(Some(&value), &etag), "must match {value:?}");
        }
        for value in [
            "W/\"different\"",
            "W/\"a,*,b\"",
            "\"foo, bar\"",
            "\"unclosed, *",
            &format!("{etag}, \"unclosed"),
            "\"other\", *",
            "\"a\" \"b\"",
        ] {
            assert!(!matches_if_none_match(Some(value), &etag), "must miss {value:?}");
        }
        assert!(!matches_if_none_match(None, &etag));
    }

    #[test]
    fn response_cache_fields_are_not_lost_when_repeated() {
        let mut headers = HeaderMap::new();
        headers.append(header::VARY, HeaderValue::from_static("Origin"));
        headers.append(header::VARY, HeaderValue::from_static("Authorization"));
        set_vary(&mut headers, &["Accept-Encoding"]);
        assert_eq!(headers[header::VARY], "Origin, Authorization, Accept-Encoding");

        headers.append(header::CACHE_CONTROL, HeaderValue::from_static("private"));
        headers.append(header::CACHE_CONTROL, HeaderValue::from_static("no-store, no-transform"));
        assert!(cache_directive(&headers, "no-store"));
        assert!(cache_directive(&headers, "no-transform"));
    }

    #[test]
    fn vary_merge_preserves_existing_tokens_and_wildcard() {
        let merged = merge_vary(
            Some("Origin, accept-encoding"),
            &["Accept-Encoding", "Authorization", "X-OpenCode-Directory"],
        );
        assert_eq!(merged, "Origin, accept-encoding, Authorization, X-OpenCode-Directory");
        assert_eq!(merge_vary(Some("Origin, *"), &["Accept-Encoding"]), "*");
        assert_eq!(
            merge_vary(None, &["Accept-Encoding", "Authorization"]),
            "Accept-Encoding, Authorization"
        );
    }

    #[test]
    fn cacheable_paths_and_accept_encoding_skip_rules() {
        assert!(cacheable_path("/api/model"));
        assert!(cacheable_path("/api/config"));
        assert!(!cacheable_path("/api/event"));
        assert!(!cacheable_path("/api/config/secret"));
        assert!(!cacheable_path("/api/config;anything"));
        assert!(accepts_explicit_gzip(Some("gzip")));
        assert!(!accepts_explicit_gzip(Some("gzip;q=0")));
        assert!(!accepts_explicit_gzip(Some("*")));
        assert!(!accepts_explicit_gzip(None));
    }
}
