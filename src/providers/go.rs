use crate::types::*;
use anyhow::Context;

use std::future::Future;
use std::pin::Pin;

/// OpenCode Go: https://opencode.ai/inference/go
/// Wire: defaults to OpenAI-compatible chat completions translation endpoint
/// `{base}/chat/completions` (base https://opencode.ai/inference/go/openai/v1).
/// Some models natively use Responses/Anthropic shapes; Go docs state every
/// text model also works through the other APIs which Console translates.
pub struct GoProvider {
    pub client: reqwest::Client,
    pub api_key: Option<String>,
    pub base_url: String,
    pub org_id: Option<String>,
}

impl GoProvider {
    pub fn from_env() -> Self {
        Self {
            client: crate::http_client(),
            api_key: std::env::var("OPENCODE_API_KEY").ok().filter(|s| !s.is_empty())
                .or_else(|| std::env::var("OPENCODE_GO_API_KEY").ok()),
            base_url: std::env::var("OPENCODE_GO_BASE_URL").unwrap_or_else(|_| "https://opencode.ai/inference/go/openai/v1".into()),
            org_id: std::env::var("OPENCODE_ORG_ID").ok(),
        }
    }
    pub fn new(api_key: Option<String>, base_url: impl Into<String>) -> Self {
        Self { client: crate::http_client(), api_key, base_url: base_url.into(), org_id: None }
    }
}

impl Provider for GoProvider {
    fn id(&self) -> &str { "opencode-go" }

    fn stream_chat<'a>(&'a self, model: &'a ModelInfo, messages: &'a [ChatMessage], tools: &'a [ToolDef], session_id: &'a str) -> Pin<Box<dyn Future<Output = anyhow::Result<BoxStream>> + Send + 'a>> {
        Box::pin(async move {
            let key = self.api_key.clone().context("OPENCODE_API_KEY not set")?;
            let mut body = serde_json::json!({
                "model": model.model_id,
                "messages": messages,
                "stream": true,
                "stream_options": {"include_usage": true},
            });
            if !tools.is_empty() {
                body["tools"] = serde_json::to_value(tools.iter().map(|t| serde_json::json!({
                    "type":"function","function":{"name":t.name,"description":t.description,"parameters":t.parameters}
                })).collect::<Vec<_>>())?;
            }
            let mut req = self.client.post(format!("{}/chat/completions", self.base_url.trim_end_matches('/')))
                .bearer_auth(key)
                .header("User-Agent", format!("opencode-rust/{}", env!("CARGO_PKG_VERSION")))
                .header("x-opencode-session", session_id);
            if let Some(org) = &self.org_id { req = req.header("x-opencode-org-id", org); }
            for (k, v) in &model.headers { req = req.header(k.as_str(), v.as_str()); }
            let resp = req.json(&body).send().await.context("opencode-go request")?;
            if !resp.status().is_success() {
                let s = resp.status(); let t = resp.text().await.unwrap_or_default();
                anyhow::bail!("opencode-go {s}: {t}");
            }
            Ok(crate::providers::sse_openai_stream(resp.bytes_stream()))
        })
    }
}
