use crate::types::*;
use anyhow::Context;

use std::future::Future;
use std::pin::Pin;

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
            base_url: std::env::var("OPENROUTER_BASE_URL").unwrap_or_else(|_| "https://openrouter.ai/api/v1".into()),
        }
    }
    pub fn new(api_key: Option<String>, base_url: impl Into<String>) -> Self {
        Self { client: crate::http_client(), api_key, base_url: base_url.into() }
    }
}

impl Provider for OpenRouterProvider {
    fn id(&self) -> &str { "openrouter" }

    fn stream_chat<'a>(&'a self, model: &'a ModelInfo, messages: &'a [ChatMessage], tools: &'a [ToolDef], session_id: &'a str) -> Pin<Box<dyn Future<Output = anyhow::Result<BoxStream>> + Send + 'a>> {
        Box::pin(async move {
            let key = self.api_key.clone().context("OPENROUTER_API_KEY not set")?;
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
            let resp = self.client.post(format!("{}/chat/completions", self.base_url.trim_end_matches('/')))
                .bearer_auth(key)
                .header("HTTP-Referer", "https://opencode.ai/")
                .header("X-Title", "opencode")
                .header("x-opencode-session", session_id)
                .json(&body).send().await.context("openrouter request")?;
            if !resp.status().is_success() {
                let s = resp.status(); let t = resp.text().await.unwrap_or_default();
                anyhow::bail!("openrouter {s}: {t}");
            }
            Ok(crate::providers::sse_openai_stream(resp.bytes_stream()))
        })
    }
}
