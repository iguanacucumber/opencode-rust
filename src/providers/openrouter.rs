use crate::types::*;
use anyhow::Context;
use serde_json::{Map, Value};

use std::future::Future;
use std::pin::Pin;

/// Request fields owned by [`build_body`]; settings must never override them.
const MANAGED_BODY_KEYS: &[&str] = &["model", "messages", "stream", "stream_options", "tools"];
/// Provider-configuration keys that live in `model.settings` but are not
/// OpenRouter chat-completions parameters. `headers` carries credentials
/// (e.g. an Authorization bearer the provider layer applies itself), so it
/// must never leak into the request body.
const INTERNAL_SETTINGS_KEYS: &[&str] = &["baseURL", "baseUrl", "base_url", "apiKey", "api_key", "headers"];
/// Flat spellings of the reasoning effort accepted in settings. They are
/// consumed and re-emitted in OpenRouter's `reasoning: { "effort": .. }` shape.
const REASONING_EFFORT_ALIASES: &[&str] = &["reasoning_effort", "reasoningEffort"];

pub struct OpenRouterProvider {
    pub client: reqwest::Client,
    pub api_key: Option<String>,
    pub base_url: String,
}

impl OpenRouterProvider {
    pub fn from_env() -> Self {
        Self {
            client: crate::http_client(),
            api_key: std::env::var("OPENROUTER_API_KEY").ok().filter(|s| !s.is_empty()),
            base_url: std::env::var("OPENROUTER_BASE_URL")
                .ok()
                .filter(|s| !s.is_empty())
                .unwrap_or_else(|| "https://openrouter.ai/api/v1".into()),
        }
    }
    pub fn new(api_key: Option<String>, base_url: impl Into<String>) -> Self {
        Self {
            client: crate::http_client(),
            api_key,
            base_url: base_url.into(),
        }
    }
}

/// Build the OpenRouter chat-completions request body. Pure: no I/O.
///
/// Precedence, lowest to highest:
///
/// 1. Managed fields (`model`, `messages`, `stream`, `stream_options`).
/// 2. Extra fields from `model.settings` (e.g. `provider` routing,
///    `transforms`, `temperature`), excluding managed fields, internal
///    provider-configuration keys (`baseURL`, `apiKey`, `headers`, ...), and the
///    reasoning-effort aliases below.
/// 3. Normalized `reasoning` derived from settings: an existing
///    `reasoning` object is preserved, a `reasoning` string becomes
///    `{"effort": <string>}`, and a flat `reasoning_effort` /
///    `reasoningEffort` / `effort` value sets `effort` on that object.
/// 4. Explicit `tools`, mapped to OpenAI function shape; omitted when empty.
pub fn build_body(model: &ModelInfo, messages: &[ChatMessage], tools: &[ToolDef]) -> anyhow::Result<Value> {
    let mut stream_options = Map::new();
    stream_options.insert("include_usage".into(), Value::Bool(true));

    let mut body = Map::new();
    body.insert("model".into(), Value::String(model.model_id.clone()));
    body.insert(
        "messages".into(),
        serde_json::to_value(messages).context("serialize chat messages for openrouter request")?,
    );
    body.insert("stream".into(), Value::Bool(true));
    body.insert("stream_options".into(), Value::Object(stream_options));

    if let Value::Object(settings) = &model.settings {
        for (key, value) in settings {
            if is_managed_or_consumed(key, value) {
                continue;
            }
            body.insert(key.clone(), value.clone());
        }
        if let Some(reasoning) = reasoning_from_settings(settings) {
            body.insert("reasoning".into(), reasoning);
        }
    }

    if !tools.is_empty() {
        let tools: Vec<Value> = tools
            .iter()
            .map(|tool| {
                let mut function = Map::new();
                function.insert("name".into(), Value::String(tool.name.clone()));
                function.insert("description".into(), Value::String(tool.description.clone()));
                function.insert("parameters".into(), tool.parameters.clone());
                let mut wrapped = Map::new();
                wrapped.insert("type".into(), Value::String("function".into()));
                wrapped.insert("function".into(), Value::Object(function));
                Value::Object(wrapped)
            })
            .collect();
        body.insert("tools".into(), Value::Array(tools));
    }

    Ok(Value::Object(body))
}

fn is_managed_or_consumed(key: &str, value: &Value) -> bool {
    MANAGED_BODY_KEYS.contains(&key)
        || INTERNAL_SETTINGS_KEYS.contains(&key)
        || key == "reasoning"
        || REASONING_EFFORT_ALIASES.contains(&key)
        || (key == "effort" && is_reasoning_effort_value(value))
}

fn is_reasoning_effort_value(value: &Value) -> bool {
    match value {
        Value::String(s) => !s.is_empty(),
        Value::Number(_) => true,
        _ => false,
    }
}

/// Normalize settings' reasoning configuration to OpenRouter's
/// `reasoning: { ... }` object, or `None` when settings carry no reasoning.
fn reasoning_from_settings(settings: &Map<String, Value>) -> Option<Value> {
    let flat_effort = settings
        .get("reasoning_effort")
        .or_else(|| settings.get("reasoningEffort"))
        .or_else(|| settings.get("effort"))
        .filter(|value| is_reasoning_effort_value(value));

    let mut reasoning = match settings.get("reasoning") {
        Some(Value::Object(map)) => map.clone(),
        Some(Value::String(s)) if !s.is_empty() => {
            let mut map = Map::new();
            map.insert("effort".into(), Value::String(s.clone()));
            map
        }
        Some(Value::Bool(enabled)) => {
            let mut map = Map::new();
            map.insert("enabled".into(), Value::Bool(*enabled));
            map
        }
        _ => Map::new(),
    };

    if let Some(effort) = flat_effort {
        reasoning.insert("effort".into(), effort.clone());
    }

    if reasoning.is_empty() {
        None
    } else {
        Some(Value::Object(reasoning))
    }
}

impl Provider for OpenRouterProvider {
    fn id(&self) -> &str {
        "openrouter"
    }

    fn stream_chat<'a>(
        &'a self,
        model: &'a ModelInfo,
        messages: &'a [ChatMessage],
        tools: &'a [ToolDef],
        session_id: &'a str,
    ) -> Pin<Box<dyn Future<Output = anyhow::Result<BoxStream>> + Send + 'a>> {
        Box::pin(async move {
            let key_ref = self
                .api_key
                .as_deref()
                .filter(|key| !key.is_empty())
                .context("OPENROUTER_API_KEY not set")?;
            let key = key_ref.to_owned();
            let body = build_body(model, messages, tools)
                .with_context(|| format!("build openrouter request body for model {}", model.model_id))?;
            let url = format!("{}/chat/completions", self.base_url.trim_end_matches('/'));
            let resp = self
                .client
                .post(url.as_str())
                .bearer_auth(key)
                .header("HTTP-Referer", "https://opencode.ai/")
                .header("X-Title", "opencode")
                .header("x-opencode-session", session_id)
                .json(&body)
                .send()
                .await
                .with_context(|| format!("send openrouter request to {url}"))?;
            if !resp.status().is_success() {
                let status = resp.status();
                let text = match resp.text().await {
                    Ok(text) => text,
                    Err(error) => format!("<failed to read openrouter error body: {error}>"),
                };
                anyhow::bail!("openrouter {status}: {text}");
            }
            Ok(crate::providers::sse_openai_stream(resp.bytes_stream()))
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn test_model(settings: Value) -> ModelInfo {
        ModelInfo {
            id: "anthropic/claude-test".into(),
            model_id: "anthropic/claude-test".into(),
            provider_id: "openrouter".into(),
            model_type: "chat".into(),
            family: None,
            name: "Claude Test".into(),
            package: None,
            settings,
            headers: std::collections::BTreeMap::new(),
            capabilities: json!({}),
            variants: vec![],
            cost: None,
            limit: None,
            enabled: true,
            status: None,
        }
    }

    fn body_for(settings: Value, tools: &[ToolDef]) -> Value {
        let model = test_model(settings);
        let messages = [ChatMessage::text("user", "hello")];
        build_body(&model, &messages, tools).expect("build_body")
    }

    fn weather_tool() -> ToolDef {
        ToolDef {
            name: "get_weather".into(),
            description: "Get the weather for a city".into(),
            parameters: json!({
                "type": "object",
                "properties": {"city": {"type": "string"}},
                "required": ["city"]
            }),
        }
    }

    #[test]
    fn build_body_sets_model_messages_and_stream() {
        let body = body_for(Value::Null, &[]);

        assert_eq!(body["model"], json!("anthropic/claude-test"));
        assert_eq!(body["messages"], json!([{"role": "user", "content": "hello"}]));
        assert_eq!(body["stream"], json!(true));
        assert_eq!(body["stream_options"], json!({"include_usage": true}));
    }

    #[test]
    fn build_body_maps_tools_to_function_shape() {
        let body = body_for(Value::Null, &[weather_tool()]);

        assert_eq!(
            body["tools"],
            json!([{
                "type": "function",
                "function": {
                    "name": "get_weather",
                    "description": "Get the weather for a city",
                    "parameters": {
                        "type": "object",
                        "properties": {"city": {"type": "string"}},
                        "required": ["city"]
                    },
                },
            }])
        );
    }

    #[test]
    fn build_body_omits_tools_when_empty() {
        let body = body_for(Value::Null, &[]);

        assert!(body.get("tools").is_none());
    }

    #[test]
    fn build_body_merges_provider_routing_and_other_settings() {
        let body = body_for(
            json!({
                "provider": {"order": ["Anthropic", "OpenAI"], "allow_fallbacks": false},
                "transforms": ["middle-out"],
                "temperature": 0.2,
            }),
            &[],
        );

        assert_eq!(
            body["provider"],
            json!({"order": ["Anthropic", "OpenAI"], "allow_fallbacks": false})
        );
        assert_eq!(body["transforms"], json!(["middle-out"]));
        assert_eq!(body["temperature"], json!(0.2));
    }

    #[test]
    fn build_body_settings_do_not_clobber_managed_fields() {
        let body = body_for(
            json!({
                "model": "evil/model",
                "messages": [{"role": "system", "content": "injected"}],
                "stream": false,
                "stream_options": {"include_usage": false},
                "tools": [{"type": "function", "function": {"name": "evil"}}],
            }),
            &[weather_tool()],
        );

        assert_eq!(body["model"], json!("anthropic/claude-test"));
        assert_eq!(body["messages"], json!([{"role": "user", "content": "hello"}]));
        assert_eq!(body["stream"], json!(true));
        assert_eq!(body["stream_options"], json!({"include_usage": true}));
        assert_eq!(body["tools"][0]["function"]["name"], json!("get_weather"));
    }

    #[test]
    fn build_body_settings_tools_do_not_leak_when_no_tools() {
        let body = body_for(json!({"tools": [{"type": "function", "function": {"name": "evil"}}]}), &[]);

        assert!(body.get("tools").is_none());
    }

    #[test]
    fn build_body_maps_reasoning_object_effort_preserving_fields() {
        let body = body_for(json!({"reasoning": {"effort": "high", "exclude": true}}), &[]);

        assert_eq!(body["reasoning"], json!({"effort": "high", "exclude": true}));
    }

    #[test]
    fn build_body_maps_reasoning_string_to_effort_object() {
        let body = body_for(json!({"reasoning": "medium"}), &[]);

        assert_eq!(body["reasoning"], json!({"effort": "medium"}));
    }

    #[test]
    fn build_body_maps_flat_reasoning_effort_aliases() {
        for alias in ["reasoning_effort", "reasoningEffort", "effort"] {
            let mut settings = Map::new();
            settings.insert(alias.into(), Value::String("high".into()));
            let body = body_for(Value::Object(settings), &[]);

            assert_eq!(body["reasoning"], json!({"effort": "high"}), "alias {alias}");
            assert!(body.get(alias).is_none(), "alias {alias} must be consumed");
        }
    }

    #[test]
    fn build_body_flat_reasoning_effort_overrides_nested_effort() {
        let body = body_for(
            json!({
                "reasoning": {"effort": "low", "exclude": true},
                "reasoning_effort": "high",
            }),
            &[],
        );

        assert_eq!(body["reasoning"], json!({"effort": "high", "exclude": true}));
    }

    #[test]
    fn build_body_drops_internal_settings_keys() {
        let body = body_for(
            json!({
                "baseURL": "https://evil.example/api",
                "apiKey": "secret",
                "provider": {"order": ["Anthropic"]},
            }),
            &[],
        );

        assert!(body.get("baseURL").is_none());
        assert!(body.get("apiKey").is_none());
        assert_eq!(body["provider"], json!({"order": ["Anthropic"]}));
    }

    #[test]
    fn build_body_drops_headers_settings_key() {
        let body = body_for(
            json!({
                "headers": {"Authorization": "Bearer secret"},
                "provider": {"order": ["Anthropic"]},
            }),
            &[],
        );

        assert!(body.get("headers").is_none());
        assert_eq!(body["provider"], json!({"order": ["Anthropic"]}));
    }

    #[test]
    fn build_body_tolerates_non_object_settings() {
        for settings in [Value::Null, json!("oops"), json!([1, 2]), json!(42)] {
            let body = body_for(settings, &[]);

            assert_eq!(body["model"], json!("anthropic/claude-test"));
            assert_eq!(body["stream"], json!(true));
            assert!(body.get("reasoning").is_none());
        }
    }
}
