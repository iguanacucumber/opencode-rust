//! Location-scoped web search providers and query execution.
//!
//! Wire contract (upstream `packages/protocol/src/groups/websearch.ts`,
//! `packages/server/src/handlers/websearch.ts`, `packages/core/src/websearch.ts`,
//! `packages/core/src/plugin/websearch/*`):
//!
//! * `GET /api/websearch/provider` -> `{location, data: [{id, name}]}` sorted by
//!   provider name. The five built-in providers are Exa, Firecrawl, Parallel,
//!   Tavily and TinyFish, matching the upstream `WebSearchPlugins` list.
//! * `POST /api/websearch` with `{query, providerID?}` -> `{location, data:
//!   {providerID, results: [{url, title?, content?, time: {published?}}]}}`.
//! * Provider policy is `websearch.use` on the provider ID plus
//!   `integration.use` on the provider's integration (with `#account` when an
//!   active stored credential names an account).
//! * `websearch: false` disables queries while leaving the provider inventory
//!   intact; an unknown explicit provider is
//!   `InvalidRequestError{kind:"websearch_provider_not_found", field:"providerID"}`.
//!
//! Bounded extension for this Rust port: `websearch.providers` in `opencode.json`
//! can override a built-in provider's endpoint/credentials or add a
//! config-defined provider. This keeps the API fully testable/offline against a
//! local mock HTTP server without external credentials:
//!
//! ```jsonc
//! "websearch": {
//!   "provider": "tavily",
//!   "providers": {
//!     "tavily": { "endpoint": "http://127.0.0.1:9000/search", "apiKey": "test" },
//!     "acme": {
//!       "name": "Acme Search",
//!       "type": "duckduckgo", // or tavily/exa/firecrawl/parallel/tinyfish/http
//!       "endpoint": "http://127.0.0.1:9000/html/"
//!     }
//!   }
//! }
//! ```
//!
//! Built-in providers also honor `<ID>_BASE_URL`/`<ID>_ENDPOINT` and
//! `OPENCODE_RUST_WEBSEARCH_<ID>_ENDPOINT` environment overrides, and resolve
//! keys from the active stored `key` credential for the integration first,
//! then the upstream env vars (`EXA_API_KEY`, `FIRECRAWL_API_KEY`,
//! `PARALLEL_API_KEY`, `TAVILY_API_KEY`, `TINYFISH_API_KEY`). Built-ins use the
//! same keyless modes as upstream when no key is present. A config-defined
//! provider that explicitly declares `apiKey`/`env`/`requireKey` fails with a
//! provider request error (HTTP 503) when its key cannot be resolved.

use serde_json::{Map, Value, json};
use std::collections::{BTreeMap, HashMap};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Mutex, OnceLock};
use std::time::Duration;

const MAX_RESPONSE_BYTES: usize = 256 * 1024;
const REQUEST_TIMEOUT: Duration = Duration::from_secs(25);
const DEFAULT_MAX_RESULTS: usize = 8;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProviderInfo {
    pub id: String,
    pub name: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum QueryError {
    ProviderRequired,
    ProviderNotFound(String),
    Disabled,
    RequestFailed { provider_id: String },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ProviderKind {
    Exa,
    Firecrawl,
    Parallel,
    Tavily,
    TinyFish,
    DuckDuckGo,
    Http,
}

#[derive(Debug, Clone)]
struct ProviderSpec {
    id: String,
    name: String,
    kind: ProviderKind,
    endpoint: String,
    /// Raw config `apiKey`/`api_key` (literal or env template).
    config_api_key: Option<String>,
    config_key_explicit: bool,
    require_key: bool,
    env_names: Vec<String>,
    headers: Vec<(String, String)>,
    auth_header: Option<String>,
    integration_id: String,
    max_results: usize,
    enabled: bool,
    /// Whether this spec came from config (used only to pick a sensible
    /// fallback default when no provider selection is configured).
    configured: bool,
}

const BUILTINS: [(&str, &str, ProviderKind, &str, &[&str]); 5] = [
    ("exa", "Exa", ProviderKind::Exa, "https://mcp.exa.ai/mcp", &["EXA_API_KEY"]),
    (
        "firecrawl",
        "Firecrawl",
        ProviderKind::Firecrawl,
        "https://mcp.firecrawl.dev/v2/mcp",
        &["FIRECRAWL_API_KEY"],
    ),
    (
        "parallel",
        "Parallel",
        ProviderKind::Parallel,
        "https://search.parallel.ai/mcp",
        &["PARALLEL_API_KEY"],
    ),
    (
        "tavily",
        "Tavily",
        ProviderKind::Tavily,
        "https://api.tavily.com/search",
        &["TAVILY_API_KEY"],
    ),
    (
        "tinyfish",
        "TinyFish",
        ProviderKind::TinyFish,
        "https://agent.tinyfish.ai/mcp",
        &["TINYFISH_API_KEY"],
    ),
];

fn builtin(id: &str) -> Option<(&'static str, &'static str, ProviderKind, &'static str, &'static [&'static str])> {
    BUILTINS.iter().find(|(builtin_id, ..)| *builtin_id == id).copied()
}

/// Resolve the active provider inventory for `directory`, after config
/// overrides and `websearch.use`/`integration.use` policy filtering.
pub fn providers(directory: &str) -> Vec<ProviderInfo> {
    active_specs(directory)
        .into_iter()
        .map(|spec| ProviderInfo {
            id: spec.id,
            name: spec.name,
        })
        .collect()
}

fn active_specs(directory: &str) -> Vec<ProviderSpec> {
    let configs = raw_provider_configs(directory);
    let mut specs: BTreeMap<String, ProviderSpec> = BTreeMap::new();
    for (id, name, kind, endpoint, env_names) in BUILTINS {
        specs.insert(
            id.to_string(),
            ProviderSpec {
                id: id.to_string(),
                name: name.to_string(),
                kind,
                endpoint: endpoint.to_string(),
                config_api_key: None,
                config_key_explicit: false,
                require_key: false,
                env_names: env_names.iter().map(|name| (*name).to_string()).collect(),
                headers: Vec::new(),
                auth_header: None,
                integration_id: id.to_string(),
                max_results: DEFAULT_MAX_RESULTS,
                enabled: true,
                configured: false,
            },
        );
    }
    for (id, cfg) in configs {
        apply_provider_config(&mut specs, id, &cfg);
    }
    let mut out: Vec<ProviderSpec> = specs
        .into_values()
        .filter(|spec| spec.enabled)
        .filter(|spec| !policy_denied(directory, spec))
        .collect();
    out.sort_by(|a, b| a.name.cmp(&b.name).then_with(|| a.id.cmp(&b.id)));
    out
}

fn policy_denied(directory: &str, spec: &ProviderSpec) -> bool {
    if crate::routes_misc::policy_match_effect(directory, "websearch.use", &spec.id).as_deref() == Some("deny") {
        return true;
    }
    let account = crate::routes_misc::active_credential_entry(&spec.integration_id).and_then(|entry| credential_account(&entry));
    let resource = match account {
        Some(account) => format!("{}#{account}", spec.integration_id),
        None => spec.integration_id.clone(),
    };
    crate::routes_misc::policy_match_effect(directory, "integration.use", &resource).as_deref() == Some("deny")
}

fn credential_account(entry: &Value) -> Option<String> {
    let metadata = entry.pointer("/value/metadata").or_else(|| entry.get("metadata"))?;
    for key in ["orgID", "accountID"] {
        if let Some(account) = metadata.get(key).and_then(Value::as_str).map(str::trim).filter(|s| !s.is_empty()) {
            return Some(account.to_string());
        }
    }
    None
}

/// Merge `websearch.providers` declarations from raw config documents in load
/// order (later documents/fields override earlier ones).
fn raw_provider_configs(directory: &str) -> BTreeMap<String, Value> {
    let mut out: BTreeMap<String, Value> = BTreeMap::new();
    for doc in crate::config::policy_documents(directory) {
        let Some(providers) = doc.pointer("/websearch/providers") else {
            continue;
        };
        match providers {
            Value::Object(map) => {
                for (id, cfg) in map {
                    if cfg.is_object() {
                        merge_json_object(out.entry(id.clone()).or_insert_with(|| json!({})), cfg);
                    }
                }
            }
            Value::Array(list) => {
                for item in list {
                    let Some(id) = item.get("id").and_then(Value::as_str).map(str::trim).filter(|s| !s.is_empty()) else {
                        continue;
                    };
                    if item.is_object() {
                        merge_json_object(out.entry(id.to_string()).or_insert_with(|| json!({})), item);
                    }
                }
            }
            _ => {}
        }
    }
    out
}

fn merge_json_object(dst: &mut Value, src: &Value) {
    let (Some(dst_map), Some(src_map)) = (dst.as_object_mut(), src.as_object()) else {
        *dst = src.clone();
        return;
    };
    for (key, value) in src_map {
        match dst_map.get_mut(key) {
            Some(existing) if existing.is_object() && value.is_object() => merge_json_object(existing, value),
            _ => {
                dst_map.insert(key.clone(), value.clone());
            }
        }
    }
}

fn cfg_string<'a>(cfg: &'a Value, keys: &[&str]) -> Option<&'a str> {
    for source in [
        cfg,
        cfg.get("settings").unwrap_or(&Value::Null),
        cfg.get("options").unwrap_or(&Value::Null),
    ] {
        for key in keys {
            if let Some(value) = source.get(*key).and_then(Value::as_str).map(str::trim).filter(|v| !v.is_empty()) {
                return Some(value);
            }
        }
    }
    None
}

fn cfg_bool(cfg: &Value, keys: &[&str]) -> Option<bool> {
    keys.iter().find_map(|key| {
        cfg.get(*key)
            .and_then(Value::as_bool)
            .or_else(|| cfg.get("settings").and_then(|settings| settings.get(*key)).and_then(Value::as_bool))
    })
}

fn default_endpoint_for(kind: ProviderKind) -> &'static str {
    match kind {
        ProviderKind::Exa => "https://mcp.exa.ai/mcp",
        ProviderKind::Firecrawl => "https://mcp.firecrawl.dev/v2/mcp",
        ProviderKind::Parallel => "https://search.parallel.ai/mcp",
        ProviderKind::Tavily => "https://api.tavily.com/search",
        ProviderKind::TinyFish => "https://agent.tinyfish.ai/mcp",
        ProviderKind::DuckDuckGo => "https://html.duckduckgo.com/html/",
        ProviderKind::Http => "",
    }
}

fn apply_provider_config(specs: &mut BTreeMap<String, ProviderSpec>, id: String, cfg: &Value) {
    let existing = specs.remove(&id);
    let builtin_info = builtin(&id);
    let kind = cfg_string(cfg, &["type", "kind", "provider"])
        .and_then(parse_kind)
        .or_else(|| builtin_info.map(|(_, _, kind, ..)| kind))
        .or_else(|| existing.as_ref().map(|spec| spec.kind))
        .or_else(|| matches!(id.to_ascii_lowercase().as_str(), "duckduckgo" | "ddg").then_some(ProviderKind::DuckDuckGo))
        .unwrap_or(ProviderKind::Http);
    let default_name = existing
        .as_ref()
        .map(|spec| spec.name.clone())
        .or_else(|| builtin_info.map(|(_, name, ..)| name.to_string()))
        .unwrap_or_else(|| id.clone());
    let name = cfg_string(cfg, &["name", "displayName", "display_name"])
        .map(str::to_string)
        .unwrap_or(default_name);
    let default_endpoint = existing
        .as_ref()
        .map(|spec| spec.endpoint.clone())
        .or_else(|| builtin_info.map(|(_, _, _, endpoint, ..)| endpoint.to_string()))
        .unwrap_or_else(|| default_endpoint_for(kind).to_string());
    let endpoint = resolve_endpoint(&id, kind, cfg, &default_endpoint);
    let config_api_key = cfg_string(cfg, &["apiKey", "api_key", "key"]).map(str::to_string);
    let config_key_explicit = ["apiKey", "api_key", "key"].iter().any(|key| {
        cfg.get(*key).is_some()
            || cfg.get("settings").and_then(|settings| settings.get(*key)).is_some()
            || cfg.get("options").and_then(|options| options.get(*key)).is_some()
    }) || cfg.get("env").is_some()
        || cfg.get("settings").and_then(|s| s.get("env")).is_some();
    let require_key = cfg_bool(cfg, &["requireKey", "require_key", "required"]).unwrap_or(false);
    let mut env_names = existing
        .as_ref()
        .map(|spec| spec.env_names.clone())
        .or_else(|| builtin_info.map(|(_, _, _, _, names)| names.iter().map(|n| (*n).to_string()).collect()))
        .unwrap_or_default();
    for name in config_env_names(cfg) {
        if !env_names.contains(&name) {
            env_names.push(name);
        }
    }
    let mut headers = existing.as_ref().map(|spec| spec.headers.clone()).unwrap_or_default();
    for (key, value) in config_headers(cfg) {
        if let Some(existing_header) = headers.iter_mut().find(|(k, _)| k.eq_ignore_ascii_case(&key)) {
            existing_header.1 = value;
        } else {
            headers.push((key, value));
        }
    }
    let auth_header = cfg_string(cfg, &["authHeader", "auth_header", "header"]).map(str::to_string);
    let integration_id = cfg_string(cfg, &["integrationID", "integrationId", "integration_id"])
        .map(str::to_string)
        .or_else(|| existing.as_ref().map(|spec| spec.integration_id.clone()))
        .unwrap_or_else(|| id.clone());
    let max_results = cfg
        .get("maxResults")
        .or_else(|| cfg.get("max_results"))
        .or_else(|| cfg.get("count"))
        .and_then(Value::as_u64)
        .filter(|n| *n > 0)
        .and_then(|n| usize::try_from(n).ok())
        .or_else(|| existing.as_ref().map(|spec| spec.max_results))
        .unwrap_or(DEFAULT_MAX_RESULTS);
    let enabled = cfg_bool(cfg, &["disabled"])
        .map(|disabled| !disabled)
        .or_else(|| cfg_bool(cfg, &["enabled"]))
        .or_else(|| existing.as_ref().map(|spec| spec.enabled))
        .unwrap_or(true);
    specs.insert(
        id.clone(),
        ProviderSpec {
            id,
            name,
            kind,
            endpoint,
            config_api_key,
            config_key_explicit,
            require_key,
            env_names,
            headers,
            auth_header,
            integration_id,
            max_results,
            enabled,
            configured: true,
        },
    );
}

fn parse_kind(raw: &str) -> Option<ProviderKind> {
    match raw.trim().to_ascii_lowercase().as_str() {
        "exa" => Some(ProviderKind::Exa),
        "firecrawl" => Some(ProviderKind::Firecrawl),
        "parallel" => Some(ProviderKind::Parallel),
        "tavily" => Some(ProviderKind::Tavily),
        "tinyfish" | "tiny-fish" => Some(ProviderKind::TinyFish),
        "duckduckgo" | "duck-duck-go" | "ddg" => Some(ProviderKind::DuckDuckGo),
        "http" | "json" | "generic" => Some(ProviderKind::Http),
        _ => None,
    }
}

fn config_env_names(cfg: &Value) -> Vec<String> {
    let mut names = Vec::new();
    for source in [cfg.get("env"), cfg.get("settings").and_then(|s| s.get("env"))] {
        match source {
            Some(Value::String(name)) => push_unique(&mut names, name),
            Some(Value::Array(items)) => {
                for item in items {
                    if let Some(name) = item.as_str() {
                        push_unique(&mut names, name);
                    }
                }
            }
            _ => {}
        }
    }
    names
}

fn push_unique(names: &mut Vec<String>, raw: &str) {
    let name = raw.trim();
    if !name.is_empty() && !names.iter().any(|existing| existing == name) {
        names.push(name.to_string());
    }
}

fn config_headers(cfg: &Value) -> Vec<(String, String)> {
    let mut headers = Vec::new();
    for source in [cfg.get("headers"), cfg.get("settings").and_then(|s| s.get("headers"))] {
        let Some(map) = source.and_then(Value::as_object) else {
            continue;
        };
        for (key, value) in map {
            let Some(value) = value.as_str() else {
                continue;
            };
            let key = key.trim();
            if key.is_empty() {
                continue;
            }
            let value = expand_env_templates(value);
            if let Some(existing) = headers
                .iter_mut()
                .find(|(k, _): &&mut (String, String)| k.eq_ignore_ascii_case(key))
            {
                existing.1 = value;
            } else {
                headers.push((key.to_string(), value));
            }
        }
    }
    headers
}

fn resolve_endpoint(id: &str, kind: ProviderKind, cfg: &Value, default_endpoint: &str) -> String {
    if let Some(endpoint) = cfg_string(cfg, &["endpoint", "url"]) {
        return expand_env_templates(endpoint);
    }
    if let Some(base) = cfg_string(cfg, &["baseURL", "baseUrl", "base_url"]) {
        return join_base_url(&expand_env_templates(base), kind, default_endpoint);
    }
    let upper = id.to_ascii_uppercase().replace('-', "_");
    for name in [
        format!("OPENCODE_RUST_WEBSEARCH_{upper}_ENDPOINT"),
        format!("OPENCODE_RUST_WEBSEARCH_{upper}_URL"),
        format!("OPENCODE_RUST_WEBSEARCH_{upper}_BASE_URL"),
        format!("{upper}_ENDPOINT"),
        format!("{upper}_URL"),
        format!("{upper}_BASE_URL"),
    ] {
        let lookup = if name.starts_with("OPENCODE_RUST_") {
            crate::types::env_var_compat(&name)
        } else {
            std::env::var(&name)
        };
        if let Ok(value) = lookup {
            let value = value.trim();
            if !value.is_empty() {
                let suffix = name.ends_with("BASE_URL");
                return if suffix {
                    join_base_url(value, kind, default_endpoint)
                } else {
                    value.to_string()
                };
            }
        }
    }
    for name in ["OPENCODE_RUST_WEBSEARCH_ENDPOINT", "OPENCODE_RUST_WEBSEARCH_URL"] {
        if let Ok(value) = crate::types::env_var_compat(name) {
            let value = value.trim();
            if !value.is_empty() {
                return value.to_string();
            }
        }
    }
    if let Ok(value) = crate::types::env_var_compat("OPENCODE_RUST_WEBSEARCH_BASE_URL") {
        let value = value.trim();
        if !value.is_empty() {
            return join_base_url(value, kind, default_endpoint);
        }
    }
    default_endpoint.to_string()
}

fn join_base_url(base: &str, kind: ProviderKind, default_endpoint: &str) -> String {
    let base = base.trim().trim_end_matches('/');
    if base.is_empty() {
        return default_endpoint.to_string();
    }
    // A base URL without a path gets the provider's canonical path; a base URL
    // with an explicit path is used verbatim so mock servers can use any path.
    let has_path = reqwest::Url::parse(base)
        .map(|url| url.path() != "/" && !url.path().is_empty())
        .unwrap_or(false);
    if has_path {
        return base.to_string();
    }
    let canonical_path = reqwest::Url::parse(default_endpoint)
        .map(|url| url.path().trim_end_matches('/').to_string())
        .unwrap_or_default();
    let suffix = match kind {
        ProviderKind::DuckDuckGo if canonical_path.is_empty() => "/html/".to_string(),
        _ if canonical_path.is_empty() => String::new(),
        ProviderKind::DuckDuckGo => format!("{canonical_path}/"),
        _ => canonical_path,
    };
    format!("{base}{suffix}")
}

fn expand_env_templates(input: &str) -> String {
    let input = replace_env_templates(input, "{env:", "}");
    replace_env_templates(&input, "${", "}")
}

fn replace_env_templates(input: &str, prefix: &str, suffix: &str) -> String {
    let mut out = String::with_capacity(input.len());
    let mut rest = input;
    while let Some(start) = rest.find(prefix) {
        let after = &rest[start + prefix.len()..];
        let Some(end) = after.find(suffix) else {
            break;
        };
        let name = after[..end].trim();
        out.push_str(&rest[..start]);
        match std::env::var(name) {
            Ok(value) if !name.is_empty() => out.push_str(&value),
            _ => {
                out.push_str(prefix);
                out.push_str(&after[..end]);
                out.push_str(suffix);
            }
        }
        rest = &after[end + suffix.len()..];
    }
    out.push_str(rest);
    out
}

fn secret_value(raw: &str) -> Option<String> {
    let raw = raw.trim();
    if raw.is_empty() {
        return None;
    }
    let expanded = expand_env_templates(raw);
    let expanded = expanded.trim();
    if expanded.is_empty() || expanded.contains("{env:") || expanded.contains("${") {
        None
    } else {
        Some(expanded.to_string())
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Selection {
    None,
    Disabled,
    Random,
    Provider,
}

fn config_selection(directory: &str) -> (Selection, Option<String>) {
    for entry in crate::config::config_documents(directory).into_iter().rev() {
        if entry.get("type").and_then(Value::as_str) != Some("document") {
            continue;
        }
        let Some(info) = entry.get("info") else {
            continue;
        };
        let Some(websearch) = info.get("websearch") else {
            continue;
        };
        match websearch {
            Value::Bool(false) => return (Selection::Disabled, None),
            Value::Object(map) => {
                if let Some(provider) = map.get("provider").and_then(Value::as_str) {
                    if provider == "random" {
                        return (Selection::Random, None);
                    }
                    return (Selection::Provider, Some(provider.to_string()));
                }
            }
            _ => {}
        }
    }
    (Selection::None, None)
}

fn resolve_api_key(spec: &ProviderSpec) -> Result<Option<String>, String> {
    if let Some(raw) = spec.config_api_key.as_deref() {
        let value = secret_value(raw);
        if value.is_none() && spec.config_key_explicit {
            return Err(format!("missing credentials for web search provider {}", spec.id));
        }
        return Ok(value);
    }
    if let Some(entry) = crate::routes_misc::active_credential_entry(&spec.integration_id) {
        if let Some(key) = credential_key(&entry) {
            return Ok(Some(key));
        }
    }
    for name in &spec.env_names {
        if let Ok(value) = std::env::var(name) {
            let value = value.trim();
            if !value.is_empty() {
                return Ok(Some(value.to_string()));
            }
        }
    }
    if spec.config_key_explicit || spec.require_key {
        return Err(format!("missing credentials for web search provider {}", spec.id));
    }
    Ok(None)
}

fn credential_key(entry: &Value) -> Option<String> {
    let value = entry.get("value")?;
    if let Some(raw) = value.as_str() {
        let raw = raw.trim();
        return (!raw.is_empty()).then(|| raw.to_string());
    }
    match value.get("type").and_then(Value::as_str) {
        Some("key") | None => value
            .get("key")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|key| !key.is_empty())
            .map(str::to_string),
        _ => None,
    }
}

static RANDOM_STICKY: Mutex<Option<HashMap<String, String>>> = Mutex::new(None);
static RANDOM_COUNTER: AtomicU64 = AtomicU64::new(0);

fn remember_random(directory: &str, provider_id: &str) {
    let mut guard = RANDOM_STICKY.lock().unwrap_or_else(|e| e.into_inner());
    guard
        .get_or_insert_with(HashMap::new)
        .insert(directory.to_string(), provider_id.to_string());
}

fn sticky_random(directory: &str) -> Option<String> {
    let guard = RANDOM_STICKY.lock().unwrap_or_else(|e| e.into_inner());
    guard.as_ref().and_then(|map| map.get(directory).cloned())
}

fn forget_random(directory: &str) {
    let mut guard = RANDOM_STICKY.lock().unwrap_or_else(|e| e.into_inner());
    if let Some(map) = guard.as_mut() {
        map.remove(directory);
    }
}

fn pick_random_index(len: usize) -> usize {
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|duration| duration.as_nanos() as u64)
        .unwrap_or(0);
    let counter = RANDOM_COUNTER.fetch_add(1, Ordering::Relaxed);
    ((now ^ counter.wrapping_mul(0x9e37_79b9_7f4a_7c15)) as usize) % len
}

fn pick_default<'a>(directory: &str, specs: &'a [ProviderSpec]) -> Option<&'a ProviderSpec> {
    let (selection, provider_id) = config_selection(directory);
    match selection {
        Selection::Disabled => None,
        Selection::Provider => provider_id.as_deref().and_then(|id| specs.iter().find(|spec| spec.id == id)),
        Selection::Random => {
            let sticky = sticky_random(directory);
            sticky
                .as_deref()
                .and_then(|id| specs.iter().find(|spec| spec.id == id))
                .or_else(|| specs.get(pick_random_index(specs.len())))
        }
        Selection::None => specs.iter().find(|spec| spec.configured).or_else(|| specs.first()),
    }
}

/// Execute one web search for `directory`.
pub async fn query(directory: &str, query: &str, provider_id: Option<&str>) -> Result<Value, QueryError> {
    let (selection, _) = config_selection(directory);
    if selection == Selection::Disabled {
        return Err(QueryError::Disabled);
    }
    let specs = active_specs(directory);
    if specs.is_empty() {
        return if provider_id.is_some() {
            Err(QueryError::ProviderNotFound(provider_id.unwrap_or_default().to_string()))
        } else {
            Err(QueryError::ProviderRequired)
        };
    }
    let random = provider_id.is_none() && selection == Selection::Random;
    let first = if let Some(id) = provider_id {
        specs
            .iter()
            .find(|spec| spec.id == id)
            .ok_or_else(|| QueryError::ProviderNotFound(id.to_string()))?
    } else {
        pick_default(directory, &specs).ok_or(QueryError::ProviderRequired)?
    };
    if random {
        remember_random(directory, &first.id);
    }
    let mut attempted: Vec<String> = Vec::new();
    let mut current = first;
    loop {
        match execute_provider(current, query).await {
            Ok(results) => {
                return Ok(json!({"providerID": current.id, "results": results}));
            }
            Err(_) => {
                if random {
                    tracing::warn!(provider = %current.id, "web search request failed");
                    attempted.push(current.id.clone());
                    forget_random(directory);
                    if let Some(next) = specs.iter().find(|spec| !attempted.contains(&spec.id)) {
                        remember_random(directory, &next.id);
                        current = next;
                        continue;
                    }
                } else {
                    tracing::warn!(provider = %current.id, "web search request failed");
                }
                return Err(QueryError::RequestFailed {
                    provider_id: current.id.clone(),
                });
            }
        }
    }
}

async fn execute_provider(spec: &ProviderSpec, query: &str) -> Result<Vec<Value>, String> {
    let key = resolve_api_key(spec)?;
    match spec.kind {
        ProviderKind::Tavily => tavily_search(spec, query, key.as_deref()).await,
        ProviderKind::Exa => exa_search(spec, query, key.as_deref()).await,
        ProviderKind::Firecrawl => firecrawl_search(spec, query, key.as_deref()).await,
        ProviderKind::Parallel => parallel_search(spec, query, key.as_deref()).await,
        ProviderKind::TinyFish => tinyfish_search(spec, query, key.as_deref()).await,
        ProviderKind::DuckDuckGo => duckduckgo_search(spec, query, key.as_deref()).await,
        ProviderKind::Http => generic_search(spec, query, key.as_deref()).await,
    }
}

fn http_client() -> &'static reqwest::Client {
    static CLIENT: OnceLock<reqwest::Client> = OnceLock::new();
    CLIENT.get_or_init(|| {
        reqwest::Client::builder()
            .user_agent(format!("opencode-rust/{}", env!("CARGO_PKG_VERSION")))
            .timeout(REQUEST_TIMEOUT)
            .connect_timeout(Duration::from_secs(10))
            .build()
            .unwrap_or_else(|_| reqwest::Client::new())
    })
}

fn apply_config_headers(mut request: reqwest::RequestBuilder, spec: &ProviderSpec) -> reqwest::RequestBuilder {
    for (key, value) in &spec.headers {
        request = request.header(key.as_str(), value.as_str());
    }
    request
}

fn has_header(headers: &[(String, String)], name: &str) -> bool {
    headers.iter().any(|(key, _)| key.eq_ignore_ascii_case(name))
}

async fn send_checked(response: reqwest::Response) -> Result<(reqwest::header::HeaderMap, Vec<u8>), String> {
    let status = response.status();
    let headers = response.headers().clone();
    if let Some(length) = headers
        .get(reqwest::header::CONTENT_LENGTH)
        .and_then(|value| value.to_str().ok())
        .and_then(|value| value.parse::<usize>().ok())
    {
        if length > MAX_RESPONSE_BYTES {
            return Err(format!("response exceeded {MAX_RESPONSE_BYTES} bytes"));
        }
    }
    let bytes = crate::upload::read_response_bounded(response, MAX_RESPONSE_BYTES)
        .await
        .map_err(|error| {
            if error.starts_with("response exceeded") {
                error
            } else {
                format!("failed to read response: {error}")
            }
        })?;
    if !status.is_success() {
        return Err(format!("provider returned HTTP {status}"));
    }
    Ok((headers, bytes))
}

fn json_body_bytes(bytes: &[u8]) -> Result<Value, String> {
    serde_json::from_slice(bytes).map_err(|error| format!("invalid JSON response: {error}"))
}

fn result_entry(url: &str, title: Option<&str>, content: Option<&str>, published: Option<i64>) -> Value {
    let mut map = Map::new();
    map.insert("url".to_string(), Value::String(url.to_string()));
    if let Some(title) = title.filter(|value| !value.is_empty()) {
        map.insert("title".to_string(), Value::String(title.to_string()));
    }
    if let Some(content) = content.filter(|value| !value.is_empty()) {
        map.insert("content".to_string(), Value::String(content.to_string()));
    }
    map.insert(
        "time".to_string(),
        match published {
            Some(value) => json!({"published": value}),
            None => json!({}),
        },
    );
    Value::Object(map)
}

async fn tavily_search(spec: &ProviderSpec, query: &str, key: Option<&str>) -> Result<Vec<Value>, String> {
    let mut request = http_client()
        .post(&spec.endpoint)
        .header(reqwest::header::ACCEPT, "application/json")
        .header("X-Client-Name", "opencode2")
        .json(&json!({
            "query": query,
            "search_depth": "basic",
            "chunks_per_source": 3,
            "max_results": spec.max_results,
        }));
    request = apply_config_headers(request, spec);
    let has_auth = has_header(&spec.headers, "authorization") || has_header(&spec.headers, "x-api-key");
    request = match (key, has_auth) {
        (Some(key), false) => request.bearer_auth(key),
        (None, false) => request.header("X-Tavily-Access-Mode", "keyless"),
        _ => request,
    };
    let response = request.send().await.map_err(|error| format!("request failed: {error}"))?;
    let (_, body) = send_checked(response).await?;
    let parsed = json_body_bytes(&body)?;
    let results = parsed
        .get("results")
        .and_then(Value::as_array)
        .ok_or_else(|| "missing results array".to_string())?;
    let mut out = Vec::with_capacity(results.len());
    for item in results {
        let url = item
            .get("url")
            .and_then(Value::as_str)
            .ok_or_else(|| "search result missing url".to_string())?;
        let title = item
            .get("title")
            .and_then(Value::as_str)
            .ok_or_else(|| "search result missing title".to_string())?;
        let content = item.get("content").and_then(Value::as_str);
        out.push(result_entry(url, Some(title), content, None));
    }
    Ok(out)
}

fn mcp_headers(spec: &ProviderSpec) -> Vec<(String, String)> {
    let mut headers = vec![
        ("Accept".to_string(), "application/json, text/event-stream".to_string()),
        ("Content-Type".to_string(), "application/json".to_string()),
    ];
    for (key, value) in &spec.headers {
        if let Some(existing) = headers.iter_mut().find(|(k, _)| k.eq_ignore_ascii_case(key)) {
            existing.1 = value.clone();
        } else {
            headers.push((key.clone(), value.clone()));
        }
    }
    headers
}

async fn mcp_post(url: &str, body: &Value, headers: &[(String, String)]) -> Result<(reqwest::header::HeaderMap, Vec<u8>), String> {
    let mut request = http_client().post(url).json(body);
    for (key, value) in headers {
        request = request.header(key.as_str(), value.as_str());
    }
    let response = request.send().await.map_err(|error| format!("request failed: {error}"))?;
    send_checked(response).await
}

async fn mcp_call(url: &str, tool: &str, arguments: Value, headers: &[(String, String)]) -> Result<Value, String> {
    let body = json!({
        "jsonrpc": "2.0",
        "id": 1,
        "method": "tools/call",
        "params": {"name": tool, "arguments": arguments},
    });
    let (_, bytes) = mcp_post(url, &body, headers).await?;
    let text = String::from_utf8_lossy(&bytes);
    let result = parse_mcp_response(&text)?;
    decode_mcp_tool_result(&result)
}

fn parse_mcp_response(body: &str) -> Result<Value, String> {
    let trimmed = body.trim();
    if trimmed.starts_with('{') {
        if let Ok(value) = serde_json::from_str::<Value>(trimmed) {
            if let Some(result) = extract_mcp_message(&value) {
                return result;
            }
        }
    }
    for line in body.lines() {
        let Some(payload) = line.trim_start().strip_prefix("data:") else {
            continue;
        };
        let payload = payload.trim_start();
        let Ok(value) = serde_json::from_str::<Value>(payload) else {
            continue;
        };
        if let Some(result) = extract_mcp_message(&value) {
            return result;
        }
    }
    Err("invalid MCP response".to_string())
}

fn extract_mcp_message(value: &Value) -> Option<Result<Value, String>> {
    let obj = value.as_object()?;
    if !obj.contains_key("id") || obj.contains_key("method") {
        return None;
    }
    if let Some(error) = obj.get("error").and_then(Value::as_object) {
        let message = error
            .get("message")
            .and_then(Value::as_str)
            .filter(|message| !message.is_empty())
            .unwrap_or("MCP request failed");
        return Some(Err(message.to_string()));
    }
    obj.get("result").cloned().map(Ok)
}

fn decode_mcp_tool_result(result: &Value) -> Result<Value, String> {
    if result.get("isError").and_then(Value::as_bool) == Some(true) {
        let message = result
            .get("content")
            .and_then(Value::as_array)
            .map(|items| {
                items
                    .iter()
                    .filter_map(|item| item.get("text").and_then(Value::as_str))
                    .filter(|text| !text.is_empty())
                    .collect::<Vec<_>>()
                    .join("\n")
            })
            .filter(|message| !message.is_empty())
            .unwrap_or_else(|| "web search returned an error".to_string());
        return Err(message);
    }
    Ok(result.clone())
}

fn mcp_content_texts(result: &Value) -> Vec<String> {
    result
        .get("content")
        .and_then(Value::as_array)
        .map(|items| {
            items
                .iter()
                .filter_map(|item| {
                    if item.get("type").and_then(Value::as_str).is_some_and(|kind| kind != "text") {
                        return None;
                    }
                    item.get("text").and_then(Value::as_str).map(str::to_string)
                })
                .collect()
        })
        .unwrap_or_default()
}

async fn exa_search(spec: &ProviderSpec, query: &str, key: Option<&str>) -> Result<Vec<Value>, String> {
    let url = if let Some(key) = key {
        append_query_param(&spec.endpoint, "exaApiKey", key)?
    } else {
        spec.endpoint.clone()
    };
    let headers = mcp_headers(spec);
    let result = mcp_call(
        &url,
        "web_search_exa",
        json!({"query": query, "numResults": spec.max_results}),
        &headers,
    )
    .await?;
    let content = mcp_content_texts(&result).into_iter().find(|text| !text.is_empty());
    Ok(content.map(|text| parse_exa_results(&text)).unwrap_or_default())
}

fn append_query_param(endpoint: &str, key: &str, value: &str) -> Result<String, String> {
    let mut url = reqwest::Url::parse(endpoint).map_err(|error| format!("invalid endpoint URL: {error}"))?;
    url.query_pairs_mut().append_pair(key, value);
    Ok(url.to_string())
}

fn parse_exa_results(text: &str) -> Vec<Value> {
    let mut out = Vec::new();
    for block in text.split("\n\n---\n\n") {
        let Some(url) = block_field(block, "URL:") else {
            continue;
        };
        let title = block_field(block, "Title:").filter(|title| title != "N/A");
        let published = block_field(block, "Published:")
            .filter(|published| published != "N/A")
            .and_then(|published| iso8601_to_epoch_ms(&published));
        let content = block_content(block);
        out.push(result_entry(&url, title.as_deref(), content.as_deref(), published));
    }
    out
}

fn block_field(block: &str, prefix: &str) -> Option<String> {
    block.lines().find_map(|line| {
        let line = line.trim_start();
        let rest = line.strip_prefix(prefix)?.trim();
        (!rest.is_empty()).then(|| rest.to_string())
    })
}

fn block_content(block: &str) -> Option<String> {
    let lines: Vec<&str> = block.lines().collect();
    for (index, line) in lines.iter().enumerate() {
        let trimmed = line.trim_start();
        for prefix in ["Highlights:", "Text:"] {
            if let Some(rest) = trimmed.strip_prefix(prefix) {
                let mut collected = Vec::new();
                let first = rest.trim();
                if !first.is_empty() {
                    collected.push(first.to_string());
                }
                for line in &lines[index + 1..] {
                    collected.push((*line).to_string());
                }
                let content = collected.join("\n").trim().to_string();
                return (!content.is_empty()).then_some(content);
            }
        }
    }
    None
}

async fn firecrawl_search(spec: &ProviderSpec, query: &str, key: Option<&str>) -> Result<Vec<Value>, String> {
    let mut headers = mcp_headers(spec);
    if let Some(key) = key {
        if !headers.iter().any(|(k, _)| k.eq_ignore_ascii_case("authorization")) {
            headers.push(("Authorization".to_string(), format!("Bearer {key}")));
        }
    }
    let result = mcp_call(
        &spec.endpoint,
        "firecrawl_search",
        json!({"query": query, "limit": spec.max_results}),
        &headers,
    )
    .await?;
    let Some(content) = mcp_content_texts(&result).into_iter().find(|text| !text.is_empty()) else {
        return Ok(Vec::new());
    };
    let Ok(parsed) = serde_json::from_str::<Value>(&content) else {
        return Ok(Vec::new());
    };
    let Some(web) = parsed.pointer("/data/web").and_then(Value::as_array) else {
        return Ok(Vec::new());
    };
    let mut out = Vec::with_capacity(web.len());
    for item in web {
        let Some(url) = item.get("url").and_then(Value::as_str) else {
            continue;
        };
        let title = item.get("title").and_then(Value::as_str);
        let description = item.get("description").and_then(Value::as_str);
        out.push(result_entry(url, title, description, None));
    }
    Ok(out)
}

async fn parallel_search(spec: &ProviderSpec, query: &str, key: Option<&str>) -> Result<Vec<Value>, String> {
    let mut headers = mcp_headers(spec);
    if let Some(key) = key {
        if !headers.iter().any(|(k, _)| k.eq_ignore_ascii_case("authorization")) {
            headers.push(("Authorization".to_string(), format!("Bearer {key}")));
        }
    }
    let result = mcp_call(
        &spec.endpoint,
        "web_search",
        json!({"objective": query, "search_queries": [query]}),
        &headers,
    )
    .await?;
    let Some(items) = result.pointer("/structuredContent/results").and_then(Value::as_array) else {
        return Ok(Vec::new());
    };
    let mut out = Vec::with_capacity(items.len());
    for item in items {
        let Some(url) = item.get("url").and_then(Value::as_str) else {
            continue;
        };
        let title = item.get("title").and_then(Value::as_str);
        let excerpts: Vec<&str> = item
            .get("excerpts")
            .and_then(Value::as_array)
            .map(|items| items.iter().filter_map(Value::as_str).collect())
            .unwrap_or_default();
        let content = (!excerpts.is_empty()).then(|| excerpts.join("\n\n"));
        let published = item.get("publish_date").and_then(Value::as_str).and_then(iso8601_to_epoch_ms);
        out.push(result_entry(url, title, content.as_deref(), published));
    }
    Ok(out)
}

async fn tinyfish_search(spec: &ProviderSpec, query: &str, key: Option<&str>) -> Result<Vec<Value>, String> {
    let mut headers = mcp_headers(spec);
    if !headers.iter().any(|(k, _)| k.eq_ignore_ascii_case("x-api-key")) {
        match key {
            Some(key) => headers.push(("X-API-Key".to_string(), key.to_string())),
            None => headers.push(("X-TinyFish-Access-Mode".to_string(), "keyless".to_string())),
        }
    }
    if key.is_some() {
        let initialize = json!({
            "jsonrpc": "2.0",
            "id": 1,
            "method": "initialize",
            "params": {
                "protocolVersion": "2025-06-18",
                "capabilities": {},
                "clientInfo": {"name": "opencode", "version": "1.0"},
            },
        });
        let (response_headers, _) = mcp_post(&spec.endpoint, &initialize, &headers).await?;
        let session = response_headers
            .get("mcp-session-id")
            .and_then(|value| value.to_str().ok())
            .filter(|value| !value.is_empty())
            .map(str::to_string)
            .ok_or_else(|| "TinyFish MCP initialize did not return an Mcp-Session-Id header".to_string())?;
        headers.push(("Mcp-Session-Id".to_string(), session));
        let initialized = json!({"jsonrpc": "2.0", "method": "notifications/initialized"});
        let _ = mcp_post(&spec.endpoint, &initialized, &headers).await?;
    }
    let result = mcp_call(&spec.endpoint, "search", json!({"query": query}), &headers).await?;
    let Some(content) = mcp_content_texts(&result).into_iter().find(|text| !text.is_empty()) else {
        return Ok(Vec::new());
    };
    let Ok(parsed) = serde_json::from_str::<Value>(&content) else {
        return Ok(Vec::new());
    };
    let Some(items) = parsed.get("results").and_then(Value::as_array) else {
        return Ok(Vec::new());
    };
    let mut out = Vec::with_capacity(items.len());
    for item in items {
        let Some(url) = item.get("url").and_then(Value::as_str) else {
            continue;
        };
        let title = item.get("title").and_then(Value::as_str);
        let snippet = item.get("snippet").and_then(Value::as_str);
        out.push(result_entry(url, title, snippet, None));
    }
    Ok(out)
}

async fn duckduckgo_search(spec: &ProviderSpec, query: &str, key: Option<&str>) -> Result<Vec<Value>, String> {
    let separator = if spec.endpoint.contains('?') { '&' } else { '?' };
    let url = format!(
        "{}{}q={}",
        spec.endpoint,
        separator,
        crate::tools::percent_encode_query_component(query)
    );
    let mut request = http_client().get(&url).header(reqwest::header::ACCEPT, "text/html");
    request = apply_config_headers(request, spec);
    if let Some(key) = key {
        if !has_header(&spec.headers, "authorization") {
            request = match &spec.auth_header {
                Some(header) if !header.eq_ignore_ascii_case("authorization") => request.header(header.as_str(), key),
                _ => request.bearer_auth(key),
            };
        }
    }
    let response = request.send().await.map_err(|error| format!("request failed: {error}"))?;
    let (_, body) = send_checked(response).await?;
    let html = String::from_utf8_lossy(&body);
    let parsed = crate::tools::parse_ddg_html(&html);
    Ok(parsed
        .into_iter()
        .filter(|(_, url, _)| !url.is_empty())
        .map(|(title, url, snippet)| result_entry(&url, Some(&title), Some(&snippet), None))
        .collect())
}

async fn generic_search(spec: &ProviderSpec, query: &str, key: Option<&str>) -> Result<Vec<Value>, String> {
    let mut request = http_client().post(&spec.endpoint);
    request = request
        .header(reqwest::header::ACCEPT, "application/json, text/html")
        .header("X-Client-Name", "opencode2")
        .json(&json!({
            "query": query,
            "max_results": spec.max_results,
        }));
    request = apply_config_headers(request, spec);
    if let Some(key) = key {
        if !has_header(&spec.headers, "authorization") && !has_header(&spec.headers, "x-api-key") {
            request = match &spec.auth_header {
                Some(header) if !header.eq_ignore_ascii_case("authorization") => request.header(header.as_str(), key),
                _ => request.bearer_auth(key),
            };
        }
    }
    let response = request.send().await.map_err(|error| format!("request failed: {error}"))?;
    let (_, body) = send_checked(response).await?;
    let text = String::from_utf8_lossy(&body);
    if let Ok(parsed) = serde_json::from_slice::<Value>(&body) {
        let items = parsed
            .get("results")
            .or_else(|| parsed.get("items"))
            .and_then(Value::as_array)
            .or_else(|| parsed.as_array())
            .ok_or_else(|| "search response missing results array".to_string())?;
        let mut out = Vec::with_capacity(items.len());
        for item in items {
            let Some(url) = item.get("url").and_then(Value::as_str) else {
                continue;
            };
            let title = item
                .get("title")
                .and_then(Value::as_str)
                .or_else(|| item.get("name").and_then(Value::as_str));
            let content = item
                .get("content")
                .or_else(|| item.get("snippet"))
                .or_else(|| item.get("description"))
                .or_else(|| item.get("text"))
                .and_then(Value::as_str);
            let published = item
                .get("published")
                .or_else(|| item.get("published_at"))
                .or_else(|| item.get("publish_date"))
                .or_else(|| item.get("date"))
                .or_else(|| item.pointer("/time/published"))
                .and_then(value_to_epoch_ms);
            out.push(result_entry(url, title, content, published));
        }
        return Ok(out);
    }
    if text.trim_start().starts_with('<') {
        return Ok(crate::tools::parse_ddg_html(&text)
            .into_iter()
            .filter(|(_, url, _)| !url.is_empty())
            .map(|(title, url, snippet)| result_entry(&url, Some(&title), Some(&snippet), None))
            .collect());
    }
    Err("invalid search response".to_string())
}

fn value_to_epoch_ms(value: &Value) -> Option<i64> {
    if let Some(number) = value.as_i64() {
        return Some(number);
    }
    if let Some(number) = value.as_f64() {
        return number.is_finite().then_some(number as i64);
    }
    value.as_str().and_then(iso8601_to_epoch_ms)
}

fn parse_fixed(text: &str, start: usize, end: usize) -> Option<i64> {
    text.get(start..end)?.parse().ok()
}

fn days_from_civil(year: i64, month: i64, day: i64) -> i64 {
    let year = if month <= 2 { year - 1 } else { year };
    let era = if year >= 0 { year } else { year - 399 } / 400;
    let yoe = year - era * 400;
    let mp = (month + 9) % 12;
    let doy = (153 * mp + 2) / 5 + day - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era * 146_097 + doe - 719_468
}

/// Parse an ISO-8601 timestamp (`YYYY-MM-DD[THH:MM[:SS[.frac]]][Z|±HH[:MM]]`) to
/// epoch milliseconds. Date-only is midnight UTC; a missing zone is UTC.
fn iso8601_to_epoch_ms(text: &str) -> Option<i64> {
    let text = text.trim();
    let bytes = text.as_bytes();
    if bytes.len() < 10 || bytes[4] != b'-' || bytes[7] != b'-' {
        return None;
    }
    let year = parse_fixed(text, 0, 4)?;
    let month = parse_fixed(text, 5, 7)?;
    let day = parse_fixed(text, 8, 10)?;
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
    let hour = parse_fixed(text, 11, 13)?;
    let minute = parse_fixed(text, 14, 16)?;
    if hour > 23 || minute > 59 {
        return None;
    }
    let mut pos = 16usize;
    let mut second = 0i64;
    let mut frac_ms = 0i64;
    if bytes.get(pos) == Some(&b':') {
        second = parse_fixed(text, 17, 19)?;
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
            let digits = text.get(start..end)?;
            if digits.is_empty() {
                return None;
            }
            let mut padded = digits.to_string();
            while padded.len() < 3 {
                padded.push('0');
            }
            frac_ms = padded.get(..3)?.parse().ok()?;
            pos = end;
        }
    }
    let mut offset_ms = 0i64;
    if pos < bytes.len() {
        match bytes[pos] {
            b'Z' | b'z' => pos += 1,
            b'+' | b'-' => {
                let sign = if bytes[pos] == b'-' { -1 } else { 1 };
                pos += 1;
                let oh = parse_fixed(text, pos, pos + 2)?;
                pos += 2;
                let mut om = 0i64;
                if bytes.get(pos) == Some(&b':') {
                    pos += 1;
                    om = parse_fixed(text, pos, pos + 2)?;
                    pos += 2;
                } else if pos + 2 <= bytes.len() && bytes.get(pos).is_some_and(u8::is_ascii_digit) {
                    om = parse_fixed(text, pos, pos + 2)?;
                    pos += 2;
                }
                if oh > 23 || om > 59 {
                    return None;
                }
                offset_ms = sign * (oh * 3_600 + om * 60) * 1_000;
            }
            _ => return None,
        }
    }
    if pos != bytes.len() {
        return None;
    }
    Some((((days * 86_400) + hour * 3_600 + minute * 60 + second) * 1_000 + frac_ms) - offset_ms)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_exa_result_blocks() {
        let parsed = parse_exa_results(
            "Title: Effect\nURL: https://effect.website\nPublished: 2026-07-25T00:00:00.000Z\nAuthor: N/A\nHighlights:\nEffect documentation",
        );
        assert_eq!(parsed.len(), 1);
        assert_eq!(parsed[0]["url"], json!("https://effect.website"));
        assert_eq!(parsed[0]["title"], json!("Effect"));
        assert_eq!(parsed[0]["content"], json!("Effect documentation"));
        assert_eq!(parsed[0]["time"]["published"], json!(1_784_937_600_000i64));
    }

    #[test]
    fn parses_mcp_sse_skipping_notifications_and_requests() {
        let body = concat!(
            "event: message\ndata: {\"jsonrpc\":\"2.0\",\"method\":\"notifications/message\",\"params\":{\"level\":\"info\"}}\n\n",
            "event: message\ndata: {\"jsonrpc\":\"2.0\",\"id\":7,\"method\":\"ping\"}\n\n",
            "event: message\ndata: {\"jsonrpc\":\"2.0\",\"id\":1,\"result\":{\"content\":[{\"type\":\"text\",\"text\":\"ok\"}]}}\n\n",
        );
        let result = parse_mcp_response(body).expect("MCP result");
        assert_eq!(result["content"][0]["text"], json!("ok"));
        let error = parse_mcp_response(
            "event: message\ndata: {\"jsonrpc\":\"2.0\",\"id\":1,\"error\":{\"code\":-32000,\"message\":\"quota exceeded\"}}\n\n",
        )
        .expect_err("MCP error");
        assert_eq!(error, "quota exceeded");
    }

    #[test]
    fn decodes_mcp_tool_error_without_empty_results() {
        let error = decode_mcp_tool_result(&json!({
            "isError": true,
            "content": [{"type": "text", "text": "You've hit the free MCP rate limit."}],
        }))
        .expect_err("tool error");
        assert_eq!(error, "You've hit the free MCP rate limit.");
    }

    #[test]
    fn iso8601_parses_offsets_and_date_only() {
        assert_eq!(iso8601_to_epoch_ms("1970-01-01"), Some(0));
        assert_eq!(iso8601_to_epoch_ms("1970-01-01T01:00:00+01:00"), Some(0));
        assert_eq!(iso8601_to_epoch_ms("2026-07-25T00:00:00.000Z"), Some(1_784_937_600_000));
        assert_eq!(iso8601_to_epoch_ms("not-a-date"), None);
    }

    #[test]
    fn template_expansion_keeps_unresolved_markers() {
        if let Ok(path) = std::env::var("PATH") {
            assert_eq!(expand_env_templates("{env:PATH}"), path);
            assert_eq!(expand_env_templates("${PATH}"), path);
        }
        assert_eq!(
            expand_env_templates("a-{env:OPENCODE_RUST_WEBSEARCH_TEMPLATE_MISSING}-b"),
            "a-{env:OPENCODE_RUST_WEBSEARCH_TEMPLATE_MISSING}-b"
        );
        assert_eq!(
            expand_env_templates("a-${OPENCODE_RUST_WEBSEARCH_TEMPLATE_MISSING}-b"),
            "a-${OPENCODE_RUST_WEBSEARCH_TEMPLATE_MISSING}-b"
        );
    }
}
