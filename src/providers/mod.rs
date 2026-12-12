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
}
