use crate::types::ModelInfo;
use serde_json::{Map, Value, json};
use std::collections::BTreeMap;

const MODELS_DEV_URL: &str = "https://models.dev/api.json";
const GO_PACKAGE: &str = "@opencode/ai/providers/openai/responses";
const GO_BASE_URL: &str = "https://opencode.ai/inference/go/openai/v1";
const OPENROUTER_PACKAGE: &str = "@opencode/ai/providers/openrouter";
const OPENROUTER_BASE_URL: &str = "https://openrouter.ai/api/v1";

/// Curated fallback catalog (filtered to the two supported providers).
/// Live refresh from models.dev / provider /models appends to this — see refresh().
pub fn fallback_models() -> Vec<ModelInfo> {
    let caps = serde_json::json!({"tools":true,"input":["text","image"],"output":["text"],"temperature":true});
    vec![
        ModelInfo {
            id: "muse-ember-1.1-free".into(),
            model_id: "muse-ember-1.1-free".into(),
            provider_id: "opencode-go".into(),
            model_type: "chat".into(),
            family: Some("muse-ember-free".into()),
            name: "Muse Ember 1.1 Free".into(),
            package: Some("@opencode/ai/providers/openai/responses".into()),
            settings: serde_json::json!({"baseURL":"https://opencode.ai/inference/go/openai/v1"}),
            headers: BTreeMap::new(),
            capabilities: caps.clone(),
            variants: vec![],
            cost: None,
            limit: None,
            enabled: true,
            status: Some("active".into()),
        },
        ModelInfo {
            id: "deepseek-v4.1-flash".into(),
            model_id: "deepseek-v4.1-flash".into(),
            provider_id: "opencode-go".into(),
            model_type: "chat".into(),
            family: Some("deepseek-flash".into()),
            name: "DeepSeek V4.1 Flash".into(),
            package: Some("@opencode/ai/providers/openai/responses".into()),
            settings: serde_json::json!({"baseURL":"https://opencode.ai/inference/go/openai/v1"}),
            headers: BTreeMap::new(),
            capabilities: caps.clone(),
            variants: vec![],
            cost: None,
            limit: None,
            enabled: true,
            status: Some("active".into()),
        },
        ModelInfo {
            id: "meta/muse-ember-1.1:free".into(),
            model_id: "meta/muse-ember-1.1:free".into(),
            provider_id: "openrouter".into(),
            model_type: "chat".into(),
            family: Some("muse-ember-free".into()),
            name: "Muse Ember 1.1 (free)".into(),
            package: Some("@opencode/ai/providers/openrouter".into()),
            settings: serde_json::json!({"baseURL":"https://openrouter.ai/api/v1"}),
            headers: BTreeMap::from([
                ("HTTP-Referer".into(), "https://opencode.ai/".into()),
                ("X-Title".into(), "opencode".into()),
            ]),
            capabilities: caps,
            variants: vec![],
            cost: None,
            limit: None,
            enabled: true,
            status: Some("active".into()),
        },
    ]
}

/// Per-provider constants applied to every live model from that provider.
struct ProviderCatalog {
    provider_id: &'static str,
    package: &'static str,
    base_url: &'static str,
    headers: BTreeMap<String, String>,
}

fn supported_providers() -> [ProviderCatalog; 2] {
    [
        ProviderCatalog {
            provider_id: "opencode-go",
            package: GO_PACKAGE,
            base_url: GO_BASE_URL,
            headers: BTreeMap::new(),
        },
        ProviderCatalog {
            provider_id: "openrouter",
            package: OPENROUTER_PACKAGE,
            base_url: OPENROUTER_BASE_URL,
            headers: BTreeMap::from([
                ("HTTP-Referer".into(), "https://opencode.ai/".into()),
                ("X-Title".into(), "opencode".into()),
            ]),
        },
    ]
}

fn default_capabilities() -> Value {
    json!({"tools":true,"input":["text","image"],"output":["text"],"temperature":true})
}

/// Capabilities for a live model: an explicit `capabilities` value is kept
/// as-is; otherwise synthesize one from the native models.dev fields
/// (`tool_call`, `temperature`, `reasoning`, `attachment`, `modalities`)
/// when present, falling back to the curated default.
fn capabilities_for(raw: &Value) -> Value {
    if let Some(capabilities) = raw.get("capabilities").filter(|v| !v.is_null()) {
        return capabilities.clone();
    }
    let mut capabilities = Map::new();
    let mut insert_bool = |key: &str, field: &str| {
        if let Some(value) = raw.get(field).and_then(Value::as_bool) {
            capabilities.insert(key.to_owned(), json!(value));
        }
    };
    insert_bool("tools", "tool_call");
    insert_bool("temperature", "temperature");
    insert_bool("reasoning", "reasoning");
    insert_bool("attachment", "attachment");
    if let Some(modalities) = raw.get("modalities") {
        for side in ["input", "output"] {
            if let Some(value) = modalities.get(side).filter(|v| !v.is_null()) {
                capabilities.insert(side.to_owned(), value.clone());
            }
        }
    }
    if capabilities.is_empty() {
        default_capabilities()
    } else {
        Value::Object(capabilities)
    }
}

fn to_model_info(provider: &ProviderCatalog, key: Option<&str>, raw: &Value) -> Option<ModelInfo> {
    raw.as_object()?;
    let id = raw
        .get("id")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .or_else(|| key.filter(|s| !s.is_empty()))
        .map(|s| s.to_owned())?;
    let name = raw
        .get("name")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .map_or_else(|| id.clone(), |s| s.to_owned());
    Some(ModelInfo {
        id: id.clone(),
        model_id: id,
        provider_id: provider.provider_id.to_owned(),
        model_type: raw
            .get("type")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .unwrap_or("chat")
            .to_owned(),
        family: raw
            .get("family")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .map(|s| s.to_owned()),
        name,
        package: Some(provider.package.to_owned()),
        settings: json!({"baseURL": provider.base_url}),
        headers: provider.headers.clone(),
        capabilities: capabilities_for(raw),
        variants: vec![],
        cost: raw.get("cost").filter(|v| !v.is_null()).cloned(),
        limit: raw.get("limit").filter(|v| !v.is_null()).cloned(),
        enabled: true,
        status: Some("active".to_owned()),
    })
}

/// Parse a models.dev payload, keeping only the `opencode-go` and
/// `openrouter` providers. Missing fields are tolerated: the model id
/// falls back to the map key, the name falls back to the id, and
/// `family`/`cost`/`limit` become `None` when absent.
#[must_use]
pub fn parse_models_dev(v: &Value) -> Vec<ModelInfo> {
    let Some(providers) = v.as_object() else {
        return Vec::new();
    };
    let mut models = Vec::new();
    for provider in supported_providers() {
        let Some(raw_models) = providers.get(provider.provider_id).and_then(|p| p.get("models")) else {
            continue;
        };
        match raw_models {
            Value::Object(map) => models.extend(map.iter().filter_map(|(key, model)| to_model_info(&provider, Some(key), model))),
            Value::Array(items) => {
                models.extend(items.iter().filter_map(|model| to_model_info(&provider, None, model)));
            }
            _ => {}
        }
    }
    models
}

async fn fetch_live_models() -> anyhow::Result<Vec<ModelInfo>> {
    let value = crate::http_client()
        .get(MODELS_DEV_URL)
        .send()
        .await?
        .error_for_status()?
        .json::<Value>()
        .await?;
    Ok(parse_models_dev(&value))
}

/// Fetch the live catalog from models.dev, filtered to `opencode-go` and
/// `openrouter`. On any failure (request error, error status, malformed
/// JSON, or no supported models) returns the curated fallback catalog.
pub async fn refresh(_existing: &[ModelInfo]) -> Vec<ModelInfo> {
    match fetch_live_models().await {
        Ok(models) if !models.is_empty() => models,
        Ok(_) => fallback_models(),
        Err(err) => {
            tracing::warn!("models.dev refresh failed ({err}); using fallback catalog");
            fallback_models()
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn find<'a>(models: &'a [ModelInfo], id: &str) -> &'a ModelInfo {
        models
            .iter()
            .find(|m| m.id == id)
            .unwrap_or_else(|| panic!("model {id} not found in {models:?}"))
    }

    #[test]
    fn parse_models_dev_maps_both_providers_only() {
        let v = json!({
            "opencode-go": {
                "models": {
                    "go-full": {
                        "id": "go-full",
                        "name": "Go Full",
                        "family": "go-family",
                        "cost": {"input": 1, "output": 2},
                        "limit": {"context": 128000, "output": 4096},
                        "capabilities": {"tools": true, "temperature": false}
                    },
                    "go-min": {"id": "go-min", "name": "Go Min"}
                }
            },
            "openrouter": {
                "models": {
                    "vendor/model-a": {
                        "name": "Model A",
                        "family": "family-a",
                        "cost": {"input": 0.5, "output": 1.5},
                        "limit": {"context": 200000},
                        "tool_call": true,
                        "temperature": true,
                        "modalities": {"input": ["text", "image"], "output": ["text"]}
                    },
                    "vendor/model-b": {"id": "vendor/model-b"}
                }
            },
            "anthropic": {
                "models": {
                    "claude-x": {"id": "claude-x", "name": "Claude X"}
                }
            }
        });

        let models = parse_models_dev(&v);
        assert_eq!(models.len(), 4);
        assert!(!models.iter().any(|m| m.provider_id == "anthropic"));

        let go_full = find(&models, "go-full");
        assert_eq!(go_full.provider_id, "opencode-go");
        assert_eq!(go_full.model_id, "go-full");
        assert_eq!(go_full.model_type, "chat");
        assert_eq!(go_full.name, "Go Full");
        assert_eq!(go_full.family.as_deref(), Some("go-family"));
        assert_eq!(go_full.package.as_deref(), Some(GO_PACKAGE));
        assert_eq!(go_full.settings, json!({"baseURL": GO_BASE_URL}));
        assert!(go_full.headers.is_empty());
        assert_eq!(go_full.cost, Some(json!({"input": 1, "output": 2})));
        assert_eq!(go_full.limit, Some(json!({"context": 128000, "output": 4096})));
        assert_eq!(go_full.capabilities, json!({"tools": true, "temperature": false}));
        assert!(go_full.enabled);
        assert_eq!(go_full.status.as_deref(), Some("active"));

        // Missing family/cost/limit/capabilities tolerated.
        let go_min = find(&models, "go-min");
        assert_eq!(go_min.family, None);
        assert_eq!(go_min.cost, None);
        assert_eq!(go_min.limit, None);
        assert_eq!(go_min.capabilities, default_capabilities());
        assert_eq!(go_min.settings, json!({"baseURL": GO_BASE_URL}));

        // Id falls back to the map key; capabilities synthesized from
        // native models.dev fields.
        let model_a = find(&models, "vendor/model-a");
        assert_eq!(model_a.provider_id, "openrouter");
        assert_eq!(model_a.name, "Model A");
        assert_eq!(model_a.family.as_deref(), Some("family-a"));
        assert_eq!(model_a.package.as_deref(), Some(OPENROUTER_PACKAGE));
        assert_eq!(model_a.settings, json!({"baseURL": OPENROUTER_BASE_URL}));
        assert_eq!(
            model_a.headers.get("HTTP-Referer").map(String::as_str),
            Some("https://opencode.ai/")
        );
        assert_eq!(model_a.headers.get("X-Title").map(String::as_str), Some("opencode"));
        assert_eq!(model_a.cost, Some(json!({"input": 0.5, "output": 1.5})));
        assert_eq!(model_a.limit, Some(json!({"context": 200000})));
        assert_eq!(
            model_a.capabilities,
            json!({"tools": true, "temperature": true, "input": ["text", "image"], "output": ["text"]})
        );

        // Name falls back to id when absent.
        let model_b = find(&models, "vendor/model-b");
        assert_eq!(model_b.name, "vendor/model-b");
        assert_eq!(model_b.family, None);
        assert_eq!(model_b.cost, None);
        assert_eq!(model_b.limit, None);
        assert_eq!(model_b.capabilities, default_capabilities());
    }

    #[test]
    fn parse_models_dev_tolerates_missing_and_malformed() {
        assert!(parse_models_dev(&Value::Null).is_empty());
        assert!(parse_models_dev(&json!([])).is_empty());
        assert!(parse_models_dev(&json!({})).is_empty());
        assert!(parse_models_dev(&json!({"opencode-go": {}})).is_empty());
        assert!(parse_models_dev(&json!({"opencode-go": {"models": "nope"}})).is_empty());

        // Non-object model entries are skipped; an empty id falls back to the key.
        let v = json!({
            "openrouter": {
                "models": {
                    "a": null,
                    "b": 42,
                    "real-key": {"id": "", "name": "Real"}
                }
            }
        });
        let models = parse_models_dev(&v);
        assert_eq!(models.len(), 1);
        assert_eq!(models[0].id, "real-key");
        assert_eq!(models[0].name, "Real");
    }

    #[test]
    fn parse_models_dev_accepts_model_arrays() {
        let v = json!({
            "opencode-go": {
                "models": [
                    {"id": "arr-1", "name": "Array One"},
                    {"name": "No id, no key"}
                ]
            }
        });
        let models = parse_models_dev(&v);
        assert_eq!(models.len(), 1);
        assert_eq!(models[0].id, "arr-1");
        assert_eq!(models[0].provider_id, "opencode-go");
    }
}
