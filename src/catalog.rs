use crate::types::ModelInfo;
use std::collections::BTreeMap;

/// Curated fallback catalog (filtered to the two supported providers).
/// Live refresh from models.dev / provider /models appends to this — see refresh().
pub fn fallback_models() -> Vec<ModelInfo> {
    let caps = serde_json::json!({"tools":true,"input":["text","image"],"output":["text"],"temperature":true});
    vec![
        ModelInfo {
            id: "muse-ember-1.1-free".into(), model_id: "muse-ember-1.1-free".into(), provider_id: "opencode-go".into(),
            model_type: "chat".into(), family: Some("muse-ember-free".into()), name: "Muse Ember 1.1 Free".into(),
            package: Some("@opencode/ai/providers/openai/responses".into()),
            settings: serde_json::json!({"baseURL":"https://opencode.ai/inference/go/openai/v1"}),
            headers: BTreeMap::new(), capabilities: caps.clone(), variants: vec![],
            cost: None, limit: None, enabled: true, status: Some("active".into()),
        },
        ModelInfo {
            id: "deepseek-v4.1-flash".into(), model_id: "deepseek-v4.1-flash".into(), provider_id: "opencode-go".into(),
            model_type: "chat".into(), family: Some("deepseek-flash".into()), name: "DeepSeek V4.1 Flash".into(),
            package: Some("@opencode/ai/providers/openai/responses".into()),
            settings: serde_json::json!({"baseURL":"https://opencode.ai/inference/go/openai/v1"}),
            headers: BTreeMap::new(), capabilities: caps.clone(), variants: vec![],
            cost: None, limit: None, enabled: true, status: Some("active".into()),
        },
        ModelInfo {
            id: "meta/muse-ember-1.1:free".into(), model_id: "meta/muse-ember-1.1:free".into(), provider_id: "openrouter".into(),
            model_type: "chat".into(), family: Some("muse-ember-free".into()), name: "Muse Ember 1.1 (free)".into(),
            package: Some("@opencode/ai/providers/openrouter".into()),
            settings: serde_json::json!({"baseURL":"https://openrouter.ai/api/v1"}),
            headers: BTreeMap::from([("HTTP-Referer".into(), "https://opencode.ai/".into()), ("X-Title".into(), "opencode".into())]),
            capabilities: caps, variants: vec![], cost: None, limit: None, enabled: true, status: Some("active".into()),
        },
    ]
}

/// Fetch live catalog. Currently: returns fallback; subagent fills models.dev fetch
/// (https://models.dev/api.json) filtered to opencode-go + openrouter.
pub async fn refresh(_existing: &[ModelInfo]) -> Vec<ModelInfo> {
    fallback_models()
}
