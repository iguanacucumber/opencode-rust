pub mod go;
pub mod openrouter;

use crate::types::{ChatMessage, ModelInfo, Provider, ProviderInfo, StreamEvent};
use serde_json::Value;
use std::collections::{BTreeMap, HashSet};
use std::sync::Arc;

pub struct Registry {
    pub providers: Vec<Arc<dyn Provider>>,
    pub infos: Vec<ProviderInfo>,
    pub models: std::sync::RwLock<Vec<ModelInfo>>,
}

pub fn provider_infos() -> Vec<ProviderInfo> {
    vec![
        ProviderInfo {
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
        },
        ProviderInfo {
            id: "opencode-go".into(),
            integration_id: Some("opencode".into()),
            name: "OpenCode Go".into(),
            activation: Some(crate::catalog::activation_for("opencode-go").into()),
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
        models: std::sync::RwLock::new(crate::catalog::fallback_models()),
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
    pub fn models_snapshot(&self) -> Vec<ModelInfo> {
        self.models.read().map(|g| g.clone()).unwrap_or_default()
    }
    pub fn replace_models(&self, models: Vec<ModelInfo>) {
        if let Ok(mut g) = self.models.write() { *g = models; }
    }
    pub fn merge_config(&mut self, cfg: &Value) {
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
        if wanted.is_empty() {
            return self.models_snapshot();
        }
        let wanted: HashSet<String> = wanted.into_iter().collect();
        self.models_snapshot()
            .iter()
            .filter(|model| wanted.contains(&model.model_type.to_ascii_lowercase()))
            .cloned()
            .collect()
    }

    pub fn get(&self, provider_id: &str) -> Option<Arc<dyn Provider>> {
        self.providers.iter().find(|p| p.id() == provider_id).cloned()
    }
    pub fn model(&self, provider_id: &str, model_id: &str) -> Option<ModelInfo> {
        self.models_snapshot()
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
/// provider has no registered [`Provider`] impl does the same.
pub async fn generate_text(
    registry: &Registry,
    model_ref: &str,
    prompt: &str,
    system: Option<&str>,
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
        .stream_chat(&model, &messages, &[], "generate")
        .await
        .map_err(|e| provider_error(e.to_string()))?;
    use futures_util::StreamExt;
    let mut text = String::new();
    let mut usage = Value::Null;
    while let Some(event) = stream.next().await {
        match event {
            Ok(StreamEvent::TextDelta(delta)) => text.push_str(&delta),
            Ok(StreamEvent::Usage(u)) => usage = u,
            Ok(_) => {}
            Err(e) => return Err(provider_error(e.to_string())),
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
        seen: Arc<std::sync::Mutex<Vec<(String, String)>>>,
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
        ) -> std::pin::Pin<Box<dyn std::future::Future<Output = anyhow::Result<BoxStream>> + Send + 'a>> {
            if let Ok(mut seen) = self.seen.lock() {
                for message in messages {
                    seen.push((
                        message.role.clone(),
                        message.content.as_ref().and_then(Value::as_str).unwrap_or_default().to_owned(),
                    ));
                }
            }
            let items: Vec<anyhow::Result<StreamEvent>> = if self.stream_err {
                vec![Err(anyhow::anyhow!("boom"))]
            } else {
                self.events.iter().cloned().map(Ok).collect()
            };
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
            settings: json!({}),
            headers: BTreeMap::new(),
            capabilities: json!({}),
            variants: vec![],
            cost: None,
            limit: None,
            enabled: true,
            status: None,
        }
    }

    fn fake_registry(events: Vec<StreamEvent>, stream_err: bool) -> (Registry, Arc<std::sync::Mutex<Vec<(String, String)>>>) {
        let seen = Arc::new(std::sync::Mutex::new(Vec::new()));
        let provider = FakeProvider {
            events,
            stream_err,
            seen: Arc::clone(&seen),
        };
        let registry = Registry {
            providers: vec![Arc::new(provider)],
            infos: vec![],
            models: std::sync::RwLock::new(vec![fake_model()]),
        };
        (registry, seen)
    }

    #[tokio::test]
    async fn generate_text_concatenates_text_deltas_and_returns_last_usage() {
        // `Done` precedes `Usage` here on purpose: real
        // OpenAI-compatible streams send the finish chunk before the
        // final usage chunk, and `generate_text` drains to stream end.
        let (registry, seen) = fake_registry(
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
    }

    #[tokio::test]
    async fn generate_text_unknown_model_is_model_not_found() {
        let (registry, _) = fake_registry(vec![], false);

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
        let (registry, _) = fake_registry(vec![], false);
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
        let (registry, _) = fake_registry(vec![], true);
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

const OPENROUTER_PACKAGE: &str = "@opencode/ai/providers/openrouter";
const OPENROUTER_BASE_URL: &str = "https://openrouter.ai/api/v1";

/// Per-token price -> per-million price as `f64`, rounded to 6 decimal
/// places. Rejects missing, unparseable, non-finite, and negative input.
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

fn f64_to_u64(value: f64) -> Option<u64> {
    if value.is_finite() && value >= 0.0 && value.fract() == 0.0 && value <= u64::MAX as f64 {
        Some(value as u64)
    } else {
        None
    }
}

/// `context_length` as a non-negative integer (JSON number or numeric
/// string).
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

fn string_array_values(value: Option<&Value>) -> Vec<String> {
    let items = value.and_then(Value::as_array);
    items.map_or_else(Vec::new, |items| {
        modality_side_values(items.iter().filter_map(|item| item.as_str().map(ToOwned::to_owned)))
    })
}

/// `(input, output)` modalities from `architecture.modality`
/// (`"text+image->text"`), falling back per side to
/// `architecture.input_modalities` / `output_modalities`.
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
            settings: serde_json::json!({"baseURL": OPENROUTER_BASE_URL}),
            headers: BTreeMap::from([
                ("HTTP-Referer".into(), "https://opencode.ai/".into()),
                ("X-Title".into(), "opencode".into()),
            ]),
            capabilities: openrouter_capabilities(raw),
            variants: vec![],
            cost: openrouter_cost(raw),
            limit: openrouter_context_length(raw.get("context_length")).map(|context| serde_json::json!({"context": context})),
            enabled: true,
            status: Some("active".into()),
        });
    }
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
        assert_eq!(full.settings, json!({"baseURL": "https://openrouter.ai/api/v1"}));
        assert_eq!(full.headers.get("HTTP-Referer").map(String::as_str), Some("https://opencode.ai/"));
        assert_eq!(full.headers.get("X-Title").map(String::as_str), Some("opencode"));
        // Per-token strings -> per-million f64: 0.000003 * 1e6, 0.000015 * 1e6.
        assert_eq!(full.cost, Some(json!({"input": 3.0, "output": 15.0})));
        assert_eq!(full.limit, Some(json!({"context": 200000})));
        assert_eq!(
            full.capabilities,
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
        assert_eq!(minimal.settings, json!({"baseURL": "https://openrouter.ai/api/v1"}));
        assert_eq!(minimal.cost, None);
        assert_eq!(minimal.limit, None);
        assert_eq!(minimal.capabilities, json!({"tools": false}));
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
        assert_eq!(cache_priced.cost, Some(json!({"input": 0.4})));
        assert_eq!(cache_priced.limit, Some(json!({"context": 128000})));
        assert_eq!(
            cache_priced.capabilities,
            json!({"tools": false, "input": ["text", "audio"], "output": ["text"]})
        );

        // JSON-number prices (not just decimal strings) convert the same way.
        assert_eq!(models[1].cost, Some(json!({"input": 2.0, "output": 8.0})));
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
        assert_eq!(ok.capabilities, json!({"tools": false}));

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

const GO_PACKAGE: &str = "@opencode/ai/providers/openai/responses";
const GO_BASE_URL: &str = "https://opencode.ai/inference/go/openai/v1";

/// Parse a Go `GET /v1/models` response (`{"data": [...]}`) into catalog
/// [`ModelInfo`]s; a bare top-level array is also accepted. Pure:
/// malformed entries are skipped and missing fields become `None` /
/// fallbacks per the mapping notes above; this never panics.
#[must_use]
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
            settings: serde_json::json!({"baseURL": GO_BASE_URL}),
            headers: BTreeMap::new(),
            capabilities: serde_json::json!({}),
            variants: vec![],
            cost: None,
            limit: None,
            enabled: true,
            status: Some("active".into()),
        });
    }
    models
}

/// Per-source timeout for [`fetch_all_live_models`].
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
pub async fn fetch_all_live_models(registry: &Registry) -> Vec<ModelInfo> {
    let openrouter = openrouter::OpenRouterProvider::from_env();
    let openrouter_live = async move {
        match tokio::time::timeout(
            LIVE_FETCH_TIMEOUT,
            fetch_openrouter_models_live(&openrouter.client, &openrouter.base_url, openrouter.api_key.as_deref()),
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
        assert_eq!(full.settings, json!({"baseURL": "https://opencode.ai/inference/go/openai/v1"}));
        assert!(full.headers.is_empty());
        // Minimal mapping: nothing beyond id/name is carried over.
        assert_eq!(full.capabilities, json!({}));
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
        assert_eq!(minimal.settings, json!({"baseURL": "https://opencode.ai/inference/go/openai/v1"}));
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
