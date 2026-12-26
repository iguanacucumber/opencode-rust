//! Outbound-fetch delegation bridge (env-gated test seam,
//! `fetch-option.test.ts`): when `OPENCODE_RUST_FETCH_BRIDGE_URL` +
//! `OPENCODE_RUST_FETCH_BRIDGE_TOKEN` are set on a dedicated spawn, egress
//! HTTP calls are reverse-delegated to the embedder's `options.fetch` in
//! the shim process (loopback POST with a bearer token). Unset = direct
//! reqwest everywhere; this module is inert in production spawns.

use serde_json::{Value, json};
use std::time::Duration;

/// Whether the bridge env pair is configured.
pub(crate) fn enabled() -> bool {
    bridge_config().is_some()
}

fn bridge_config() -> Option<(String, String)> {
    let url = crate::types::env_var_compat("OPENCODE_RUST_FETCH_BRIDGE_URL").ok()?;
    let token = crate::types::env_var_compat("OPENCODE_RUST_FETCH_BRIDGE_TOKEN").ok()?;
    if url.is_empty() || token.is_empty() {
        return None;
    }
    Some((url, token))
}

/// Issue one outbound request through the bridge.
/// `None` = bridge disabled (caller uses direct transport);
/// `Some(Err)` = bridge/embedder transport failure (loud).
pub(crate) async fn outbound_fetch(
    method: &str,
    url: &str,
    headers: &[(String, String)],
    body: &[u8],
    timeout: Duration,
) -> Option<Result<(u16, Vec<(String, String)>, Vec<u8>), String>> {
    let (bridge_url, token) = bridge_config()?;
    Some(fetch_via_bridge(&bridge_url, &token, method, url, headers, body, timeout).await)
}

async fn fetch_via_bridge(
    bridge_url: &str,
    token: &str,
    method: &str,
    url: &str,
    headers: &[(String, String)],
    body: &[u8],
    timeout: Duration,
) -> Result<(u16, Vec<(String, String)>, Vec<u8>), String> {
    let payload = json!({
        "method": method,
        "url": url,
        "headers": headers.iter().map(|(k, v)| json!([k, v])).collect::<Vec<_>>(),
        "bodyBase64": crate::routes_misc::base64_encode(body),
    });
    let client = reqwest::Client::builder()
        .timeout(timeout)
        .build()
        .map_err(|e| format!("fetch bridge client: {e}"))?;
    let response = client
        .post(bridge_url)
        .header("x-opencode-fetch-token", token)
        .header("content-type", "application/json")
        .body(payload.to_string())
        .send()
        .await
        .map_err(|e| format!("fetch bridge request failed: {e}"))?;
    const MAX_BRIDGE_RESPONSE_BYTES: usize = 32 * 1024 * 1024;
    let status = response.status().as_u16();
    let bytes = crate::upload::read_response_bounded(response, MAX_BRIDGE_RESPONSE_BYTES)
        .await
        .map_err(|e| format!("fetch bridge response read failed: {e}"))?;
    let reply: Value = serde_json::from_slice(&bytes).map_err(|e| format!("fetch bridge malformed reply: {e}"))?;
    if status == 502 {
        let error = reply.get("error").and_then(Value::as_str).unwrap_or("embedder fetch failed");
        return Err(error.to_string());
    }
    let reply_status = reply.get("status").and_then(Value::as_u64).unwrap_or(status as u64) as u16;
    let reply_headers: Vec<(String, String)> = reply
        .get("headers")
        .and_then(Value::as_array)
        .map(|pairs| {
            pairs
                .iter()
                .filter_map(|pair| {
                    let pair = pair.as_array()?;
                    Some((pair.first()?.as_str()?.to_string(), pair.get(1)?.as_str()?.to_string()))
                })
                .collect()
        })
        .unwrap_or_default();
    let reply_body = crate::routes_misc::base64_decode(reply.get("bodyBase64").and_then(Value::as_str).unwrap_or("")).unwrap_or_default();
    Ok((reply_status, reply_headers, reply_body))
}
