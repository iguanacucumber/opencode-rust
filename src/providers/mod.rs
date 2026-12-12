pub mod go;
pub mod openrouter;

use crate::types::{ModelInfo, Provider, ProviderInfo};
use std::collections::BTreeMap;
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
