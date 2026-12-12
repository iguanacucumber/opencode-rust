pub mod go;
pub mod openrouter;

use crate::types::{ModelInfo, Provider, ProviderInfo};
use serde_json::Value;
use std::collections::{BTreeMap, HashSet};
use std::sync::Arc;

pub struct Registry {
    pub providers: Vec<Arc<dyn Provider>>,
    pub infos: Vec<ProviderInfo>,
    pub models: Vec<ModelInfo>,
}

pub fn provider_infos() -> Vec<ProviderInfo> {
    vec![
        ProviderInfo {
            id: "openrouter".into(),
            integration_id: Some("openrouter".into()),
            name: "OpenRouter".into(),
            activation: Some("auto".into()),
            package: Some("@opencode/ai/providers/openrouter".into()),
            settings: serde_json::json!({"baseURL":"https://openrouter.ai/api/v1"}),
            headers: BTreeMap::from([
                ("HTTP-Referer".into(), "https://opencode.ai/".into()),
                ("X-Title".into(), "opencode".into()),
            ]),
        },
        ProviderInfo {
            id: "opencode-go".into(),
            integration_id: Some("opencode".into()),
            name: "OpenCode Go".into(),
            activation: Some("enabled".into()),
            package: Some("@opencode/ai/providers/openai-compatible".into()),
            settings: serde_json::json!({"baseURL":"https://opencode.ai/inference/go/openai/v1"}),
            headers: BTreeMap::new(),
        },
    ]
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
            let mut headers = BTreeMap::new();
            if let Some(map) = provider.get("headers").and_then(Value::as_object) {
                for (key, value) in map {
                    if let Some(value) = value.as_str() {
                        headers.insert(key.clone(), value.to_owned());
                    }
                }
            }
            let settings = provider
                .get("settings")
                .filter(|v| v.as_object().is_some_and(|o| !o.is_empty()))
                .cloned()
                .or_else(|| {
                    provider
                        .get("baseURL")
                        .and_then(Value::as_str)
                        .filter(|s| !s.is_empty())
                        .map(|base_url| serde_json::json!({"baseURL": base_url}))
                })
                .unwrap_or_else(|| serde_json::json!({}));
            let info = ProviderInfo {
                id: id.clone(),
                integration_id: provider
                    .get("integrationID")
                    .or_else(|| provider.get("integrationId"))
                    .and_then(Value::as_str)
                    .filter(|s| !s.is_empty())
                    .map(|s| s.to_owned()),
                name: provider
                    .get("name")
                    .and_then(Value::as_str)
                    .filter(|s| !s.is_empty())
                    .map_or_else(|| id.clone(), |s| s.to_owned()),
                activation: provider
                    .get("activation")
                    .and_then(Value::as_str)
                    .filter(|s| !s.is_empty())
                    .map(|s| s.to_owned()),
                package: provider
                    .get("package")
                    .and_then(Value::as_str)
                    .filter(|s| !s.is_empty())
                    .map(|s| s.to_owned()),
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
    Registry {
        providers,
        infos: provider_infos(),
        models: crate::catalog::fallback_models(),
    }
}

/// [`build_registry`] merged with a merged-config value: config-defined
/// providers appear in `infos` and their models in `models` (upserted, so
/// re-applying the same config is idempotent). Callers with a live-refreshed
/// catalog should instead call [`Registry::merge_config`] *after* assigning
/// the refreshed models, or the refresh will overwrite the config models.
#[must_use]
pub fn build_registry_with_config(cfg: &Value) -> Registry {
    let mut registry = build_registry();
    registry.merge_config(cfg);
    registry
}

/// Parse an OpenAI-style SSE byte stream into normalized StreamEvents.
/// Handles `data: {...}` lines, `[DONE]`, text/reasoning/tool_call deltas, usage.
fn parse_sse_text(text: &str) -> Vec<anyhow::Result<crate::types::StreamEvent>> {
    let mut events: Vec<anyhow::Result<crate::types::StreamEvent>> = Vec::new();
    for line in text.lines() {
        let Some(data) = line.strip_prefix("data:") else { continue };
        let data = data.trim();
        if data == "[DONE]" {
            events.push(Ok(crate::types::StreamEvent::Done { finish_reason: None }));
            continue;
        }
        let Ok(v) = serde_json::from_str::<serde_json::Value>(data) else {
            continue;
        };
        if let Some(err) = v.get("error").filter(|e| !e.is_null()) {
            let msg = err.to_string();
            events.push(Err(anyhow::anyhow!("provider stream error: {}", &msg[..msg.len().min(512)])));
            continue;
        }
        if let Some(usage) = v.get("usage").filter(|u| !u.is_null()) {
            events.push(Ok(crate::types::StreamEvent::Usage(usage.clone())));
        }
        let Some(choices) = v.get("choices").and_then(|c| c.as_array()) else {
            continue;
        };
        for ch in choices {
            if let Some(fr) = ch.get("finish_reason").and_then(|f| f.as_str()) {
                events.push(Ok(crate::types::StreamEvent::Done {
                    finish_reason: Some(fr.into()),
                }));
            }
            let delta = ch.get("delta").cloned().unwrap_or(serde_json::Value::Null);
            if let Some(t) = delta.get("content").and_then(|c| c.as_str()) {
                if !t.is_empty() {
                    events.push(Ok(crate::types::StreamEvent::TextDelta(t.into())));
                }
            }
            for key in ["reasoning_content", "reasoning"] {
                if let Some(t) = delta.get(key).and_then(|c| c.as_str()) {
                    if !t.is_empty() {
                        events.push(Ok(crate::types::StreamEvent::ReasoningDelta(t.into())));
                    }
                }
            }
            if let Some(tcs) = delta.get("tool_calls").and_then(|c| c.as_array()) {
                for (i, tc) in tcs.iter().enumerate() {
                    let idx = tc.get("index").and_then(|x| x.as_u64()).unwrap_or(i as u64) as usize;
                    let fnpart = tc.get("function");
                    events.push(Ok(crate::types::StreamEvent::ToolCallDelta {
                        index: idx,
                        id: tc.get("id").and_then(|x| x.as_str()).map(|s| s.to_string()),
                        name: fnpart.and_then(|f| f.get("name")).and_then(|x| x.as_str()).map(|s| s.to_string()),
                        args_delta: fnpart
                            .and_then(|f| f.get("arguments"))
                            .and_then(|x| x.as_str())
                            .unwrap_or("")
                            .to_string(),
                    }));
                }
            }
        }
    }
    events
}

pub fn sse_openai_stream<S>(stream: S) -> crate::types::BoxStream
where
    S: futures_util::Stream<Item = Result<bytes::Bytes, reqwest::Error>> + Send + 'static,
{
    use futures_util::StreamExt;
    // Buffered unfold: holds partial line across chunk boundaries.
    let init = (stream.boxed(), String::new(), std::collections::VecDeque::new());
    Box::pin(futures_util::stream::unfold(
        init,
        |(mut stream, mut buf, mut pending)| async move {
            loop {
                if let Some(ev) = pending.pop_front() {
                    return Some((ev, (stream, buf, pending)));
                }
                match stream.next().await {
                    Some(Ok(chunk)) => {
                        buf.push_str(&String::from_utf8_lossy(&chunk));
                        // only process complete lines
                        let cut = buf.rfind('\n').map(|i| i + 1).unwrap_or(0);
                        if cut == 0 {
                            continue;
                        }
                        let complete: String = buf.drain(..cut).collect();
                        for ev in parse_sse_text(&complete) {
                            pending.push_back(ev);
                        }
                    }
                    Some(Err(e)) => return Some((Err(e.into()), (stream, buf, pending))),
                    None => {
                        if buf.is_empty() {
                            return None;
                        }
                        let rest = std::mem::take(&mut buf);
                        for ev in parse_sse_text(&rest) {
                            pending.push_back(ev);
                        }
                        if let Some(ev) = pending.pop_front() {
                            return Some((ev, (stream, buf, pending)));
                        }
                        return None;
                    }
                }
            }
        },
    ))
}

impl Registry {
    /// Merge a merged-config value (`config::load(...).raw`): upsert its
    /// provider infos and append/replace its models (see
    /// `catalog::config_models`).
    pub fn merge_config(&mut self, cfg: &Value) {
        for info in config_provider_infos(cfg) {
            if let Some(existing) = self.infos.iter_mut().find(|existing| existing.id == info.id) {
                *existing = info;
            } else {
                self.infos.push(info);
            }
        }
        let extra = crate::catalog::config_models(cfg);
        self.models = crate::catalog::merge_models(std::mem::take(&mut self.models), extra);
    }

    /// Models filtered by `types` (raw query values, normalized via
    /// [`normalize_model_types`]); no effective types means all models.
    /// Matching is case-insensitive against `ModelInfo::model_type`.
    #[must_use]
    pub fn filtered_models(&self, types: &[String]) -> Vec<ModelInfo> {
        let wanted = normalize_model_types(types);
        if wanted.is_empty() {
            return self.models.clone();
        }
        let wanted: HashSet<String> = wanted.into_iter().collect();
        self.models
            .iter()
            .filter(|model| wanted.contains(&model.model_type.to_ascii_lowercase()))
            .cloned()
            .collect()
    }

    pub fn get(&self, provider_id: &str) -> Option<Arc<dyn Provider>> {
        self.providers.iter().find(|p| p.id() == provider_id).cloned()
    }
    pub fn model(&self, provider_id: &str, model_id: &str) -> Option<ModelInfo> {
        self.models
            .iter()
            .find(|m| m.provider_id == provider_id && (m.id == model_id || m.model_id == model_id))
            .cloned()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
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
    fn config_provider_infos_parses_custom_and_falls_back_to_id() {
        let infos = config_provider_infos(&custom_cfg());
        assert_eq!(infos.len(), 1);
        assert_eq!(infos[0].id, "custom");
        assert_eq!(infos[0].name, "Configured Custom Provider");
        assert_eq!(infos[0].package.as_deref(), Some("@opencode/ai/providers/openai-compatible"));
        assert_eq!(infos[0].settings, json!({"apiKey": "secret"}));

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
        let base_models = registry.models.len();
        let base_infos = registry.infos.len();
        registry.merge_config(&custom_cfg());
        assert_eq!(registry.models.len(), base_models + 2);
        assert_eq!(registry.infos.len(), base_infos + 1);
        let chat = registry.model("custom", "chat").expect("custom chat model");
        assert_eq!(chat.model_type, "chat");
        assert!(registry.infos.iter().any(|info| info.id == "custom"));

        registry.merge_config(&custom_cfg());
        assert_eq!(registry.models.len(), base_models + 2);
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

        assert_eq!(registry.filtered_models(&[]).len(), registry.models.len());
        assert_eq!(registry.filtered_models(&[" ".into()]).len(), registry.models.len());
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
}
