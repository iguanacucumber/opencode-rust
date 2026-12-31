use crate::types::ModelInfo;
use serde::ser::{Serialize, SerializeMap, SerializeSeq, Serializer};
use serde_json::{Map, Value, json};
use std::collections::{BTreeMap, HashMap};
use std::sync::{Arc, OnceLock, RwLock};

const MODELS_DEV_URL: &str = "https://models.dev/api.json";
const GO_PACKAGE: &str = "@opencode/ai/providers/openai/responses";
const GO_BASE_URL: &str = "https://opencode.ai/inference/go/openai/v1";
const OPENROUTER_PACKAGE: &str = "@opencode/ai/providers/openrouter";
const OPENROUTER_BASE_URL: &str = "https://openrouter.ai/api/v1";
const VERCEL_PACKAGE: &str = "@opencode/ai/providers/vercel-ai-gateway";
const VERCEL_BASE_URL: &str = "https://ai-gateway.vercel.sh/v1";
const REFUSELESS_PACKAGE: &str = "@opencode/ai/providers/openai-compatible";
const REFUSELESS_BASE_URL: &str = "https://api.refuseless.com/v1";

/// Providers whose models.dev `voices` feed the voice catalog, in the
/// same lookup set upstream `voice.ts` uses (OpenCode's hosted provider is
/// `opencode`; the Go chat provider is `opencode-go` and has no voices).
const VOICE_PROVIDERS: [&str; 4] = ["openai", "xai", "google", "opencode"];

/// A models.dev realtime voice model (upstream `VoiceModel`): id/name as
/// listed in `/api/experimental/voice/models`, the first API name it
/// speaks (`live`, `realtime`, `bidi-generate-content`) and release date
/// used to sort newest first.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct VoiceInfo {
    pub id: String,
    pub name: String,
    pub api: String,
    pub release_date: String,
}

/// Voices grouped by models.dev provider id.
pub type VoiceCatalog = BTreeMap<String, Vec<VoiceInfo>>;

fn voice_info(id: &str, name: &str, api: &str, release_date: &str) -> VoiceInfo {
    VoiceInfo {
        id: id.to_owned(),
        name: name.to_owned(),
        api: api.to_owned(),
        release_date: release_date.to_owned(),
    }
}

fn is_voice_provider(provider_id: &str) -> bool {
    VOICE_PROVIDERS.contains(&provider_id)
}

/// Bundled models.dev snapshot voices (v2.5.1 snapshot, the raw model
/// order preserved for release-date ties; callers sort newest first).
/// Keeping only these 12 compact entries avoids bundling the 10 MB full
/// catalog while matching the frozen default voice list.
#[must_use]
pub fn bundled_voices() -> VoiceCatalog {
    let mut catalog = VoiceCatalog::new();
    catalog.insert(
        "openai".to_owned(),
        vec![
            voice_info("gpt-live-1.2", "GPT-Live 1.2", "live", "2026-12-18"),
            voice_info("gpt-live-1.1", "GPT-Live 1.1", "live", "2026-11-19"),
            voice_info("gpt-realtime-2.1", "GPT-Realtime-2.1", "realtime", "2026-07-06"),
            voice_info("gpt-realtime-2.1-mini", "GPT-Realtime-2.1 Mini", "realtime", "2026-07-06"),
            voice_info("gpt-realtime-1.5", "GPT-Realtime-1.5", "realtime", "2026-02-23"),
        ],
    );
    catalog.insert(
        "xai".to_owned(),
        vec![voice_info("grok-voice-3.0", "Grok Voice 3.0", "realtime", "2026-10-14")],
    );
    catalog.insert(
        "google".to_owned(),
        vec![
            voice_info("gemini-live-1", "Gemini Live 1", "bidi-generate-content", "2026-12-16"),
            voice_info("gemini-4-live", "Gemini 4 Live", "bidi-generate-content", "2026-12-02"),
            voice_info(
                "gemini-3.8-live-extended-thinking",
                "Gemini 3.8 Live Extended Thinking",
                "bidi-generate-content",
                "2026-09-15",
            ),
            voice_info("gemini-3.8-live", "Gemini 3.8 Live", "bidi-generate-content", "2026-09-15"),
            voice_info(
                "gemini-3.1-flash-live-preview",
                "Gemini 3.1 Flash Live Preview",
                "bidi-generate-content",
                "2026-03-26",
            ),
            voice_info(
                "gemini-2.5-flash-native-audio-preview-12-2025",
                "Gemini 2.5 Flash Native Audio Preview 12-2025",
                "bidi-generate-content",
                "2025-12-12",
            ),
        ],
    );
    catalog.insert(
        "opencode".to_owned(),
        vec![
            voice_info("gpt-live-1.1", "GPT-Live 1.1", "live", "2026-11-19"),
            voice_info("gpt-live-1", "GPT-Live 1", "live", "2026-09-10"),
        ],
    );
    catalog
}

static VOICES: OnceLock<RwLock<VoiceCatalog>> = OnceLock::new();

fn voice_store() -> &'static RwLock<VoiceCatalog> {
    VOICES.get_or_init(|| RwLock::new(bundled_voices()))
}

/// Snapshot of the current voice catalog (disk cache/live refresh when
/// loaded, bundled snapshot otherwise).
#[must_use]
pub fn voices_snapshot() -> VoiceCatalog {
    voice_store()
        .read()
        .map(|guard| guard.clone())
        .unwrap_or_else(|poison| poison.into_inner().clone())
}

/// Replace the process-wide voice catalog (live refresh). Empty catalogs
/// are ignored so a malformed/empty fetch cannot wipe the bundled list.
pub fn replace_voices(catalog: VoiceCatalog) {
    if catalog.is_empty() {
        return;
    }
    match voice_store().write() {
        Ok(mut guard) => *guard = catalog,
        Err(poison) => *poison.into_inner() = catalog,
    }
}

/// Load a persisted voice cache over the bundled default at startup.
/// Returns true when a non-empty cache was loaded.
pub fn initialize_voices_from_cache() -> bool {
    let cached = load_cached_voices();
    if cached.is_empty() {
        return false;
    }
    replace_voices(cached);
    true
}

/// Effort set synthesized for reasoning models carrying no explicit
/// effort data (see `variants_for`).
const DEFAULT_REASONING_EFFORTS: &[&str] = &["low", "medium", "high"];
/// Live models.dev `reasoning_options` values for the fallback muse models.
const MUSE_EFFORTS: &[&str] = &["minimal", "low", "medium", "high", "xhigh", "max"];
/// Live models.dev `reasoning_options` values for the fallback deepseek model.
const DEEPSEEK_EFFORTS: &[&str] = &["low", "high", "max"];

/// Canonical effort-variant values, interned by effort name (r19 P2
/// synthesis-side dedup for `variants`, the largest catalog field:
/// 980 instances, 7 distinct). Synthesis reuses one built `Value` per
/// effort instead of rebuilding it per model; the returned `Arc<[Value]>`
/// slices are further shared whole-slice by [`intern_models`].
fn effort_variant(effort: &str) -> Value {
    use std::collections::HashMap;
    use std::sync::{Arc, Mutex, OnceLock};
    static INTERNED: OnceLock<Mutex<HashMap<String, Arc<Value>>>> = OnceLock::new();
    let cache = INTERNED.get_or_init(|| Mutex::new(HashMap::new()));
    let mut cache = cache.lock().unwrap_or_else(|poison| poison.into_inner());
    let canonical = cache
        .entry(effort.to_owned())
        .or_insert_with(|| Arc::new(json!({"id": effort, "settings": {"reasoning": {"effort": effort}}})));
    (**canonical).clone()
}

fn persistent_variant() -> Value {
    json!({
        "id": "persistent",
        "settings": {
            "reasoningEffort": "disabled",
            "reasoningSummary": "auto",
            "include": ["reasoning.encrypted_content"]
        }
    })
}

fn variant_for_effort(effort: &str, responses: bool) -> Value {
    if responses && effort == "disabled" {
        persistent_variant()
    } else {
        effort_variant(effort)
    }
}

fn effort_variants_with(efforts: &[&str], responses: bool) -> Arc<[Value]> {
    efforts
        .iter()
        .map(|effort| variant_for_effort(effort, responses))
        .collect::<Vec<_>>()
        .into()
}

fn effort_variants(efforts: &[&str]) -> Arc<[Value]> {
    // Share whole variant slices per effort list as well as individual
    // variant values. Without this, every model built its own deep-cloned
    // `Value` trees for the same effort list before `intern_models` ran at
    // the end of the parse, inflating peak catalog memory by several MiB.
    static VARIANTS: OnceLock<std::sync::Mutex<HashMap<String, Arc<[Value]>>>> = OnceLock::new();
    let cache = VARIANTS.get_or_init(|| std::sync::Mutex::new(HashMap::new()));
    let key = efforts.join("\0");
    let mut cache = cache.lock().unwrap_or_else(|poison| poison.into_inner());
    if let Some(existing) = cache.get(&key) {
        return Arc::clone(existing);
    }
    let built: Arc<[Value]> = efforts.iter().map(|effort| effort_variant(effort)).collect::<Vec<_>>().into();
    cache.insert(key, Arc::clone(&built));
    built
}

#[allow(clippy::too_many_arguments)]
fn fallback_chat_model(
    provider_id: &str,
    package: &str,
    settings: Value,
    id: &str,
    name: &str,
    family: &str,
    input_modalities: &[&str],
    efforts: &[&str],
    context: u64,
    output: u64,
    input_price: f64,
    output_price: f64,
) -> ModelInfo {
    ModelInfo {
        id: id.into(),
        model_id: id.into(),
        provider_id: provider_id.into(),
        model_type: "chat".into(),
        family: Some(family.into()),
        name: name.into(),
        package: Some(package.into()),
        settings: settings.into(),
        headers: BTreeMap::new().into(),
        capabilities: serde_json::json!({
            "tools": true,
            "input": input_modalities,
            "output": ["text"],
            "temperature": true
        })
        .into(),
        variants: effort_variants(efforts),
        cost: Some(
            serde_json::json!({
                "input": input_price,
                "output": output_price,
                "cache": {"read": 0, "write": 0}
            })
            .into(),
        ),
        limit: Some(serde_json::json!({"context": context, "output": output}).into()),
        enabled: true,
        status: Some("active".into()),
    }
}

/// Curated fallback catalog (filtered to the supported providers).
/// Live refresh from models.dev / provider /models appends to this — see refresh().
pub fn fallback_models() -> Vec<ModelInfo> {
    let caps: Arc<Value> = serde_json::json!({"tools":true,"input":["text","image"],"output":["text"],"temperature":true}).into();
    let mut models = vec![
        ModelInfo {
            id: "muse-ember-1.1-free".into(),
            model_id: "muse-ember-1.1-free".into(),
            provider_id: "opencode-go".into(),
            model_type: "chat".into(),
            family: Some("muse-ember-free".into()),
            name: "Muse Ember 1.1 Free".into(),
            package: Some("@opencode/ai/providers/openai/responses".into()),
            settings: serde_json::json!({"baseURL":"https://opencode.ai/inference/go/openai/v1"}).into(),
            headers: BTreeMap::new().into(),
            capabilities: caps.clone(),
            variants: effort_variants(MUSE_EFFORTS),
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
            settings: serde_json::json!({"baseURL":"https://opencode.ai/inference/go/openai/v1"}).into(),
            headers: BTreeMap::new().into(),
            capabilities: caps.clone(),
            variants: effort_variants(DEEPSEEK_EFFORTS),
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
            settings: serde_json::json!({"baseURL":"https://openrouter.ai/api/v1"}).into(),
            headers: BTreeMap::from([
                ("HTTP-Referer".into(), "https://opencode.ai/".into()),
                ("X-Title".into(), "opencode".into()),
            ])
            .into(),
            capabilities: caps,
            variants: effort_variants(MUSE_EFFORTS),
            cost: None,
            limit: None,
            enabled: true,
            status: Some("active".into()),
        },
    ];
    let vercel_settings = || serde_json::json!({"baseURL": VERCEL_BASE_URL});
    let vercel_models: &[(&str, &str, &str, &[&str], &[&str], u64, u64, f64, f64)] = &[
        (
            "zai/glm-5.3",
            "GLM 5.3",
            "glm",
            &["text"],
            &["low", "high", "max"],
            1_000_000,
            131_072,
            1.4,
            4.4,
        ),
        (
            "zai/glm-5.3-flash",
            "GLM 5.3 Flash",
            "glm-flash",
            &["text", "image/jpeg", "image/png"],
            &["low", "high", "max"],
            1_000_000,
            131_072,
            0.15,
            0.5,
        ),
        (
            "zai/glm-5.4",
            "GLM 5.4",
            "glm",
            &["text", "image/png", "image/jpeg", "image/gif", "image/webp", "image/bmp"],
            &["low", "high", "max"],
            1_048_576,
            262_144,
            1.4,
            4.4,
        ),
        (
            "moonshotai/kimi-k3",
            "Kimi K3",
            "kimi",
            &[
                "text",
                "image/jpeg",
                "image/png",
                "image/gif",
                "image/webp",
                "image/bmp",
                "image/heic",
                "image/heif",
                "application/pdf",
            ],
            &["low", "high", "max"],
            1_000_000,
            131_072,
            3.0,
            15.0,
        ),
        (
            "moonshotai/kimi-k3.1-pro",
            "Kimi K3.1 Pro",
            "kimi-pro",
            &[
                "text",
                "image/jpeg",
                "image/png",
                "image/gif",
                "image/webp",
                "image/bmp",
                "image/heic",
                "image/heif",
            ],
            &["low", "high", "max"],
            1_000_000,
            262_144,
            2.0,
            10.0,
        ),
        (
            "deepseek/deepseek-v4.1-flash",
            "DeepSeek V4.1 Flash",
            "deepseek-flash",
            &["text", "image/jpeg", "image/png", "image/gif", "image/webp", "application/pdf"],
            &["none", "low", "high", "max"],
            1_048_576,
            32_768,
            0.3,
            1.2,
        ),
        (
            "deepseek/deepseek-v4.1-flash-1017",
            "DeepSeek V4.1 Flash 1017",
            "deepseek-flash",
            &["text", "image/jpeg", "image/png", "image/gif", "image/webp", "application/pdf"],
            &["none", "low", "high", "max"],
            1_048_576,
            262_144,
            0.3,
            1.2,
        ),
        (
            "deepseek/deepseek-v4.1-flash-1214",
            "DeepSeek V4.1 Flash 1214",
            "deepseek-flash",
            &["text", "image/jpeg", "image/png", "image/gif", "image/webp", "application/pdf"],
            &["none", "low", "high", "max"],
            1_048_576,
            262_144,
            0.25,
            1.0,
        ),
        (
            "amazon/ergo-1.0",
            "Ergo 1.0",
            "ergo",
            &["text"],
            &["low", "medium", "high", "xhigh", "max"],
            1_048_576,
            131_072,
            1.0,
            3.0,
        ),
        (
            "anthropic/claude-sonnet-5",
            "Claude Sonnet 5",
            "claude-sonnet",
            &["text", "image/jpeg", "image/png", "image/gif", "image/webp", "application/pdf"],
            &["none", "low", "medium", "high", "xhigh", "max"],
            1_000_000,
            128_000,
            2.0,
            10.0,
        ),
        (
            "openai/gpt-5.4",
            "GPT 5.4",
            "gpt",
            &["text", "image/jpeg", "image/png", "image/gif", "image/webp", "application/pdf"],
            &["none", "low", "medium", "high", "xhigh"],
            1_050_000,
            128_000,
            2.5,
            15.0,
        ),
    ];
    for &(id, name, family, input, efforts, context, output, input_price, output_price) in vercel_models {
        models.push(fallback_chat_model(
            "vercel",
            VERCEL_PACKAGE,
            vercel_settings(),
            id,
            name,
            family,
            input,
            efforts,
            context,
            output,
            input_price,
            output_price,
        ));
    }
    let refuseless_settings = || {
        serde_json::json!({
            "baseURL": REFUSELESS_BASE_URL,
            "provider": "refuseless",
            "compatibility": {"reasoningField": "reasoning_content", "maxTokensField": "max_tokens"}
        })
    };
    let refuseless_models: &[(&str, &str, &str, &[&str], &[&str], u64, u64, f64, f64)] = &[
        (
            "glm-5.3-abliterated",
            "GLM 5.3 Abliterated",
            "glm",
            &["text"],
            &["low", "high", "max"],
            1_048_576,
            131_072,
            1.0,
            2.0,
        ),
        (
            "glm-5.3-flash-abliterated",
            "GLM 5.3 Flash Abliterated",
            "glm-flash",
            &["text", "image/jpeg", "image/png"],
            &["low", "high", "max"],
            1_048_576,
            131_072,
            0.12,
            0.5,
        ),
        (
            "deepseek-v4.1-flash-fast",
            "DeepSeek V4.1 Flash 1017",
            "deepseek-flash",
            &["text"],
            &["none", "low", "high", "max"],
            1_048_576,
            262_144,
            0.01,
            0.08,
        ),
        (
            "minimax-m3.1-flash",
            "MiniMax M3.1 Flash",
            "minimax-m-flash",
            &["text"],
            &["low", "high", "max"],
            1_048_576,
            524_288,
            0.02,
            0.08,
        ),
        (
            "deepseek-v4.1-flash-abliterated",
            "DeepSeek V4.1 Flash 1017 Abliterated",
            "deepseek-flash",
            &["text"],
            &["none", "low", "high", "max"],
            1_048_576,
            131_072,
            0.12,
            0.45,
        ),
    ];
    for &(id, name, family, input, efforts, context, output, input_price, output_price) in refuseless_models {
        models.push(fallback_chat_model(
            "refuseless",
            REFUSELESS_PACKAGE,
            refuseless_settings(),
            id,
            name,
            family,
            input,
            efforts,
            context,
            output,
            input_price,
            output_price,
        ));
    }
    intern_models(&mut models);
    models
}

/// Per-provider constants applied to every live model from that provider.
struct ProviderCatalog {
    provider_id: &'static str,
    package: &'static str,
    base_url: &'static str,
    headers: BTreeMap<String, String>,
}

fn supported_providers() -> [ProviderCatalog; 4] {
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
        ProviderCatalog {
            provider_id: "vercel",
            package: VERCEL_PACKAGE,
            base_url: VERCEL_BASE_URL,
            headers: BTreeMap::new(),
        },
        ProviderCatalog {
            provider_id: "refuseless",
            package: REFUSELESS_PACKAGE,
            base_url: REFUSELESS_BASE_URL,
            headers: BTreeMap::new(),
        },
    ]
}

fn default_capabilities() -> Value {
    json!({"tools":true,"input":["text","image"],"output":["text"],"temperature":true})
}

/// Read-only field view over a raw models.dev model object.
///
/// Implemented both by [`Value`] (the in-memory payload parser) and by
/// [`RawModel`] (the streaming parser), so both paths share one field
/// interpretation and synthesis implementation.
trait RawFields {
    fn field(&self, key: &str) -> Option<&Value>;
    fn is_object(&self) -> bool;
}

impl RawFields for Value {
    fn field(&self, key: &str) -> Option<&Value> {
        self.get(key)
    }

    fn is_object(&self) -> bool {
        Value::is_object(self)
    }
}

/// Capabilities for a live model: an explicit `capabilities` value is kept
/// as-is; otherwise synthesize one from the native models.dev fields
/// (`tool_call`, `temperature`, `reasoning`, `attachment`, `modalities`)
/// when present, falling back to the curated default.
fn capabilities_for(raw: &impl RawFields) -> Value {
    if let Some(capabilities) = raw.field("capabilities").filter(|v| !v.is_null()) {
        return capabilities.clone();
    }
    let mut capabilities = Map::new();
    let mut insert_bool = |key: &str, field: &str| {
        if let Some(value) = raw.field(field).and_then(Value::as_bool) {
            capabilities.insert(key.to_owned(), json!(value));
        }
    };
    insert_bool("tools", "tool_call");
    insert_bool("temperature", "temperature");
    insert_bool("reasoning", "reasoning");
    insert_bool("attachment", "attachment");
    if let Some(freeform) = raw.field("freeform").filter(|value| value.is_array()) {
        capabilities.insert("freeform".to_owned(), freeform.clone());
    }
    if let Some(modalities) = raw.field("modalities") {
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

fn string_values(value: Option<&Value>) -> Vec<String> {
    let mut values = Vec::new();
    if let Some(items) = value.and_then(Value::as_array) {
        for item in items {
            if let Some(s) = item.as_str().filter(|s| !s.is_empty()) {
                if !values.iter().any(|v| v == s) {
                    values.push(s.to_owned());
                }
            }
        }
    }
    values
}

/// Explicit reasoning efforts carried by a raw model, in declared order:
/// `reasoning_options[{type:"effort", values:[...]}]` (the live models.dev
/// shape; `efforts` accepted as the plural spelling, entry `type` may be
/// absent), else a config-shaped `reasoning: {effort:[...]}` object, else a
/// top-level `efforts:[...]` array.
fn explicit_efforts(raw: &impl RawFields) -> Vec<String> {
    for key in ["reasoning_options", "reasoningOptions"] {
        if let Some(options) = raw.field(key).and_then(Value::as_array) {
            for option in options {
                let is_effort = option.get("type").and_then(Value::as_str).is_none_or(|t| t == "effort");
                if is_effort && option.get("values").is_some() {
                    return string_values(option.get("values"));
                }
                if is_effort && option.get("efforts").is_some() {
                    return string_values(option.get("efforts"));
                }
            }
        }
    }
    if let Some(reasoning) = raw.field("reasoning").filter(|v| v.is_object()) {
        let efforts = string_values(reasoning.get("effort").or_else(|| reasoning.get("efforts")));
        if !efforts.is_empty() {
            return efforts;
        }
    }
    string_values(raw.field("efforts"))
}

fn has_reasoning_options(raw: &impl RawFields) -> bool {
    ["reasoning_options", "reasoningOptions"]
        .iter()
        .any(|key| raw.field(key).and_then(Value::as_array).is_some_and(|o| !o.is_empty()))
}

fn is_reasoning(raw: &impl RawFields) -> bool {
    match raw.field("reasoning") {
        Some(Value::Bool(enabled)) => *enabled,
        Some(Value::Object(reasoning)) => reasoning.get("supported").and_then(Value::as_bool).unwrap_or(false),
        _ => raw
            .field("capabilities")
            .and_then(|c| c.get("reasoning"))
            .and_then(Value::as_bool)
            .unwrap_or(false),
    }
}

/// Variants for a live model, upstream `/api/model` shape
/// (`{id, settings:{reasoning:{effort}}}` per variant). Priority:
/// explicit `variants` array as-is; else one variant per explicit effort
/// (see `explicit_efforts`); else `[]` when non-effort `reasoning_options`
/// are declared (`toggle`/`budget_tokens` — no effort values to derive and
/// none invented); else the default effort set for reasoning models, and
/// `[]` for non-reasoning models.
fn variants_for(raw: &impl RawFields, package: &str) -> Arc<[Value]> {
    if let Some(variants) = raw.field("variants").and_then(Value::as_array).filter(|v| !v.is_empty()) {
        let variants: Vec<Value> = variants.iter().filter(|v| v.is_object()).cloned().collect();
        if !variants.is_empty() {
            return variants.into();
        }
    }
    let efforts = explicit_efforts(raw);
    if !efforts.is_empty() {
        return effort_variants_with(
            &efforts.iter().map(String::as_str).collect::<Vec<_>>(),
            package.contains("responses"),
        );
    }
    if has_reasoning_options(raw) {
        return Arc::from([]);
    }
    if is_reasoning(raw) {
        return effort_variants(DEFAULT_REASONING_EFFORTS);
    }
    Arc::from([])
}

/// Owned counterpart of [`capabilities_for`] for the streaming parser:
/// moves parsed `Value` fields into the final capabilities map instead of
/// cloning their BTreeMap nodes.
fn capabilities_for_owned(raw: &mut RawModel) -> Value {
    if let Some(capabilities) = raw.capabilities.take().filter(|v| !v.is_null()) {
        return capabilities;
    }
    let mut capabilities = Map::new();
    let mut insert_bool = |key: &str, value: Option<bool>| {
        if let Some(value) = value {
            capabilities.insert(key.to_owned(), json!(value));
        }
    };
    insert_bool("tools", raw.tool_call.as_ref().and_then(Value::as_bool));
    insert_bool("temperature", raw.temperature.as_ref().and_then(Value::as_bool));
    insert_bool("reasoning", raw.reasoning.as_ref().and_then(Value::as_bool));
    insert_bool("attachment", raw.attachment.as_ref().and_then(Value::as_bool));
    if let Some(freeform) = raw.freeform.take().filter(|value| value.is_array()) {
        capabilities.insert("freeform".to_owned(), freeform);
    }
    if let Some(mut modalities) = raw.modalities.take()
        && let Some(map) = modalities.as_object_mut()
    {
        for side in ["input", "output"] {
            if let Some(value) = map.remove(side).filter(|v| !v.is_null()) {
                capabilities.insert(side.to_owned(), value);
            }
        }
    }
    if capabilities.is_empty() {
        default_capabilities()
    } else {
        Value::Object(capabilities)
    }
}

fn variants_for_owned(raw: &mut RawModel, package: &str) -> Arc<[Value]> {
    if let Some(Value::Array(items)) = raw.variants.take() {
        let variants: Vec<Value> = items.into_iter().filter(Value::is_object).collect();
        if !variants.is_empty() {
            return variants.into();
        }
    }
    let efforts = explicit_efforts(raw);
    if !efforts.is_empty() {
        return effort_variants_with(
            &efforts.iter().map(String::as_str).collect::<Vec<_>>(),
            package.contains("responses"),
        );
    }
    if has_reasoning_options(raw) {
        return Arc::from([]);
    }
    if is_reasoning(raw) {
        return effort_variants(DEFAULT_REASONING_EFFORTS);
    }
    Arc::from([])
}

fn value_into_string(value: Option<Value>) -> Option<String> {
    match value {
        Some(Value::String(text)) if !text.is_empty() => Some(text),
        _ => None,
    }
}

fn raw_model_settings(compatibility: Option<&Value>, provider: &ProviderCatalog) -> Value {
    let mut settings = Map::new();
    settings.insert("baseURL".to_owned(), Value::String(provider.base_url.to_owned()));
    if provider.package == "@opencode/ai/providers/openai-compatible" {
        settings.insert("provider".to_owned(), Value::String(provider.provider_id.to_owned()));
    }
    if let Some(object) = compatibility.and_then(Value::as_object).filter(|object| !object.is_empty()) {
        settings.insert("compatibility".to_owned(), Value::Object(object.clone()));
    }
    Value::Object(settings)
}

/// Upstream `models-dev.routeCompatibility` extras: take the selected API
/// route's capabilities and serialize them into compatibility only when
/// explicitly declared (`supportsEffortUpdates`/`supportsSystemUpdates`) or
/// non-empty (`supportsToolUpdates`, known kinds deduped in order).
fn route_compatibility_extras(raw: &impl RawFields) -> Map<String, Value> {
    let mut out = Map::new();
    let Some(api) = raw.field("api").and_then(Value::as_object) else {
        return out;
    };
    let recommended = raw.field("recommended_api").and_then(Value::as_str);
    let Some(route) = recommended.and_then(|name| api.get(name)).or_else(|| api.values().next()) else {
        return out;
    };
    if let Some(field) = route
        .pointer("/compatibility/reasoning_field")
        .and_then(Value::as_str)
        .filter(|field| !field.is_empty())
    {
        out.insert("reasoningField".to_owned(), Value::String(field.to_owned()));
    }
    if let Some(field) = route
        .pointer("/compatibility/max_tokens_field")
        .and_then(Value::as_str)
        .filter(|field| matches!(*field, "max_tokens" | "max_completion_tokens"))
    {
        out.insert("maxTokensField".to_owned(), Value::String(field.to_owned()));
    }
    if let Some(field) = route
        .pointer("/compatibility/media_input")
        .and_then(Value::as_str)
        .filter(|field| !field.is_empty())
    {
        out.insert("mediaInput".to_owned(), Value::String(field.to_owned()));
    }
    if route.pointer("/capabilities/effort_updates").and_then(Value::as_bool) == Some(true) {
        out.insert("supportsEffortUpdates".to_owned(), Value::Bool(true));
    }
    if route.pointer("/capabilities/system_updates").and_then(Value::as_bool) == Some(true) {
        out.insert("supportsSystemUpdates".to_owned(), Value::Bool(true));
    }
    let mut updates: Vec<String> = Vec::new();
    if let Some(items) = route.pointer("/capabilities/tools/updates").and_then(Value::as_array) {
        for item in items {
            if let Some(kind) = item.as_str().filter(|kind| matches!(*kind, "add" | "remove" | "replace"))
                && !updates.iter().any(|existing| existing == kind)
            {
                updates.push(kind.to_string());
            }
        }
    }
    if !updates.is_empty() {
        out.insert(
            "supportsToolUpdates".to_owned(),
            Value::Array(updates.into_iter().map(Value::String).collect()),
        );
    }
    out
}

fn model_compatibility(raw: &impl RawFields) -> Option<Value> {
    let mut compatibility = raw.field("compatibility").and_then(Value::as_object).cloned().unwrap_or_default();
    for (key, value) in route_compatibility_extras(raw) {
        compatibility.insert(key, value);
    }
    (!compatibility.is_empty()).then_some(Value::Object(compatibility))
}

fn to_model_info_owned(provider: &ProviderCatalog, key: Option<&str>, mut raw: RawModel) -> Option<ModelInfo> {
    let id = value_into_string(raw.id.take()).or_else(|| key.filter(|s| !s.is_empty()).map(str::to_owned))?;
    let name = value_into_string(raw.name.take()).unwrap_or_else(|| id.clone());
    let variants = variants_for_owned(&mut raw, provider.package);
    let capabilities = capabilities_for_owned(&mut raw);
    let cost = raw.cost.take().filter(|v| !v.is_null()).map(Arc::from);
    let limit = raw.limit.take().filter(|v| !v.is_null()).map(Arc::from);
    let model_type = value_into_string(raw.model_type.take()).unwrap_or_else(|| "chat".to_owned());
    let family = value_into_string(raw.family.take());
    let mut compatibility = raw
        .compatibility
        .take()
        .and_then(|value| value.as_object().cloned())
        .unwrap_or_default();
    for (key, value) in route_compatibility_extras(&raw) {
        compatibility.insert(key, value);
    }
    let compatibility = (!compatibility.is_empty()).then_some(Value::Object(compatibility));
    let settings = raw_model_settings(compatibility.as_ref(), provider);
    Some(ModelInfo {
        id: id.clone(),
        model_id: id,
        provider_id: provider.provider_id.to_owned(),
        model_type,
        family,
        name,
        package: Some(provider.package.to_owned()),
        settings: settings.into(),
        headers: provider.headers.clone().into(),
        capabilities: capabilities.into(),
        variants,
        cost,
        limit,
        enabled: true,
        status: Some("active".to_owned()),
    })
}

fn to_model_info(provider: &ProviderCatalog, key: Option<&str>, raw: &impl RawFields) -> Option<ModelInfo> {
    if !raw.is_object() {
        return None;
    }
    let id = raw
        .field("id")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .or_else(|| key.filter(|s| !s.is_empty()))
        .map(|s| s.to_owned())?;
    let name = raw
        .field("name")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .map_or_else(|| id.clone(), |s| s.to_owned());
    Some(ModelInfo {
        id: id.clone(),
        model_id: id,
        provider_id: provider.provider_id.to_owned(),
        model_type: raw
            .field("type")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .unwrap_or("chat")
            .to_owned(),
        family: raw
            .field("family")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .map(|s| s.to_owned()),
        name,
        package: Some(provider.package.to_owned()),
        settings: raw_model_settings(model_compatibility(raw).as_ref(), provider).into(),
        headers: provider.headers.clone().into(),
        capabilities: capabilities_for(raw).into(),
        variants: variants_for(raw, provider.package),
        cost: raw.field("cost").filter(|v| !v.is_null()).cloned().map(Arc::from),
        limit: raw.field("limit").filter(|v| !v.is_null()).cloned().map(Arc::from),
        enabled: true,
        status: Some("active".to_owned()),
    })
}

/// Parse a models.dev payload, keeping only the supported providers.
/// Missing fields are tolerated: the model id falls back to the map key,
/// the name falls back to the id, and `family`/`cost`/`limit` become
/// `None` when absent.
///
/// Live refreshes use the streaming [`parse_models_dev_bytes`] path; this
/// `Value` entry point is retained as the reference parser and test oracle.
#[must_use]
#[allow(dead_code)]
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
    intern_models(&mut models);
    models
}

/// One supported provider's parsed models while streaming, kept in payload
/// map-key order until the provider's `models` value is complete.
#[derive(Default)]
struct ProviderBucket {
    entries: Vec<(String, ModelInfo)>,
    /// Set for object-shaped `models` maps: models.dev order is irrelevant,
    /// the `Value` parser sees a `BTreeMap` and would emit sorted keys.
    sort_by_key: bool,
}

/// Parsed models.dev payload: filtered chat models plus voices for the
/// four voice-capable providers, extracted in the same streaming pass.
struct ParsedModelsDev {
    models: Vec<ModelInfo>,
    voices: VoiceCatalog,
}

/// Parse a models.dev payload without materializing a [`Value`] tree for
/// the unneeded providers.
///
/// The top-level visitor matches the supported chat provider ids and
/// hands their `models` object/array to the same [`to_model_info`]
/// synthesis as [`parse_models_dev`]; the four voice provider ids are
/// scanned for realtime speech/tool models (see [`VoiceInfo`]); every
/// other provider (and every unread model field) is skipped with
/// [`serde::de::IgnoredAny`]. Output model order matches the `Value`
/// parser: `supported_providers` order, object-shaped model maps sorted
/// by key, arrays in document order.
fn parse_models_dev_payload(bytes: &[u8]) -> Result<ParsedModelsDev, serde_json::Error> {
    let catalog = serde_json::from_slice::<ModelsDevCatalog>(bytes)?;
    Ok(ParsedModelsDev {
        models: catalog.models,
        voices: catalog.voices,
    })
}

/// Parse a models.dev payload from any reader without materializing the
/// full response body. Live refresh pipes HTTP chunks through a bounded
/// channel into a blocking `serde_json::from_reader` pass; the parser
/// drops each chunk as soon as it is consumed, so a ~7 MiB models.dev
/// response no longer leaves a retainer-sized heap allocation behind.
fn parse_models_dev_reader<R: std::io::Read>(reader: R) -> Result<ParsedModelsDev, serde_json::Error> {
    let catalog = serde_json::from_reader::<R, ModelsDevCatalog>(reader)?;
    Ok(ParsedModelsDev {
        models: catalog.models,
        voices: catalog.voices,
    })
}

/// Bounded-channel adapter from async HTTP chunks to `std::io::Read`.
struct ChannelReader {
    receiver: tokio::sync::mpsc::Receiver<std::io::Result<bytes::Bytes>>,
    chunk: bytes::Bytes,
    offset: usize,
}

impl ChannelReader {
    fn new(receiver: tokio::sync::mpsc::Receiver<std::io::Result<bytes::Bytes>>) -> Self {
        Self {
            receiver,
            chunk: bytes::Bytes::new(),
            offset: 0,
        }
    }
}

impl std::io::Read for ChannelReader {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        if buf.is_empty() {
            return Ok(0);
        }
        while self.offset >= self.chunk.len() {
            match self.receiver.blocking_recv() {
                Some(Ok(chunk)) => {
                    self.chunk = chunk;
                    self.offset = 0;
                }
                Some(Err(error)) => return Err(error),
                None => return Ok(0),
            }
        }
        let count = (self.chunk.len() - self.offset).min(buf.len());
        buf[..count].copy_from_slice(&self.chunk[self.offset..self.offset + count]);
        self.offset += count;
        Ok(count)
    }
}

fn parse_models_dev_bytes(bytes: &[u8]) -> Result<Vec<ModelInfo>, serde_json::Error> {
    parse_models_dev_reader(std::io::Cursor::new(bytes)).map(|parsed| parsed.models)
}

#[derive(Default)]
struct ModelsDevCatalog {
    models: Vec<ModelInfo>,
    voices: VoiceCatalog,
}

impl<'de> serde::Deserialize<'de> for ModelsDevCatalog {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        deserializer.deserialize_any(ModelsDevVisitor)
    }
}

struct ModelsDevVisitor;

impl<'de> serde::de::Visitor<'de> for ModelsDevVisitor {
    type Value = ModelsDevCatalog;

    fn expecting(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str("a models.dev provider map")
    }

    fn visit_map<A>(self, mut map: A) -> Result<Self::Value, A::Error>
    where
        A: serde::de::MapAccess<'de>,
    {
        let providers = supported_providers();
        let mut buckets: Vec<ProviderBucket> = providers.iter().map(|_| ProviderBucket::default()).collect();
        let mut pool = InternPool::default();
        let mut voices = VoiceCatalog::new();
        while let Some(provider_id) = map.next_key::<String>()? {
            if let Some(index) = providers.iter().position(|provider| provider.provider_id == provider_id) {
                map.next_value_seed(ProviderSeed {
                    provider: &providers[index],
                    bucket: &mut buckets[index],
                    pool: &mut pool,
                })?;
            } else if is_voice_provider(&provider_id) {
                let mut provider_voices = Vec::new();
                map.next_value_seed(VoiceProviderSeed { out: &mut provider_voices })?;
                if !provider_voices.is_empty() {
                    voices.insert(provider_id, provider_voices);
                }
            } else {
                // The other unneeded providers: scan past without allocating.
                map.next_value::<serde::de::IgnoredAny>()?;
            }
        }
        let mut models = Vec::new();
        for mut bucket in buckets {
            if bucket.sort_by_key {
                bucket.entries.sort_by(|a, b| a.0.cmp(&b.0));
            }
            models.extend(bucket.entries.into_iter().map(|(_, model)| model));
        }
        Ok(ModelsDevCatalog { models, voices })
    }

    // Non-object payloads parse to nothing, as `parse_models_dev` does.
    fn visit_unit<E>(self) -> Result<Self::Value, E> {
        Ok(ModelsDevCatalog::default())
    }

    fn visit_bool<E>(self, _value: bool) -> Result<Self::Value, E> {
        Ok(ModelsDevCatalog::default())
    }

    fn visit_i64<E>(self, _value: i64) -> Result<Self::Value, E> {
        Ok(ModelsDevCatalog::default())
    }

    fn visit_u64<E>(self, _value: u64) -> Result<Self::Value, E> {
        Ok(ModelsDevCatalog::default())
    }

    fn visit_f64<E>(self, _value: f64) -> Result<Self::Value, E> {
        Ok(ModelsDevCatalog::default())
    }

    fn visit_str<E>(self, _value: &str) -> Result<Self::Value, E> {
        Ok(ModelsDevCatalog::default())
    }

    fn visit_string<E>(self, _value: String) -> Result<Self::Value, E> {
        Ok(ModelsDevCatalog::default())
    }

    fn visit_seq<A>(self, mut seq: A) -> Result<Self::Value, A::Error>
    where
        A: serde::de::SeqAccess<'de>,
    {
        while seq.next_element::<serde::de::IgnoredAny>()?.is_some() {}
        Ok(ModelsDevCatalog::default())
    }
}

/// Walk one voice provider object (`openai`, `xai`, `google`, `opencode`)
/// and extract only its `models` map.
struct VoiceProviderSeed<'a> {
    out: &'a mut Vec<VoiceInfo>,
}

impl<'de> serde::de::DeserializeSeed<'de> for VoiceProviderSeed<'_> {
    type Value = ();

    fn deserialize<D>(self, deserializer: D) -> Result<Self::Value, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        deserializer.deserialize_any(VoiceProviderVisitor { out: self.out })
    }
}

struct VoiceProviderVisitor<'a> {
    out: &'a mut Vec<VoiceInfo>,
}

impl<'de> serde::de::Visitor<'de> for VoiceProviderVisitor<'_> {
    type Value = ();

    fn expecting(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str("a models.dev provider object")
    }

    fn visit_map<A>(self, mut map: A) -> Result<Self::Value, A::Error>
    where
        A: serde::de::MapAccess<'de>,
    {
        while let Some(key) = map.next_key::<String>()? {
            if key == "models" {
                map.next_value_seed(VoiceModelsSeed { out: self.out })?;
            } else {
                map.next_value::<serde::de::IgnoredAny>()?;
            }
        }
        Ok(())
    }

    fn visit_unit<E>(self) -> Result<Self::Value, E> {
        Ok(())
    }

    fn visit_bool<E>(self, _value: bool) -> Result<Self::Value, E> {
        Ok(())
    }

    fn visit_i64<E>(self, _value: i64) -> Result<Self::Value, E> {
        Ok(())
    }

    fn visit_u64<E>(self, _value: u64) -> Result<Self::Value, E> {
        Ok(())
    }

    fn visit_f64<E>(self, _value: f64) -> Result<Self::Value, E> {
        Ok(())
    }

    fn visit_str<E>(self, _value: &str) -> Result<Self::Value, E> {
        Ok(())
    }

    fn visit_string<E>(self, _value: String) -> Result<Self::Value, E> {
        Ok(())
    }

    fn visit_seq<A>(self, mut seq: A) -> Result<Self::Value, A::Error>
    where
        A: serde::de::SeqAccess<'de>,
    {
        while seq.next_element::<serde::de::IgnoredAny>()?.is_some() {}
        Ok(())
    }
}

struct VoiceModelsSeed<'a> {
    out: &'a mut Vec<VoiceInfo>,
}

impl<'de> serde::de::DeserializeSeed<'de> for VoiceModelsSeed<'_> {
    type Value = ();

    fn deserialize<D>(self, deserializer: D) -> Result<Self::Value, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        deserializer.deserialize_any(VoiceModelsVisitor { out: self.out })
    }
}

struct VoiceModelsVisitor<'a> {
    out: &'a mut Vec<VoiceInfo>,
}

impl<'de> serde::de::Visitor<'de> for VoiceModelsVisitor<'_> {
    type Value = ();

    fn expecting(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str("a models.dev models map or array")
    }

    fn visit_map<A>(self, mut map: A) -> Result<Self::Value, A::Error>
    where
        A: serde::de::MapAccess<'de>,
    {
        while let Some(_key) = map.next_key::<String>()? {
            let model = map.next_value_seed(VoiceModelSeed)?;
            if let Some(voice) = model {
                self.out.push(voice);
            }
        }
        Ok(())
    }

    fn visit_seq<A>(self, mut seq: A) -> Result<Self::Value, A::Error>
    where
        A: serde::de::SeqAccess<'de>,
    {
        while let Some(voice) = seq.next_element_seed(VoiceModelSeed)? {
            if let Some(voice) = voice {
                self.out.push(voice);
            }
        }
        Ok(())
    }

    fn visit_unit<E>(self) -> Result<Self::Value, E> {
        Ok(())
    }

    fn visit_bool<E>(self, _value: bool) -> Result<Self::Value, E> {
        Ok(())
    }

    fn visit_i64<E>(self, _value: i64) -> Result<Self::Value, E> {
        Ok(())
    }

    fn visit_u64<E>(self, _value: u64) -> Result<Self::Value, E> {
        Ok(())
    }

    fn visit_f64<E>(self, _value: f64) -> Result<Self::Value, E> {
        Ok(())
    }

    fn visit_str<E>(self, _value: &str) -> Result<Self::Value, E> {
        Ok(())
    }

    fn visit_string<E>(self, _value: String) -> Result<Self::Value, E> {
        Ok(())
    }
}

/// The first key of a model's `api` object in document order (upstream
/// `Object.keys(model.api)[0]`). A `serde_json::Value` object sorts keys,
/// so a small visitor is required to keep the provider's declared default
/// API.
struct FirstApiKey(Option<String>);

impl<'de> serde::Deserialize<'de> for FirstApiKey {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        deserializer.deserialize_any(FirstApiKeyVisitor)
    }
}

struct FirstApiKeyVisitor;

impl<'de> serde::de::Visitor<'de> for FirstApiKeyVisitor {
    type Value = FirstApiKey;

    fn expecting(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str("a models.dev model api map")
    }

    fn visit_map<A>(self, mut map: A) -> Result<Self::Value, A::Error>
    where
        A: serde::de::MapAccess<'de>,
    {
        let mut first = None;
        while let Some(key) = map.next_key::<String>()? {
            if first.is_none() {
                first = Some(key);
            }
            map.next_value::<serde::de::IgnoredAny>()?;
        }
        Ok(FirstApiKey(first))
    }

    fn visit_unit<E>(self) -> Result<Self::Value, E> {
        Ok(FirstApiKey(None))
    }

    fn visit_bool<E>(self, _value: bool) -> Result<Self::Value, E> {
        Ok(FirstApiKey(None))
    }

    fn visit_i64<E>(self, _value: i64) -> Result<Self::Value, E> {
        Ok(FirstApiKey(None))
    }

    fn visit_u64<E>(self, _value: u64) -> Result<Self::Value, E> {
        Ok(FirstApiKey(None))
    }

    fn visit_f64<E>(self, _value: f64) -> Result<Self::Value, E> {
        Ok(FirstApiKey(None))
    }

    fn visit_str<E>(self, _value: &str) -> Result<Self::Value, E> {
        Ok(FirstApiKey(None))
    }

    fn visit_string<E>(self, _value: String) -> Result<Self::Value, E> {
        Ok(FirstApiKey(None))
    }

    fn visit_seq<A>(self, mut seq: A) -> Result<Self::Value, A::Error>
    where
        A: serde::de::SeqAccess<'de>,
    {
        while seq.next_element::<serde::de::IgnoredAny>()?.is_some() {}
        Ok(FirstApiKey(None))
    }
}

#[derive(Default)]
struct RawVoiceModel {
    id: Option<Value>,
    name: Option<Value>,
    model_type: Option<Value>,
    release_date: Option<Value>,
    status: Option<Value>,
    api: Option<FirstApiKey>,
    modalities: Option<Value>,
    capabilities: Option<Value>,
}

struct VoiceModelSeed;

impl<'de> serde::de::DeserializeSeed<'de> for VoiceModelSeed {
    type Value = Option<VoiceInfo>;

    fn deserialize<D>(self, deserializer: D) -> Result<Self::Value, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        deserializer.deserialize_any(VoiceModelVisitor)
    }
}

struct VoiceModelVisitor;

impl<'de> serde::de::Visitor<'de> for VoiceModelVisitor {
    type Value = Option<VoiceInfo>;

    fn expecting(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str("a models.dev voice model object")
    }

    fn visit_map<A>(self, mut map: A) -> Result<Self::Value, A::Error>
    where
        A: serde::de::MapAccess<'de>,
    {
        let mut raw = RawVoiceModel::default();
        while let Some(field) = map.next_key::<String>()? {
            match field.as_str() {
                "id" => raw.id = Some(map.next_value()?),
                "name" => raw.name = Some(map.next_value()?),
                "type" => raw.model_type = Some(map.next_value()?),
                "release_date" => raw.release_date = Some(map.next_value()?),
                "status" => raw.status = Some(map.next_value()?),
                "api" => raw.api = Some(map.next_value()?),
                "modalities" => raw.modalities = Some(map.next_value()?),
                "capabilities" => raw.capabilities = Some(map.next_value()?),
                _ => {
                    map.next_value::<serde::de::IgnoredAny>()?;
                }
            }
        }
        if raw.model_type.as_ref().and_then(Value::as_str) != Some("realtime") {
            return Ok(None);
        }
        if raw.status.as_ref().and_then(Value::as_str) == Some("deprecated") {
            return Ok(None);
        }
        let id = raw
            .id
            .as_ref()
            .and_then(Value::as_str)
            .filter(|value| !value.is_empty())
            .map(str::to_owned);
        let name = raw
            .name
            .as_ref()
            .and_then(Value::as_str)
            .filter(|value| !value.is_empty())
            .map(str::to_owned);
        let release_date = raw
            .release_date
            .as_ref()
            .and_then(Value::as_str)
            .filter(|value| !value.is_empty())
            .map(str::to_owned);
        let api = raw.api.and_then(|value| value.0).filter(|value| !value.is_empty());
        let speaks = raw
            .modalities
            .as_ref()
            .and_then(|value| value.get("output"))
            .and_then(Value::as_array)
            .is_some_and(|items| {
                items
                    .iter()
                    .any(|item| item.as_str().is_some_and(|value| value.starts_with("audio")))
            });
        let supports_tools = raw
            .capabilities
            .as_ref()
            .and_then(|value| value.pointer("/tools/supported"))
            .and_then(Value::as_bool)
            .unwrap_or(false);
        match (id, name, release_date, api) {
            (Some(id), Some(name), Some(release_date), Some(api)) if speaks && supports_tools => Ok(Some(VoiceInfo {
                id,
                name,
                api,
                release_date,
            })),
            _ => Ok(None),
        }
    }

    fn visit_unit<E>(self) -> Result<Self::Value, E> {
        Ok(None)
    }

    fn visit_bool<E>(self, _value: bool) -> Result<Self::Value, E> {
        Ok(None)
    }

    fn visit_i64<E>(self, _value: i64) -> Result<Self::Value, E> {
        Ok(None)
    }

    fn visit_u64<E>(self, _value: u64) -> Result<Self::Value, E> {
        Ok(None)
    }

    fn visit_f64<E>(self, _value: f64) -> Result<Self::Value, E> {
        Ok(None)
    }

    fn visit_str<E>(self, _value: &str) -> Result<Self::Value, E> {
        Ok(None)
    }

    fn visit_string<E>(self, _value: String) -> Result<Self::Value, E> {
        Ok(None)
    }

    fn visit_seq<A>(self, mut seq: A) -> Result<Self::Value, A::Error>
    where
        A: serde::de::SeqAccess<'de>,
    {
        while seq.next_element::<serde::de::IgnoredAny>()?.is_some() {}
        Ok(None)
    }
}

struct ProviderSeed<'a> {
    provider: &'a ProviderCatalog,
    bucket: &'a mut ProviderBucket,
    pool: &'a mut InternPool,
}

impl<'de> serde::de::DeserializeSeed<'de> for ProviderSeed<'_> {
    type Value = ();

    fn deserialize<D>(self, deserializer: D) -> Result<Self::Value, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        deserializer.deserialize_any(ProviderVisitor {
            provider: self.provider,
            bucket: self.bucket,
            pool: self.pool,
        })
    }
}

struct ProviderVisitor<'a> {
    provider: &'a ProviderCatalog,
    bucket: &'a mut ProviderBucket,
    pool: &'a mut InternPool,
}

impl<'de> serde::de::Visitor<'de> for ProviderVisitor<'_> {
    type Value = ();

    fn expecting(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str("a models.dev provider object")
    }

    fn visit_map<A>(self, mut map: A) -> Result<Self::Value, A::Error>
    where
        A: serde::de::MapAccess<'de>,
    {
        while let Some(key) = map.next_key::<String>()? {
            if key == "models" {
                map.next_value_seed(ModelsSeed {
                    provider: self.provider,
                    bucket: self.bucket,
                    pool: self.pool,
                })?;
            } else {
                map.next_value::<serde::de::IgnoredAny>()?;
            }
        }
        Ok(())
    }

    // A non-object provider carries no `models`; the `Value` parser's
    // `get("models")` returns `None` for those shapes too.
    fn visit_unit<E>(self) -> Result<Self::Value, E> {
        Ok(())
    }

    fn visit_bool<E>(self, _value: bool) -> Result<Self::Value, E> {
        Ok(())
    }

    fn visit_i64<E>(self, _value: i64) -> Result<Self::Value, E> {
        Ok(())
    }

    fn visit_u64<E>(self, _value: u64) -> Result<Self::Value, E> {
        Ok(())
    }

    fn visit_f64<E>(self, _value: f64) -> Result<Self::Value, E> {
        Ok(())
    }

    fn visit_str<E>(self, _value: &str) -> Result<Self::Value, E> {
        Ok(())
    }

    fn visit_string<E>(self, _value: String) -> Result<Self::Value, E> {
        Ok(())
    }

    fn visit_seq<A>(self, mut seq: A) -> Result<Self::Value, A::Error>
    where
        A: serde::de::SeqAccess<'de>,
    {
        while seq.next_element::<serde::de::IgnoredAny>()?.is_some() {}
        Ok(())
    }
}

struct ModelsSeed<'a> {
    provider: &'a ProviderCatalog,
    bucket: &'a mut ProviderBucket,
    pool: &'a mut InternPool,
}

impl<'de> serde::de::DeserializeSeed<'de> for ModelsSeed<'_> {
    type Value = ();

    fn deserialize<D>(self, deserializer: D) -> Result<Self::Value, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        deserializer.deserialize_any(ModelsVisitor {
            provider: self.provider,
            bucket: self.bucket,
            pool: self.pool,
        })
    }
}

struct ModelsVisitor<'a> {
    provider: &'a ProviderCatalog,
    bucket: &'a mut ProviderBucket,
    pool: &'a mut InternPool,
}

impl<'de> serde::de::Visitor<'de> for ModelsVisitor<'_> {
    type Value = ();

    fn expecting(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str("a models.dev models map or array")
    }

    fn visit_map<A>(self, mut map: A) -> Result<Self::Value, A::Error>
    where
        A: serde::de::MapAccess<'de>,
    {
        self.bucket.sort_by_key = true;
        while let Some(key) = map.next_key::<String>()? {
            let model = map.next_value_seed(ModelSeed {
                provider: self.provider,
                key: Some(&key),
            })?;
            if let Some(mut model) = model {
                self.pool.intern_model(&mut model);
                self.bucket.entries.push((key, model));
            }
        }
        Ok(())
    }

    fn visit_seq<A>(self, mut seq: A) -> Result<Self::Value, A::Error>
    where
        A: serde::de::SeqAccess<'de>,
    {
        while let Some(model) = seq.next_element_seed(ModelSeed {
            provider: self.provider,
            key: None,
        })? {
            if let Some(mut model) = model {
                self.pool.intern_model(&mut model);
                self.bucket.entries.push((String::new(), model));
            }
        }
        Ok(())
    }

    // Any other `models` shape yields no models, matching the `Value`
    // parser's catch-all arm.
    fn visit_unit<E>(self) -> Result<Self::Value, E> {
        Ok(())
    }

    fn visit_bool<E>(self, _value: bool) -> Result<Self::Value, E> {
        Ok(())
    }

    fn visit_i64<E>(self, _value: i64) -> Result<Self::Value, E> {
        Ok(())
    }

    fn visit_u64<E>(self, _value: u64) -> Result<Self::Value, E> {
        Ok(())
    }

    fn visit_f64<E>(self, _value: f64) -> Result<Self::Value, E> {
        Ok(())
    }

    fn visit_str<E>(self, _value: &str) -> Result<Self::Value, E> {
        Ok(())
    }

    fn visit_string<E>(self, _value: String) -> Result<Self::Value, E> {
        Ok(())
    }
}

/// Raw model fields the live catalog reads; every other model key is
/// skipped. Values stay as [`Value`] only for the small, recognized fields
/// (the same ones `to_model_info` inspects), so no payload-sized tree is
/// built.
#[derive(Default)]
struct RawModel {
    id: Option<Value>,
    compatibility: Option<Value>,
    api: Option<Value>,
    recommended_api: Option<Value>,
    name: Option<Value>,
    model_type: Option<Value>,
    family: Option<Value>,
    capabilities: Option<Value>,
    tool_call: Option<Value>,
    temperature: Option<Value>,
    attachment: Option<Value>,
    modalities: Option<Value>,
    freeform: Option<Value>,
    reasoning: Option<Value>,
    reasoning_options: Option<Value>,
    reasoning_options_camel: Option<Value>,
    efforts: Option<Value>,
    variants: Option<Value>,
    cost: Option<Value>,
    limit: Option<Value>,
}

impl RawFields for RawModel {
    fn field(&self, key: &str) -> Option<&Value> {
        match key {
            "id" => self.id.as_ref(),
            "compatibility" => self.compatibility.as_ref(),
            "api" => self.api.as_ref(),
            "recommended_api" => self.recommended_api.as_ref(),
            "name" => self.name.as_ref(),
            "type" => self.model_type.as_ref(),
            "family" => self.family.as_ref(),
            "capabilities" => self.capabilities.as_ref(),
            "tool_call" => self.tool_call.as_ref(),
            "temperature" => self.temperature.as_ref(),
            "attachment" => self.attachment.as_ref(),
            "modalities" => self.modalities.as_ref(),
            "freeform" => self.freeform.as_ref(),
            "reasoning" => self.reasoning.as_ref(),
            "reasoning_options" => self.reasoning_options.as_ref(),
            "reasoningOptions" => self.reasoning_options_camel.as_ref(),
            "efforts" => self.efforts.as_ref(),
            "variants" => self.variants.as_ref(),
            "cost" => self.cost.as_ref(),
            "limit" => self.limit.as_ref(),
            _ => None,
        }
    }

    fn is_object(&self) -> bool {
        true
    }
}

struct ModelSeed<'a> {
    provider: &'a ProviderCatalog,
    key: Option<&'a str>,
}

impl<'de> serde::de::DeserializeSeed<'de> for ModelSeed<'_> {
    type Value = Option<ModelInfo>;

    fn deserialize<D>(self, deserializer: D) -> Result<Self::Value, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        deserializer.deserialize_any(ModelVisitor {
            provider: self.provider,
            key: self.key,
        })
    }
}

struct ModelVisitor<'a> {
    provider: &'a ProviderCatalog,
    key: Option<&'a str>,
}

impl<'de> serde::de::Visitor<'de> for ModelVisitor<'_> {
    type Value = Option<ModelInfo>;

    fn expecting(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str("a models.dev model object")
    }

    fn visit_map<A>(self, mut map: A) -> Result<Self::Value, A::Error>
    where
        A: serde::de::MapAccess<'de>,
    {
        let mut raw = RawModel::default();
        while let Some(field) = map.next_key::<String>()? {
            match field.as_str() {
                "id" => raw.id = Some(map.next_value()?),
                "compatibility" => raw.compatibility = Some(map.next_value()?),
                "api" => raw.api = Some(map.next_value()?),
                "recommended_api" => raw.recommended_api = Some(map.next_value()?),
                "name" => raw.name = Some(map.next_value()?),
                "type" => raw.model_type = Some(map.next_value()?),
                "family" => raw.family = Some(map.next_value()?),
                "capabilities" => raw.capabilities = Some(map.next_value()?),
                "tool_call" => raw.tool_call = Some(map.next_value()?),
                "temperature" => raw.temperature = Some(map.next_value()?),
                "attachment" => raw.attachment = Some(map.next_value()?),
                "modalities" => raw.modalities = Some(map.next_value()?),
                "freeform" => raw.freeform = Some(map.next_value()?),
                "reasoning" => raw.reasoning = Some(map.next_value()?),
                "reasoning_options" => raw.reasoning_options = Some(map.next_value()?),
                "reasoningOptions" => raw.reasoning_options_camel = Some(map.next_value()?),
                "efforts" => raw.efforts = Some(map.next_value()?),
                "variants" => raw.variants = Some(map.next_value()?),
                "cost" => raw.cost = Some(map.next_value()?),
                "limit" => raw.limit = Some(map.next_value()?),
                _ => {
                    map.next_value::<serde::de::IgnoredAny>()?;
                }
            }
        }
        Ok(to_model_info_owned(self.provider, self.key, raw))
    }

    // Non-object model entries are skipped, like `to_model_info`'s object
    // check on a `Value`.
    fn visit_unit<E>(self) -> Result<Self::Value, E> {
        Ok(None)
    }

    fn visit_bool<E>(self, _value: bool) -> Result<Self::Value, E> {
        Ok(None)
    }

    fn visit_i64<E>(self, _value: i64) -> Result<Self::Value, E> {
        Ok(None)
    }

    fn visit_u64<E>(self, _value: u64) -> Result<Self::Value, E> {
        Ok(None)
    }

    fn visit_f64<E>(self, _value: f64) -> Result<Self::Value, E> {
        Ok(None)
    }

    fn visit_str<E>(self, _value: &str) -> Result<Self::Value, E> {
        Ok(None)
    }

    fn visit_string<E>(self, _value: String) -> Result<Self::Value, E> {
        Ok(None)
    }

    fn visit_seq<A>(self, mut seq: A) -> Result<Self::Value, A::Error>
    where
        A: serde::de::SeqAccess<'de>,
    {
        while seq.next_element::<serde::de::IgnoredAny>()?.is_some() {}
        Ok(None)
    }
}

const BEDROCK_INHERITED_KEYS: &[&str] = &[
    "profile",
    "credentials",
    "auth",
    "accessKeyId",
    "secretAccessKey",
    "sessionToken",
    "credentialProvider",
    "bearerToken",
    "endpoint",
];
const AZURE_CONNECTION_KEYS: &[&str] = &["resourceName", "apiVersion", "useDeploymentBasedUrls"];
const VERTEX_CONNECTION_KEYS: &[&str] = &["project", "location"];
const CLOUDFLARE_CONNECTION_KEYS: &[&str] = &["accountId"];

fn package_provider_target(package: &str) -> Option<&'static str> {
    let package = package.trim().to_ascii_lowercase();
    if package.is_empty() {
        return None;
    }
    if package == "@opencode/ai/protocols/openai-transcription" || package == "@opencode/ai/providers/openai-compatible/transcriptions" {
        return Some("openai-compatible");
    }
    if package.contains("amazon-bedrock") || package.contains("bedrock") {
        return Some("amazon-bedrock");
    }
    if package.contains("alibaba") {
        return Some("alibaba");
    }
    if package.contains("google-vertex") {
        return Some("google-vertex");
    }
    if package.contains("azure") {
        return Some("azure");
    }
    if package.contains("cloudflare-workers-ai") {
        return Some("cloudflare-workers-ai");
    }
    if package.contains("anthropic") {
        return Some("anthropic");
    }
    if package.contains("openrouter") {
        return Some("openrouter");
    }
    if package.contains("openai-compatible") {
        return Some("openai-compatible");
    }
    if package.contains("openai") {
        return Some("openai");
    }
    if package.contains("google") || package.contains("gemini") {
        return Some("google");
    }
    if package.starts_with("@opencode/ai/") {
        return Some("other");
    }
    None
}

fn filter_inherited_provider_settings(provider_id: &str, provider: &Value, model_package: Option<&str>, settings: &mut Map<String, Value>) {
    let canonical = provider
        .get("canonical")
        .and_then(Value::as_str)
        .filter(|value| !value.trim().is_empty());
    let provider_package = provider.get("package").and_then(Value::as_str);
    let provider_target = provider_package.and_then(package_provider_target);
    let bedrock_provider = canonical.is_some_and(|id| id.eq_ignore_ascii_case("amazon-bedrock"))
        || provider_id.eq_ignore_ascii_case("amazon-bedrock")
        || provider_target == Some("amazon-bedrock");
    if bedrock_provider {
        // A foreign package keeps its own settings; Alibaba still reads region.
        if let Some(target) = model_package.and_then(package_provider_target)
            && target != "amazon-bedrock"
        {
            let mut keys: Vec<&str> = BEDROCK_INHERITED_KEYS.to_vec();
            if target != "alibaba" {
                keys.push("region");
            }
            for key in keys {
                settings.remove(key);
            }
        }
        return;
    }
    let scope = canonical.unwrap_or(provider_id);
    let connection_keys = if scope.eq_ignore_ascii_case("google-vertex") || provider_target == Some("google-vertex") {
        Some(("@opencode/ai/providers/google-vertex", VERTEX_CONNECTION_KEYS))
    } else if scope.eq_ignore_ascii_case("azure") {
        Some(("@opencode/ai/providers/azure", AZURE_CONNECTION_KEYS))
    } else if scope.eq_ignore_ascii_case("cloudflare-workers-ai") || provider_target == Some("cloudflare-workers-ai") {
        Some(("@opencode/ai/providers/cloudflare-workers-ai", CLOUDFLARE_CONNECTION_KEYS))
    } else {
        None
    };
    if let Some((package_prefix, keys)) = connection_keys {
        let specifier = model_package.or(provider_package).unwrap_or("");
        if !specifier.starts_with(package_prefix) {
            for key in keys {
                settings.remove(*key);
            }
        }
    }
}

fn config_settings(provider_id: &str, provider: &Value, model: &Value) -> Value {
    let model_package = model
        .get("package")
        .and_then(Value::as_str)
        .filter(|value| !value.trim().is_empty())
        .or_else(|| {
            provider
                .get("package")
                .and_then(Value::as_str)
                .filter(|value| !value.trim().is_empty())
        });
    let provider_region = provider
        .get("settings")
        .and_then(|settings| settings.get("region"))
        .and_then(Value::as_str)
        .filter(|value| !value.trim().is_empty())
        .map(str::to_owned);
    let mut settings = Map::new();
    if let Some(provider_settings) = provider.get("settings").and_then(Value::as_object).filter(|o| !o.is_empty()) {
        settings = provider_settings.clone();
        filter_inherited_provider_settings(provider_id, provider, model_package, &mut settings);
    }
    for source in [provider, model] {
        if let Some(base_url) = source.get("baseURL").and_then(Value::as_str).filter(|s| !s.is_empty()) {
            settings
                .entry("baseURL".to_owned())
                .or_insert_with(|| Value::String(base_url.to_owned()));
        }
    }
    if let Some(model_settings) = model.get("settings").and_then(Value::as_object) {
        for (key, value) in model_settings {
            settings.insert(key.clone(), value.clone());
        }
    }
    // Catalog Bedrock URLs are model settings while `region` is a provider setting.
    let region = settings
        .get("region")
        .and_then(Value::as_str)
        .filter(|value| !value.trim().is_empty())
        .map(str::to_owned)
        .or(provider_region);
    if let (Some(region), Some(base_url)) = (
        region.as_deref(),
        settings
            .get("baseURL")
            .and_then(Value::as_str)
            .filter(|value| value.contains("${AWS_REGION}")),
    ) {
        let prepared = base_url.replace("${AWS_REGION}", region.trim());
        settings.insert("baseURL".to_owned(), Value::String(prepared));
    }
    Value::Object(settings)
}

/// Merge config/provider `compatibility` objects and embed them in model settings
/// (the existing internal settings surface) so protocol adapters can read them
/// without adding a top-level `ModelInfo` field. `compatibility` is a reserved
/// request-body key, so it never leaks into provider request bodies.
fn config_compatibility(provider: &Value, model: &Value) -> Option<Value> {
    let mut out = Map::new();
    for source in [
        provider.get("compatibility"),
        provider.get("settings").and_then(|value| value.get("compatibility")),
        model.get("compatibility"),
        model.get("settings").and_then(|value| value.get("compatibility")),
    ] {
        if let Some(object) = source.and_then(Value::as_object) {
            for (key, value) in object {
                out.insert(key.clone(), value.clone());
            }
        }
    }
    (!out.is_empty()).then_some(Value::Object(out))
}

fn config_model_settings(provider_id: &str, provider: &Value, model: &Value) -> Value {
    let mut settings = config_settings(provider_id, provider, model);
    if let Some(compatibility) = config_compatibility(provider, model) {
        match settings.as_object_mut() {
            Some(object) => {
                let merged = match object.get("compatibility").and_then(Value::as_object) {
                    Some(existing) => {
                        let mut map = existing.clone();
                        if let Some(overlay) = compatibility.as_object() {
                            for (key, value) in overlay {
                                map.insert(key.clone(), value.clone());
                            }
                        }
                        Value::Object(map)
                    }
                    None => compatibility,
                };
                object.insert("compatibility".to_string(), merged);
            }
            None => settings = json!({"compatibility": compatibility}),
        }
    }
    let package = model
        .get("package")
        .and_then(Value::as_str)
        .filter(|value| !value.trim().is_empty())
        .or_else(|| {
            provider
                .get("package")
                .and_then(Value::as_str)
                .filter(|value| !value.trim().is_empty())
        })
        .map(crate::providers::normalize_package_name);
    if let Some(package) = package.as_deref() {
        crate::providers::add_provider_identity(provider_id, package, &mut settings);
    }
    settings
}

fn config_headers(provider: &Value, model: &Value) -> BTreeMap<String, String> {
    let mut headers = BTreeMap::new();
    for source in [provider, model] {
        if let Some(map) = source.get("headers").and_then(Value::as_object) {
            for (key, value) in map {
                if let Some(value) = value.as_str() {
                    headers.insert(key.clone(), value.to_owned());
                }
            }
        }
    }
    headers
}

/// Explicit `variants` array from a config model def, passed through
/// verbatim: every object entry (`{id, settings, ...}`) is cloned as-is,
/// matching the object filter `variants_for` applies to live models.
/// Absent or non-array yields no variants — unlike the live path, the
/// config path synthesizes none from reasoning/effort fields.
fn config_variants(raw: &Value) -> Arc<[Value]> {
    raw.get("variants")
        .and_then(Value::as_array)
        .map(|variants| variants.iter().filter(|v| v.is_object()).cloned().collect::<Vec<_>>().into())
        .unwrap_or_else(|| Arc::from([]))
}

/// Build models from a merged `opencode.json` config value (the shape
/// returned by `config::load(...).raw`): `providers.<id>.models` is a map
/// whose keys are model ids (values may be `{}`), or an array of model
/// objects with an `id`. The legacy singular `provider` section is also
/// accepted. Explicit model fields (`name`, `type`, `family`, `package`,
/// `settings`, `cost`, `limit`, `capabilities`, `variants`, `enabled`,
/// `status`) win; `package`/`settings`/`headers` fall back to the provider
/// entry. A `variants` array on the model def is preserved verbatim (see
/// `config_variants`). Malformed providers/models are skipped, never
/// panicked on.
#[must_use]
pub fn config_models(cfg: &Value) -> Vec<ModelInfo> {
    let mut models: Vec<ModelInfo> = Vec::new();
    for section in ["providers", "provider"] {
        let Some(providers) = cfg.get(section).and_then(Value::as_object) else {
            continue;
        };
        for (provider_id, provider) in providers {
            if provider_id.is_empty() || !provider.is_object() {
                continue;
            }
            let Some(raw_models) = provider.get("models") else {
                continue;
            };
            let entries: Vec<(Option<&str>, &Value)> = match raw_models {
                Value::Object(map) => map.iter().map(|(key, model)| (Some(key.as_str()), model)).collect(),
                Value::Array(items) => items.iter().map(|model| (None, model)).collect(),
                _ => continue,
            };
            for (key, raw) in entries {
                if !raw.is_object() {
                    continue;
                }
                let Some(id) = raw
                    .get("id")
                    .and_then(Value::as_str)
                    .filter(|s| !s.is_empty())
                    .or_else(|| raw.get("modelID").and_then(Value::as_str).filter(|s| !s.is_empty()))
                    .or_else(|| key.filter(|s| !s.is_empty()))
                    .map(|s| s.to_owned())
                else {
                    continue;
                };
                let model = ModelInfo {
                    name: raw
                        .get("name")
                        .and_then(Value::as_str)
                        .filter(|s| !s.is_empty())
                        .map_or_else(|| id.clone(), |s| s.to_owned()),
                    id: id.clone(),
                    model_id: id,
                    provider_id: provider_id.clone(),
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
                    package: raw
                        .get("package")
                        .and_then(Value::as_str)
                        .filter(|s| !s.is_empty())
                        .or_else(|| provider.get("package").and_then(Value::as_str).filter(|s| !s.is_empty()))
                        .map(crate::providers::normalize_package_name),
                    settings: config_model_settings(provider_id, provider, raw).into(),
                    headers: config_headers(provider, raw).into(),
                    capabilities: capabilities_for(raw).into(),
                    variants: config_variants(raw),
                    cost: raw.get("cost").filter(|v| !v.is_null()).cloned().map(Arc::from),
                    limit: raw.get("limit").filter(|v| !v.is_null()).cloned().map(Arc::from),
                    enabled: raw.get("enabled").and_then(Value::as_bool).unwrap_or(true),
                    status: Some(
                        raw.get("status")
                            .and_then(Value::as_str)
                            .filter(|s| !s.is_empty())
                            .unwrap_or("active")
                            .to_owned(),
                    ),
                };
                let merged = merge_models(std::mem::take(&mut models), vec![model]);
                models = merged;
            }
        }
    }
    intern_models(&mut models);
    models
}

/// Upsert `extra` into `models` by `(provider_id, id/model_id)`: an existing
/// entry is replaced in place, wholesale — `extra` wins every field, with
/// no per-field merging or fallback to the replaced entry's values (so a
/// config model with no `variants`/`cost`/`limit` clears the live model's).
/// New entries are appended in order.
#[must_use]
pub fn merge_models(mut models: Vec<ModelInfo>, extra: Vec<ModelInfo>) -> Vec<ModelInfo> {
    for model in extra {
        if let Some(existing) = models
            .iter_mut()
            .find(|m| m.provider_id == model.provider_id && (m.id == model.id || m.model_id == model.model_id))
        {
            *existing = model;
        } else {
            models.push(model);
        }
    }
    models
}

/// Share identical catalog JSON across `models` (r19 P2): repeated
/// `settings`/`capabilities`/`variants`/`headers`/`cost`/`limit` values
/// (measured: 980 variant instances over 7 distinct values, 415 settings
/// over 2, 415 capabilities over 53, 415 headers over 2) are replaced by
/// clones of one interned `Arc` per distinct canonical JSON string.
/// Values stay byte-identical on the wire (`Arc` serializes transparently,
/// and the canonical key is the compact serialization itself). The hash
/// maps are transient and dropped on return. Idempotent: re-running on
/// already-interned models is a no-op in effect.
pub fn intern_models(models: &mut [ModelInfo]) {
    let mut pool = InternPool::default();
    for model in models {
        pool.intern_model(model);
    }
}

fn intern_shared<T: serde::Serialize + ?Sized>(
    map: &mut HashMap<String, Arc<T>>,
    seen_ptrs: &mut HashMap<usize, Arc<T>>,
    current: &Arc<T>,
) -> Arc<T> {
    // Already-shared values from an earlier intern pass reuse the canonical
    // Arc without serializing again. Only canonical pointers are cached:
    // caching a temporary pointer that is about to be freed would let a
    // later allocation at the same address alias an unrelated value.
    let ptr = std::ptr::from_ref::<T>(current) as *const () as usize;
    if let Some(shared) = seen_ptrs.get(&ptr) {
        return Arc::clone(shared);
    }
    let key = serde_json::to_string(current).unwrap_or_default();
    let canonical = match map.get(&key) {
        Some(existing) => Arc::clone(existing),
        None => {
            let inserted = Arc::clone(current);
            map.insert(key, Arc::clone(&inserted));
            inserted
        }
    };
    let canonical_ptr = std::ptr::from_ref::<T>(&canonical) as *const () as usize;
    seen_ptrs.entry(canonical_ptr).or_insert_with(|| Arc::clone(&canonical));
    canonical
}

#[derive(Default)]
struct InternPool {
    settings: HashMap<String, Arc<Value>>,
    settings_ptrs: HashMap<usize, Arc<Value>>,
    capabilities: HashMap<String, Arc<Value>>,
    capabilities_ptrs: HashMap<usize, Arc<Value>>,
    variants: HashMap<String, Arc<[Value]>>,
    variants_ptrs: HashMap<usize, Arc<[Value]>>,
    headers: HashMap<String, Arc<BTreeMap<String, String>>>,
    headers_ptrs: HashMap<usize, Arc<BTreeMap<String, String>>>,
    costs: HashMap<String, Arc<Value>>,
    costs_ptrs: HashMap<usize, Arc<Value>>,
    limits: HashMap<String, Arc<Value>>,
    limits_ptrs: HashMap<usize, Arc<Value>>,
}

impl InternPool {
    /// Share identical catalog JSON across every model seen by this pool.
    /// Streaming parse calls this after each model so unique `Value` trees
    /// are shared immediately and duplicates never raise peak memory.
    fn intern_model(&mut self, model: &mut ModelInfo) {
        model.settings = intern_shared(&mut self.settings, &mut self.settings_ptrs, &model.settings);
        model.capabilities = intern_shared(&mut self.capabilities, &mut self.capabilities_ptrs, &model.capabilities);
        model.variants = intern_shared(&mut self.variants, &mut self.variants_ptrs, &model.variants);
        model.headers = intern_shared(&mut self.headers, &mut self.headers_ptrs, &model.headers);
        if let Some(current) = &model.cost {
            model.cost = Some(intern_shared(&mut self.costs, &mut self.costs_ptrs, current));
        }
        if let Some(current) = &model.limit {
            model.limit = Some(intern_shared(&mut self.limits, &mut self.limits_ptrs, current));
        }
    }
}

async fn fetch_live_catalog() -> anyhow::Result<(Vec<ModelInfo>, VoiceCatalog)> {
    use futures_util::StreamExt as _;

    let response = crate::http_client().get(MODELS_DEV_URL).send().await?.error_for_status()?;
    // Stream the body into a parked parser thread instead of buffering the
    // whole models.dev document (~7 MiB) in memory first. Four chunks in
    // flight is enough to keep the socket busy without retaining the body.
    let (tx, rx) = tokio::sync::mpsc::channel::<std::io::Result<bytes::Bytes>>(4);
    let parse_task = tokio::task::spawn_blocking(move || parse_models_dev_reader(ChannelReader::new(rx)));
    let mut stream = response.bytes_stream();
    let mut stream_error: Option<reqwest::Error> = None;
    while let Some(item) = stream.next().await {
        match item {
            Ok(chunk) => {
                if tx.send(Ok(chunk)).await.is_err() {
                    break;
                }
            }
            Err(error) => {
                stream_error = Some(error);
                break;
            }
        }
    }
    drop(tx);
    let parsed = parse_task
        .await
        .map_err(|error| anyhow::anyhow!("models.dev parser task failed: {error}"))?;
    if let Some(error) = stream_error {
        return Err(error.into());
    }
    let parsed = parsed?;
    Ok((parsed.models, parsed.voices))
}

async fn refresh_with_voices() -> Option<(Vec<ModelInfo>, Option<VoiceCatalog>)> {
    match fetch_live_catalog().await {
        Ok((models, voices)) if !models.is_empty() => Some((models, (!voices.is_empty()).then_some(voices))),
        Ok(_) => {
            tracing::warn!("models.dev refresh returned no usable models; keeping existing catalog");
            None
        }
        Err(err) => {
            tracing::warn!("models.dev refresh failed ({err}); keeping existing catalog");
            None
        }
    }
}

fn refresh_with_existing(existing: &[ModelInfo], refreshed: Option<Vec<ModelInfo>>) -> Vec<ModelInfo> {
    refreshed.filter(|models| !models.is_empty()).unwrap_or_else(|| existing.to_vec())
}

/// Fetch the live catalog from models.dev, filtered to the supported
/// providers. On any failure (request error, error status, malformed JSON,
/// or no supported models) returns `existing` unchanged instead of
/// replacing it with the fallback catalog.
#[allow(dead_code)]
pub async fn refresh(existing: &[ModelInfo]) -> Vec<ModelInfo> {
    refresh_with_existing(existing, refresh_with_voices().await.map(|(models, _)| models))
}

/// Catalog activation mode for `provider_id`, as reported by
/// `ProviderInfo.activation` (upstream `/api/provider`).
///
/// This reflects the provider's static catalog activation mode, not
/// API-key / env presence: `openrouter` is always `"auto"` and
/// `opencode-go` is always `"enabled"`, whether or not a key is
/// configured. Unknown (e.g. config-defined) providers default to
/// `"active"`.
///
/// Intended wiring (in `providers::provider_infos`, not done here):
/// `activation: Some(crate::catalog::activation_for("openrouter").into())`
/// and likewise for `opencode-go`, replacing the hardcoded literals.
#[must_use]
pub fn activation_for(provider_id: &str) -> &'static str {
    match provider_id {
        "openrouter" | "vercel" | "refuseless" => "auto",
        "opencode-go" => "enabled",
        _ => "active",
    }
}

/// Whether `model` is a reasoning model: its capabilities declare
/// `reasoning` (`true`, or an object with `supported: true`), or it
/// carries any effort variants. The variants arm covers fallback /
/// live models whose synthesized capabilities omit `reasoning`
/// (see `fallback_models`) while `variants_for` populated efforts.
#[must_use]
#[allow(dead_code)]
pub fn is_reasoning_model(model: &ModelInfo) -> bool {
    if !model.variants.is_empty() {
        return true;
    }
    match model.capabilities.get("reasoning") {
        Some(Value::Bool(enabled)) => *enabled,
        Some(Value::Object(reasoning)) => reasoning.get("supported").and_then(Value::as_bool).unwrap_or(false),
        _ => false,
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
    fn streaming_parse_matches_value_parse() {
        let payloads = [
            json!({
                "opencode-go": {"models": {
                    "go-full": {
                        "id": "go-full",
                        "name": "Go Full",
                        "family": "go-family",
                        "cost": {"input": 1, "output": 2},
                        "limit": {"context": 128000, "output": 4096},
                        "capabilities": {"tools": true, "temperature": false}
                    },
                    "go-min": {"id": "go-min", "name": "Go Min"}
                }},
                "openrouter": {"models": {
                    "vendor/model-a": {
                        "name": "Model A",
                        "family": "family-a",
                        "cost": {"input": 0.5, "output": 1.5},
                        "limit": {"context": 200000},
                        "tool_call": true,
                        "temperature": true,
                        "attachment": true,
                        "modalities": {"input": ["text", "image"], "output": ["text"]},
                        "unknown_field": {"deep": [1, 2, {"x": true}]}
                    },
                    "vendor/model-b": {"id": "vendor/model-b"}
                }},
                "anthropic": {"models": {"claude-x": {"id": "claude-x", "name": "Claude X"}}}
            }),
            json!({
                "opencode-go": {"models": {
                    "muse-ember-1.1-free": {
                        "id": "muse-ember-1.1-free",
                        "reasoning": true,
                        "reasoning_options": [{"type": "effort", "values": ["minimal", "low", "medium", "high", "xhigh", "max"]}]
                    },
                    "toggle-only": {
                        "id": "toggle-only",
                        "reasoning": true,
                        "reasoning_options": [{"type": "toggle"}]
                    },
                    "explicit": {
                        "id": "explicit",
                        "reasoning": true,
                        "variants": [{"id": "custom", "settings": {"reasoning": {"effort": "high"}}}]
                    }
                }},
                "openrouter": {"models": {
                    "cfg-effort": {"id": "cfg-effort", "reasoning": {"supported": true, "effort": ["low", "high"]}},
                    "no-reasoning-field": {"id": "no-reasoning-field"}
                }}
            }),
            json!({
                "opencode-go": {"models": [
                    {"id": "arr-1", "name": "Array One"},
                    {"name": "No id, no key"}
                ]},
                "openrouter": {"models": "nope"}
            }),
            json!({
                "openrouter": {"models": {"a": null, "b": 42, "real-key": {"id": "", "name": "Real"}}}
            }),
            json!({"opencode-go": {"models": "nope"}}),
            json!({"opencode-go": {}}),
            json!({"opencode-go": {"models": []}}),
            json!({}),
            json!({"opencode-go": null, "openrouter": 42}),
            json!({"unknown": {"models": {"x": {"id": "x"}}}}),
            Value::Null,
            json!([]),
        ];
        for payload in payloads {
            let bytes = serde_json::to_vec(&payload).expect("serialize payload");
            assert_eq!(
                parse_models_dev_bytes(&bytes).expect("streaming parse"),
                parse_models_dev(&payload),
                "streaming/value parse mismatch for {payload}"
            );
        }
    }

    #[test]
    fn streaming_parse_matches_value_parser_for_freeform_and_shares_variants() {
        let payload = json!({
            "opencode-go": {"models": {
                "a": {
                    "id": "a", "name": "A",
                    "tool_call": true, "temperature": false,
                    "attachment": true, "reasoning": true,
                    "freeform": [{"type": "grammar"}],
                    "modalities": {"input": ["text"], "output": ["text"]},
                    "reasoning_options": [{"type": "effort", "values": ["low", "high"]}],
                    "cost": {"input": 1}, "limit": {"context": 10}
                },
                "b": {
                    "id": "b", "name": "B",
                    "tool_call": true, "temperature": false,
                    "attachment": true, "reasoning": true,
                    "freeform": [{"type": "grammar"}],
                    "modalities": {"input": ["text"], "output": ["text"]},
                    "reasoning_options": [{"type": "effort", "values": ["low", "high"]}],
                    "cost": {"input": 1}, "limit": {"context": 20}
                }
            }}
        });
        let bytes = serde_json::to_vec(&payload).expect("serialize payload");
        let models = parse_models_dev_bytes(&bytes).expect("streaming parse");
        assert_eq!(models, parse_models_dev(&payload));
        assert_eq!(models[0].capabilities.get("freeform"), Some(&json!([{"type": "grammar"}])));
        // Identical variant slices and capability trees are shared as soon
        // as each streamed model is interned, before the next model arrives.
        assert!(Arc::ptr_eq(&models[0].variants, &models[1].variants));
        assert!(Arc::ptr_eq(&models[0].capabilities, &models[1].capabilities));
        assert!(Arc::ptr_eq(&models[0].cost.as_ref().unwrap(), &models[1].cost.as_ref().unwrap()));
        assert!(!Arc::ptr_eq(&models[0].limit.as_ref().unwrap(), &models[1].limit.as_ref().unwrap()));
    }

    #[test]
    fn streaming_parse_preserves_value_model_ordering() {
        // Raw document order: openrouter before opencode-go, unsorted model
        // keys. The Value parser emits supported-provider order with sorted
        // map keys; the streaming parser must match.
        let bytes = br#"{
            "openrouter": {"models": {"zzz": {"id": "zzz"}, "aaa": {"id": "aaa"}}},
            "opencode-go": {"models": {"m2": {"id": "m2"}, "m1": {"id": "m1"}}},
            "unknown": {"models": {"x": {"id": "x"}}}
        }"#;
        let models = parse_models_dev_bytes(bytes).expect("streaming parse");
        let ids: Vec<&str> = models.iter().map(|model| model.id.as_str()).collect();
        assert_eq!(ids, ["m1", "m2", "aaa", "zzz"]);
        let value: Value = serde_json::from_slice(bytes).expect("value parse");
        assert_eq!(models, parse_models_dev(&value));
    }

    #[test]
    fn models_body_keeps_sorted_value_key_order() {
        let models = fallback_models();
        let body = models_body(&models, "/tmp/catalog-test");
        let parsed: Value = serde_json::from_str(&body).expect("body parses");
        assert_eq!(parsed["location"]["directory"], "/tmp/catalog-test");
        assert_eq!(parsed["data"].as_array().expect("data array").len(), models.len());
        // Top-level keys and per-model keys are sorted because the body is
        // built through `Value`; this is the historical wire byte order.
        assert!(
            body.starts_with("{\"data\":[{\"capabilities\":"),
            "unexpected body prefix: {}",
            &body[..40.min(body.len())]
        );
        assert_eq!(parsed["data"][0], serde_json::to_value(&models[0]).unwrap());
    }

    #[test]
    fn models_body_sorted_serializer_matches_value_bytes() {
        let mut models = fallback_models();
        let mut full = models[0].clone();
        full.family = Some("fam".into());
        full.package = Some("@pkg/prov".into());
        full.settings = serde_json::json!({"z": 1, "baseURL": "http://x"}).into();
        full.capabilities = serde_json::json!({"tools": true, "input": ["text", "image"]}).into();
        full.cost = Some(std::sync::Arc::new(
            serde_json::json!({"input": 0.5, "output": 1.5, "cache": {"read": 0.1}}),
        ));
        full.limit = Some(std::sync::Arc::new(serde_json::json!({"context": 123_456, "output": 4})));
        full.status = Some("active".into());
        models.push(full);
        let full2 = ModelInfo {
            id: "weird/id\"quote".into(),
            model_id: "weird/id\"quote".into(),
            provider_id: "openrouter".into(),
            model_type: "image".into(),
            family: None,
            name: "Weird \u{2028} name".into(),
            package: None,
            settings: Default::default(),
            headers: std::sync::Arc::new(BTreeMap::from([("X-Title".into(), "opencode".into())])),
            capabilities: Default::default(),
            variants: std::sync::Arc::from([]),
            cost: None,
            limit: None,
            enabled: false,
            status: None,
        };
        models.push(full2);
        for dir in ["/tmp/catalog-test", "/tmp/a\"b\\c"] {
            let expected = serde_json::to_string(&json!({"location": {"directory": dir}, "data": &models})).unwrap();
            let got = models_body(&models, dir);
            assert_eq!(got, expected, "sorted serializer bytes differ for dir {dir}");
        }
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
        assert_eq!(*go_full.settings, json!({"baseURL": GO_BASE_URL}));
        assert!(go_full.headers.is_empty());
        assert_eq!(go_full.cost, Some(json!({"input": 1, "output": 2}).into()));
        assert_eq!(go_full.limit, Some(json!({"context": 128000, "output": 4096}).into()));
        assert_eq!(*go_full.capabilities, json!({"tools": true, "temperature": false}));
        assert!(go_full.enabled);
        assert_eq!(go_full.status.as_deref(), Some("active"));

        // Missing family/cost/limit/capabilities tolerated.
        let go_min = find(&models, "go-min");
        assert_eq!(go_min.family, None);
        assert_eq!(go_min.cost, None);
        assert_eq!(go_min.limit, None);
        assert_eq!(*go_min.capabilities, default_capabilities());
        assert_eq!(*go_min.settings, json!({"baseURL": GO_BASE_URL}));

        // Id falls back to the map key; capabilities synthesized from
        // native models.dev fields.
        let model_a = find(&models, "vendor/model-a");
        assert_eq!(model_a.provider_id, "openrouter");
        assert_eq!(model_a.name, "Model A");
        assert_eq!(model_a.family.as_deref(), Some("family-a"));
        assert_eq!(model_a.package.as_deref(), Some(OPENROUTER_PACKAGE));
        assert_eq!(*model_a.settings, json!({"baseURL": OPENROUTER_BASE_URL}));
        assert_eq!(
            model_a.headers.get("HTTP-Referer").map(String::as_str),
            Some("https://opencode.ai/")
        );
        assert_eq!(model_a.headers.get("X-Title").map(String::as_str), Some("opencode"));
        assert_eq!(model_a.cost, Some(json!({"input": 0.5, "output": 1.5}).into()));
        assert_eq!(model_a.limit, Some(json!({"context": 200000}).into()));
        assert_eq!(
            *model_a.capabilities,
            json!({"tools": true, "temperature": true, "input": ["text", "image"], "output": ["text"]})
        );

        // Name falls back to id when absent.
        let model_b = find(&models, "vendor/model-b");
        assert_eq!(model_b.name, "vendor/model-b");
        assert_eq!(model_b.family, None);
        assert_eq!(model_b.cost, None);
        assert_eq!(model_b.limit, None);
        assert_eq!(*model_b.capabilities, default_capabilities());
    }

    #[test]
    fn parse_models_dev_populates_variants_from_reasoning_options() {
        // Live models.dev shapes (2026-12 capture): muse/deepseek effort
        // values, empty options on a reasoning model, toggle-only control.
        let v = json!({
            "opencode-go": {"models": {
                "muse-ember-1.1-free": {
                    "id": "muse-ember-1.1-free", "reasoning": true,
                    "reasoning_options": [{"type": "effort", "values": ["minimal", "low", "medium", "high", "xhigh", "max"]}]
                },
                "deepseek-v4.1-flash": {
                    "id": "deepseek-v4.1-flash", "reasoning": true,
                    "reasoning_options": [{"type": "effort", "values": ["low", "high", "max"]}]
                },
                "explicit": {
                    "id": "explicit", "reasoning": true,
                    "reasoning_options": [{"type": "effort", "values": ["low"]}],
                    "variants": [{"id": "custom", "settings": {"reasoning": {"effort": "high"}}}]
                },
                "empty-options": {"id": "empty-options", "reasoning": true, "reasoning_options": []},
                "toggle-only": {
                    "id": "toggle-only", "reasoning": true,
                    "reasoning_options": [{"type": "toggle"}, {"type": "budget_tokens", "max": 262144}]
                },
                "plain": {"id": "plain", "reasoning": false}
            }},
            "openrouter": {"models": {
                "meta/muse-ember-1.1:free": {
                    "id": "meta/muse-ember-1.1:free", "reasoning": true,
                    "reasoning_options": [{"type": "effort", "values": ["minimal", "low", "medium", "high", "xhigh", "max"]}]
                },
                "cfg-effort": {"id": "cfg-effort", "reasoning": {"supported": true, "effort": ["low", "high"]}},
                "no-reasoning-field": {"id": "no-reasoning-field"}
            }}
        });
        let models = parse_models_dev(&v);
        let ids = |id: &str| {
            find(&models, id)
                .variants
                .iter()
                .map(|v| v["id"].as_str().unwrap_or_default().to_owned())
                .collect::<Vec<_>>()
        };

        // Explicit effort values keep declared order and upstream shape.
        let muse = find(&models, "muse-ember-1.1-free");
        assert_eq!(muse.variants, effort_variants(MUSE_EFFORTS));
        assert_eq!(
            muse.variants[0],
            json!({"id": "minimal", "settings": {"reasoning": {"effort": "minimal"}}})
        );
        assert_eq!(muse.variants[5]["settings"]["reasoning"]["effort"], "max");
        assert_eq!(ids("deepseek-v4.1-flash"), ["low", "high", "max"]);
        assert_eq!(find(&models, "deepseek-v4.1-flash").variants, effort_variants(DEEPSEEK_EFFORTS));
        assert_eq!(
            ids("meta/muse-ember-1.1:free"),
            ["minimal", "low", "medium", "high", "xhigh", "max"]
        );

        // Explicit variants array wins over reasoning_options.
        assert_eq!(
            find(&models, "explicit").variants,
            Arc::from([json!({"id": "custom", "settings": {"reasoning": {"effort": "high"}}})])
        );

        // No explicit efforts: default set for reasoning models, but not
        // invented for toggle/budget-only controls or non-reasoning models.
        assert_eq!(find(&models, "empty-options").variants, effort_variants(DEFAULT_REASONING_EFFORTS));
        assert!(find(&models, "toggle-only").variants.is_empty());
        assert!(find(&models, "plain").variants.is_empty());
        assert!(find(&models, "no-reasoning-field").variants.is_empty());

        // Config-shaped reasoning object contributes its effort array.
        assert_eq!(ids("cfg-effort"), ["low", "high"]);
    }

    #[test]
    fn fallback_models_carry_reasoning_variants() {
        let models = fallback_models();
        assert_eq!(find(&models, "muse-ember-1.1-free").variants, effort_variants(MUSE_EFFORTS));
        assert_eq!(find(&models, "deepseek-v4.1-flash").variants, effort_variants(DEEPSEEK_EFFORTS));
        assert_eq!(find(&models, "meta/muse-ember-1.1:free").variants, effort_variants(MUSE_EFFORTS));
    }

    #[test]
    fn fallback_models_include_vercel_token_pass_and_refuseless() {
        let models = fallback_models();
        let priced = find(&models, "zai/glm-5.3");
        assert_eq!(
            priced.cost,
            Some(json!({"input": 1.4, "output": 4.4, "cache": {"read": 0, "write": 0}}).into())
        );
        for id in [
            "zai/glm-5.3",
            "zai/glm-5.3-flash",
            "zai/glm-5.4",
            "moonshotai/kimi-k3",
            "moonshotai/kimi-k3.1-pro",
            "deepseek/deepseek-v4.1-flash",
            "deepseek/deepseek-v4.1-flash-1017",
            "deepseek/deepseek-v4.1-flash-1214",
            "amazon/ergo-1.0",
        ] {
            let model = find(&models, id);
            assert_eq!(model.provider_id, "vercel", "vercel model {id}");
            assert_eq!(model.package.as_deref(), Some(VERCEL_PACKAGE));
            assert_eq!(model.settings["baseURL"], json!(VERCEL_BASE_URL));
        }
        for id in [
            "glm-5.3-abliterated",
            "glm-5.3-flash-abliterated",
            "deepseek-v4.1-flash-fast",
            "minimax-m3.1-flash",
            "deepseek-v4.1-flash-abliterated",
        ] {
            let model = find(&models, id);
            assert_eq!(model.provider_id, "refuseless", "refuseless model {id}");
            assert_eq!(model.package.as_deref(), Some(REFUSELESS_PACKAGE));
            assert_eq!(model.settings["baseURL"], json!(REFUSELESS_BASE_URL));
            assert_eq!(model.settings["provider"], json!("refuseless"));
            assert_eq!(model.settings["compatibility"]["reasoningField"], json!("reasoning_content"));
            assert_eq!(model.settings["compatibility"]["maxTokensField"], json!("max_tokens"));
        }
    }

    #[test]
    fn live_parse_includes_vercel_and_refuseless_route_compatibility() {
        let payload = json!({
            "vercel": {"models": {
                "zai/glm-5.3": {
                    "id": "zai/glm-5.3",
                    "name": "GLM 5.3",
                    "type": "chat",
                    "api": {
                        "chat-completions": {
                            "base_url": "https://ai-gateway.vercel.sh/v1",
                            "compatibility": {"reasoning_field": "reasoning"}
                        }
                    },
                    "recommended_api": "chat-completions"
                }
            }},
            "refuseless": {"models": {
                "glm-5.3-abliterated": {
                    "id": "glm-5.3-abliterated",
                    "name": "GLM 5.3 Abliterated",
                    "type": "chat",
                    "api": {
                        "chat-completions": {
                            "base_url": "https://api.refuseless.com/v1",
                            "compatibility": {
                                "reasoning_field": "reasoning_content",
                                "max_tokens_field": "max_tokens"
                            }
                        }
                    },
                    "recommended_api": "chat-completions"
                }
            }}
        });
        let models = parse_models_dev(&payload);
        let vercel = find(&models, "zai/glm-5.3");
        assert_eq!(vercel.provider_id, "vercel");
        assert_eq!(vercel.package.as_deref(), Some(VERCEL_PACKAGE));
        assert_eq!(vercel.settings["baseURL"], json!(VERCEL_BASE_URL));
        assert_eq!(vercel.settings["compatibility"]["reasoningField"], json!("reasoning"));
        let refuseless = find(&models, "glm-5.3-abliterated");
        assert_eq!(refuseless.provider_id, "refuseless");
        assert_eq!(refuseless.package.as_deref(), Some(REFUSELESS_PACKAGE));
        assert_eq!(refuseless.settings["baseURL"], json!(REFUSELESS_BASE_URL));
        assert_eq!(refuseless.settings["provider"], json!("refuseless"));
        assert_eq!(
            refuseless.settings["compatibility"],
            json!({
                "reasoningField": "reasoning_content",
                "maxTokensField": "max_tokens"
            })
        );
        let body = serde_json::to_vec(&payload).expect("serialize");
        assert_eq!(parse_models_dev_bytes(&body).expect("streaming parse"), models);
    }

    #[test]
    fn effort_variants_interned_synthesis_is_byte_stable() {
        // Synthesis-side dedup: repeated builds of the same efforts
        // serialize byte-identically and match the canonical shape.
        let first = effort_variants(&["high", "low"]);
        let second = effort_variants(&["high", "low"]);
        assert_eq!(first, second);
        assert_eq!(
            serde_json::to_string(&first).expect("serialize variants"),
            r#"[{"id":"high","settings":{"reasoning":{"effort":"high"}}},{"id":"low","settings":{"reasoning":{"effort":"low"}}}]"#
        );
        assert_eq!(
            effort_variants(&["high"])[0],
            json!({"id": "high", "settings": {"reasoning": {"effort": "high"}}})
        );
        assert!(effort_variants(&[]).is_empty());
    }

    #[test]
    fn intern_models_shares_identical_fields_and_preserves_wire() {
        let mut models = parse_models_dev(&json!({
            "opencode-go": {"models": {
                "a": {"id": "a", "cost": {"input": 1}, "limit": {"context": 10}},
                "b": {"id": "b", "cost": {"input": 1}, "limit": {"context": 20}}
            }},
            "openrouter": {"models": {"c": {"id": "c", "cost": {"input": 2}}}}
        }));
        assert_eq!(models.len(), 3);
        // Same settings/capabilities (both go models share synthesized
        // defaults), same go headers (empty), same cost for a/b.
        assert!(Arc::ptr_eq(&models[0].settings, &models[1].settings));
        assert!(Arc::ptr_eq(&models[0].capabilities, &models[1].capabilities));
        assert!(Arc::ptr_eq(&models[0].headers, &models[1].headers));
        assert!(Arc::ptr_eq(&models[0].variants, &models[1].variants));
        let cost_a = models[0].cost.clone().expect("cost a");
        let cost_b = models[1].cost.clone().expect("cost b");
        assert!(Arc::ptr_eq(&cost_a, &cost_b));
        // Distinct values stay distinct; serialization is unchanged.
        let before = serde_json::to_string(&models).expect("serialize");
        intern_models(&mut models);
        assert_eq!(serde_json::to_string(&models).expect("serialize"), before);
        assert!(Arc::ptr_eq(&models[0].settings, &models[1].settings));
        assert!(!Arc::ptr_eq(&models[0].cost.as_ref().unwrap(), &models[2].cost.as_ref().unwrap()));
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

    #[test]
    fn config_models_parses_provider_model_keys() {
        // Shape from upstream model.test.ts / provider.test.ts opencode.json.
        let cfg = json!({
            "providers": {
                "custom": {
                    "name": "Configured Custom Provider",
                    "package": "aisdk:@ai-sdk/openai-compatible",
                    "settings": {"apiKey": "secret"},
                    "models": {
                        "chat": {},
                        "pic": {"type": "image", "name": "Picture", "family": "pic-family"}
                    }
                }
            }
        });
        let models = config_models(&cfg);
        assert_eq!(models.len(), 2);

        let chat = find(&models, "chat");
        assert_eq!(chat.provider_id, "custom");
        assert_eq!(chat.model_id, "chat");
        assert_eq!(chat.model_type, "chat");
        assert_eq!(chat.name, "chat");
        assert_eq!(chat.package.as_deref(), Some("@opencode/ai/providers/openai-compatible"));
        assert_eq!(*chat.settings, json!({"apiKey": "secret", "provider": "custom"}));
        assert!(chat.enabled);
        assert_eq!(chat.status.as_deref(), Some("active"));

        let pic = find(&models, "pic");
        assert_eq!(pic.model_type, "image");
        assert_eq!(pic.name, "Picture");
        assert_eq!(pic.family.as_deref(), Some("pic-family"));
    }

    #[test]
    fn config_models_tolerates_missing_and_malformed() {
        assert!(config_models(&Value::Null).is_empty());
        assert!(config_models(&json!({})).is_empty());
        assert!(config_models(&json!({"providers": []})).is_empty());
        assert!(config_models(&json!({"providers": {"custom": {"models": "nope"}}})).is_empty());
        let cfg = json!({
            "providers": {
                "": {"models": {"chat": {}}},
                "bad": "nope",
                "ok": {"models": {"skip": null, "real": {"id": "renamed"}}}
            }
        });
        let models = config_models(&cfg);
        assert_eq!(models.len(), 1);
        assert_eq!(models[0].provider_id, "ok");
        assert_eq!(models[0].id, "renamed");
    }

    #[test]
    fn merge_models_upserts_in_place_and_appends_new() {
        let base = fallback_models();
        let base_len = base.len();
        let mut replacement = base[0].clone();
        replacement.name = "Renamed".into();
        let mut extra_model = replacement.clone();
        extra_model.id = "chat".into();
        extra_model.model_id = "chat".into();
        extra_model.provider_id = "custom".into();
        let merged = merge_models(base, vec![replacement, extra_model]);
        assert_eq!(merged.len(), base_len + 1);
        assert_eq!(merged[0].name, "Renamed");
        assert_eq!(merged[base_len].provider_id, "custom");
        assert_eq!(merged[base_len].id, "chat");
    }

    #[test]
    fn activation_for_maps_catalog_modes_not_key_presence() {
        assert_eq!(activation_for("openrouter"), "auto");
        assert_eq!(activation_for("vercel"), "auto");
        assert_eq!(activation_for("refuseless"), "auto");
        assert_eq!(activation_for("opencode-go"), "enabled");
        assert_eq!(activation_for("anthropic"), "active");
        assert_eq!(activation_for("custom"), "active");
        assert_eq!(activation_for(""), "active");
        // Exact ids only; no case folding.
        assert_eq!(activation_for("OpenRouter"), "active");
    }

    #[test]
    fn is_reasoning_model_capabilities_or_variants() {
        let mut model = fallback_models()[0].clone();
        // Fallback caps carry no `reasoning`, but effort variants do.
        assert!(!model.variants.is_empty());
        assert!(is_reasoning_model(&model));

        // No variants + no reasoning capability: not reasoning.
        model.variants = Arc::from([]);
        assert!(!is_reasoning_model(&model));

        // Explicit `reasoning: true` suffices with no variants.
        model.capabilities = json!({"reasoning": true}).into();
        assert!(is_reasoning_model(&model));

        // Object form with `supported: true` counts too.
        model.capabilities = json!({"reasoning": {"supported": true}}).into();
        assert!(is_reasoning_model(&model));

        // `false` / `supported: false` do not, absent variants.
        model.capabilities = json!({"reasoning": false}).into();
        assert!(!is_reasoning_model(&model));
        model.capabilities = json!({"reasoning": {"supported": false}}).into();
        assert!(!is_reasoning_model(&model));
        model.capabilities = json!(null).into();
        assert!(!is_reasoning_model(&model));

        // Non-empty variants win even over `reasoning: false`.
        model.capabilities = json!({"reasoning": false}).into();
        model.variants = effort_variants(&["high"]);
        assert!(is_reasoning_model(&model));
    }
}

/// Normal interval between catalog refreshes after a success (and the
/// re-check interval while policy deny-all is in effect).
const REFRESH_NORMAL_INTERVAL_SECS: u64 = 15 * 60;
/// Base of the exponential failure backoff: the first failure waits this long.
const REFRESH_FAILURE_BASE_SECS: u64 = 15;
/// Ceiling for the exponential failure backoff.
const REFRESH_FAILURE_CAP_SECS: u64 = 60 * 60;
const REFRESH_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(10);

/// Delay before the next catalog refresh attempt.
///
/// `attempt` is the consecutive-failure count, with `0` meaning the
/// last refresh succeeded (or none has failed yet):
///
/// - `attempt == 0`: the normal interval, 15 minutes, regardless of
///   `base_secs` — the success path. Callers reset their failure
///   count to `0` after a successful refresh and sleep this long.
/// - `attempt >= 1`: failure number `attempt`, delayed by
///   `base_secs * 2^(attempt - 1)` seconds, capped at 1 hour. With
///   the production base of 15s that is 15s, 30s, 60s, 120s, …,
///   saturating at 1h.
///
/// The arithmetic saturates, so arbitrarily large attempts (including
/// `u32::MAX`) cannot overflow; a `base_secs` of `0` yields a zero
/// failure delay.
#[must_use]
pub fn next_refresh_delay(attempt: u32, base_secs: u64) -> std::time::Duration {
    if attempt == 0 {
        return std::time::Duration::from_secs(REFRESH_NORMAL_INTERVAL_SECS);
    }
    let factor = 1_u64.checked_shl(attempt - 1).unwrap_or(u64::MAX);
    let scaled = base_secs.saturating_mul(factor);
    std::time::Duration::from_secs(scaled.min(REFRESH_FAILURE_CAP_SECS))
}

/// Serializes one model with keys in the historical sorted order produced by
/// converting `ModelInfo` to `serde_json::Value` (BTreeMap maps), without
/// building the full intermediate `Value` tree.
struct SortedModel<'a>(&'a ModelInfo);

impl Serialize for SortedModel<'_> {
    fn serialize<S>(&self, serializer: S) -> Result<S::Ok, S::Error>
    where
        S: Serializer,
    {
        let m = self.0;
        let mut map = serializer.serialize_map(None)?;
        map.serialize_entry("capabilities", &m.capabilities)?;
        if let Some(cost) = &m.cost {
            map.serialize_entry("cost", cost)?;
        }
        map.serialize_entry("enabled", &m.enabled)?;
        if let Some(family) = &m.family {
            map.serialize_entry("family", family)?;
        }
        map.serialize_entry("headers", &m.headers)?;
        map.serialize_entry("id", &m.id)?;
        if let Some(limit) = &m.limit {
            map.serialize_entry("limit", limit)?;
        }
        map.serialize_entry("modelID", &m.model_id)?;
        map.serialize_entry("name", &m.name)?;
        if let Some(package) = &m.package {
            map.serialize_entry("package", package)?;
        }
        map.serialize_entry("providerID", &m.provider_id)?;
        map.serialize_entry("settings", &m.settings)?;
        if let Some(status) = &m.status {
            map.serialize_entry("status", status)?;
        }
        map.serialize_entry("type", &m.model_type)?;
        map.serialize_entry("variants", &m.variants)?;
        map.end()
    }
}

struct SortedModels<'a>(&'a [ModelInfo]);

impl Serialize for SortedModels<'_> {
    fn serialize<S>(&self, serializer: S) -> Result<S::Ok, S::Error>
    where
        S: Serializer,
    {
        let mut seq = serializer.serialize_seq(Some(self.0.len()))?;
        for model in self.0 {
            seq.serialize_element(&SortedModel(model))?;
        }
        seq.end()
    }
}

struct SortedLocation<'a>(&'a str);

impl Serialize for SortedLocation<'_> {
    fn serialize<S>(&self, serializer: S) -> Result<S::Ok, S::Error>
    where
        S: Serializer,
    {
        let mut map = serializer.serialize_map(Some(1))?;
        map.serialize_entry("directory", self.0)?;
        map.end()
    }
}

struct ModelsBody<'a> {
    models: &'a [ModelInfo],
    location_dir: &'a str,
}

impl Serialize for ModelsBody<'_> {
    fn serialize<S>(&self, serializer: S) -> Result<S::Ok, S::Error>
    where
        S: Serializer,
    {
        let mut map = serializer.serialize_map(Some(2))?;
        map.serialize_entry("data", &SortedModels(self.models))?;
        map.serialize_entry("location", &SortedLocation(self.location_dir))?;
        map.end()
    }
}

/// Pre-serialized `/api/model` response body:
/// `{"data":[…],"location":{"directory":…}}`.
///
/// Keys are emitted in the historical sorted order (`Value` BTreeMap maps)
/// via borrowed serializers, avoiding a full `Value` tree per build.
pub(crate) fn models_body(models: &[ModelInfo], location_dir: &str) -> String {
    serde_json::to_string(&ModelsBody { models, location_dir }).unwrap_or_default()
}

/// Pre-serialized `/api/model` fast-path response: body plus its weak ETag.
/// Built once per catalog refresh so default requests avoid re-hashing the
/// full model list in the HTTP middleware.
#[derive(Debug, Clone)]
pub struct ModelsCache {
    pub body: bytes::Bytes,
    pub etag: String,
}

impl ModelsCache {
    pub fn new(body: bytes::Bytes) -> Self {
        let etag = crate::http_cache::weak_etag(&body);
        Self { body, etag }
    }

    pub fn from_string(body: String) -> Self {
        Self::new(bytes::Bytes::from(body))
    }

    pub fn empty() -> Self {
        Self::new(bytes::Bytes::new())
    }
}

/// Refresh the live catalog forever, sleeping between attempts.
///
/// Loops the one-shot spawn previously inlined in `main`: snapshot
/// the registry, fetch models.dev under a 10s timeout, and on a
/// non-empty result merge config models over the live ones,
/// `replace_models`, and rebuild the pre-serialized `/api/model`
/// cache body in `cache`. `directory` is the config directory
/// (`config::load`); `location_dir` is written as the cache body's
/// `location.directory` (callers pass the same value for both).
///
/// A `provider.use` / `deny` / `*` policy rule skips the fetch for
/// that iteration and re-checks after the normal interval, so a
/// later config edit can re-enable refresh. Timeouts and empty
/// results keep the existing registry/cache untouched and back off
/// exponentially (see `next_refresh_delay`); success resets the
/// failure count. Fetch errors and unusable/empty catalogs return
/// `None` so the existing registry/cache stay untouched.
///
/// Never returns; spawn it (e.g. with `tokio::spawn`, owning the
/// registry/cache borrows' sources in the spawned task).
pub async fn refresh_loop(
    registry: &crate::providers::Registry,
    cache: &std::sync::RwLock<ModelsCache>,
    directory: String,
    location_dir: String,
) {
    let mut consecutive_failures: u32 = 0;
    loop {
        let denied_all = crate::config::load(&directory)
            .raw
            .get("policies")
            .and_then(|v| v.as_array())
            .map(|rules| {
                rules.iter().any(|r| {
                    r.get("action").and_then(|v| v.as_str()) == Some("provider.use")
                        && r.get("effect").and_then(|v| v.as_str()) == Some("deny")
                        && r.get("resource").and_then(|v| v.as_str()) == Some("*")
                })
            })
            .unwrap_or(false);
        if denied_all {
            tokio::time::sleep(next_refresh_delay(0, REFRESH_FAILURE_BASE_SECS)).await;
            continue;
        }
        match tokio::time::timeout(REFRESH_TIMEOUT, refresh_with_voices()).await {
            Ok(Some((models, voices))) => {
                consecutive_failures = 0;
                let cfg = crate::config::load(&directory).raw;
                let extra = config_models(&cfg);
                let merged = merge_models(models, extra);
                registry.replace_models(merged);
                // Config providers may also advertise a `GET /models` list;
                // merge it before caching so `/api/model` includes it.
                let discovered = crate::providers::config_provider::refresh_config_models(registry, &cfg).await;
                if !discovered.is_empty() {
                    tracing::debug!(models = discovered.len(), "refreshed config provider models");
                }
                // Serialize the disk cache and `/api/model` body from one
                // read guard: no second full catalog clone per refresh.
                // The `json!` wrapper keeps the exact wire bytes (its object
                // keys, including each `ModelInfo`, serialize sorted).
                let (cache_contents, body) = match registry.models.read() {
                    Ok(g) => (serde_json::to_string(&*g).unwrap_or_default(), models_body(&g, &location_dir)),
                    Err(_) => (String::new(), String::new()),
                };
                if !cache_contents.is_empty() {
                    write_cached_contents(&cache_path(), &cache_contents);
                }
                if !body.is_empty() {
                    if let Ok(mut g) = cache.write() {
                        *g = ModelsCache::from_string(body);
                    }
                }
                if let Some(voices) = voices {
                    replace_voices(voices.clone());
                    save_cached_voices(&voices);
                }
            }
            Ok(None) => {
                consecutive_failures = consecutive_failures.saturating_add(1);
                tracing::warn!("catalog refresh returned no usable models; keeping existing catalog");
            }
            Err(_) => {
                consecutive_failures = consecutive_failures.saturating_add(1);
                tracing::warn!("catalog refresh timed out; keeping existing catalog");
            }
        }
        tokio::time::sleep(next_refresh_delay(consecutive_failures, REFRESH_FAILURE_BASE_SECS)).await;
    }
}

#[cfg(test)]
mod refresh_existing_tests {
    use super::*;

    #[test]
    fn refresh_failure_or_empty_keeps_existing_catalog() {
        let existing = fallback_models();
        assert_eq!(refresh_with_existing(&existing, None).len(), existing.len());
        assert_eq!(refresh_with_existing(&existing, Some(Vec::new())).len(), existing.len());
        let one = vec![existing[0].clone()];
        let replacement = refresh_with_existing(&existing, Some(one.clone()));
        assert_eq!(replacement.len(), 1);
        assert_eq!(replacement[0].id, one[0].id);
    }
}

#[cfg(test)]
mod refresh_delay_tests {
    use super::*;
    use std::time::Duration;

    #[test]
    fn success_attempt_zero_is_normal_interval() {
        assert_eq!(next_refresh_delay(0, 15), Duration::from_secs(15 * 60));
        // `base_secs` is the failure base only; ignored on success.
        assert_eq!(next_refresh_delay(0, 900), Duration::from_secs(900));
    }

    #[test]
    fn failure_attempts_double_from_base() {
        assert_eq!(next_refresh_delay(1, 15), Duration::from_secs(15));
        assert_eq!(next_refresh_delay(2, 15), Duration::from_secs(30));
        assert_eq!(next_refresh_delay(3, 15), Duration::from_secs(60));
        assert_eq!(next_refresh_delay(4, 15), Duration::from_secs(120));
        assert_eq!(next_refresh_delay(1, 10), Duration::from_secs(10));
        assert_eq!(next_refresh_delay(3, 10), Duration::from_secs(40));
    }

    #[test]
    fn failure_delay_caps_at_one_hour_without_overflow() {
        // 15 * 2^7 = 1920 < cap; 15 * 2^8 = 3840 > cap.
        assert_eq!(next_refresh_delay(8, 15), Duration::from_secs(1920));
        assert_eq!(next_refresh_delay(9, 15), Duration::from_secs(3600));
        assert_eq!(next_refresh_delay(100, 15), Duration::from_secs(3600));
        assert_eq!(next_refresh_delay(u32::MAX, 15), Duration::from_secs(3600));
        // The cap applies even when the base alone exceeds it.
        assert_eq!(next_refresh_delay(1, 7200), Duration::from_secs(3600));
    }

    #[test]
    fn zero_base_stays_zero_on_failure() {
        assert_eq!(next_refresh_delay(1, 0), Duration::from_secs(0));
        assert_eq!(next_refresh_delay(5, 0), Duration::from_secs(0));
    }
}

/// Cache directory: `$XDG_CACHE_HOME` when set and non-empty, else
/// `~/.cache`, else `.cache` (mirrors `config::config_home`).
fn cache_home() -> std::path::PathBuf {
    if let Some(xdg) = std::env::var_os("XDG_CACHE_HOME") {
        if !xdg.is_empty() {
            return std::path::PathBuf::from(xdg);
        }
    }
    if let Some(home) = std::env::var_os("HOME") {
        if !home.is_empty() {
            return std::path::PathBuf::from(home).join(".cache");
        }
    }
    std::path::PathBuf::from(".cache")
}

/// Disk cache path for the catalog: `$XDG_CACHE_HOME/opencode-rust/models.json`,
/// or `~/.cache/opencode-rust/models.json` when `XDG_CACHE_HOME` is unset
/// or empty.
#[must_use]
pub fn cache_path() -> std::path::PathBuf {
    cache_home().join("opencode-rust").join("models.json")
}

/// Disk cache path for the dynamic voice catalog:
/// `$XDG_CACHE_HOME/opencode-rust/voices.json` (like [`cache_path`]).
#[must_use]
pub fn voices_cache_path() -> std::path::PathBuf {
    cache_home().join("opencode-rust").join("voices.json")
}

/// Whether `provider_id` is one of the supported catalog providers.
fn is_supported_provider(provider_id: &str) -> bool {
    supported_providers().iter().any(|provider| provider.provider_id == provider_id)
}

/// Load cached models from `path` (see [`load_cached_from`]).
#[must_use]
pub fn load_cached_models() -> Vec<ModelInfo> {
    load_cached_from(&cache_path())
}

/// Load models from the disk cache at `path`.
///
/// The cache stores our own serialized `Vec<ModelInfo>` as a JSON array
/// (not the `parse_models_dev` shape). A missing/unreadable file or
/// malformed JSON yields an empty vec. Entries whose `provider_id` is not
/// one of the supported catalog providers are dropped.
#[must_use]
pub fn load_cached_from(path: &std::path::Path) -> Vec<ModelInfo> {
    let Ok(contents) = std::fs::read_to_string(path) else {
        return Vec::new();
    };
    let Ok(models) = serde_json::from_str::<Vec<ModelInfo>>(&contents) else {
        return Vec::new();
    };
    let mut models: Vec<ModelInfo> = models
        .into_iter()
        .filter(|model| is_supported_provider(&model.provider_id))
        .collect();
    intern_models(&mut models);
    models
}

/// Save `models` to the disk cache at [`cache_path`] (see [`save_cached_to`]).
///
/// Refresh writes through [`write_cached_contents`] from a live registry
/// guard instead; this remains the cache API for callers holding a slice.
#[allow(dead_code)]
pub fn save_cached_models(models: &[ModelInfo]) {
    save_cached_to(&cache_path(), models);
}

static CACHE_TMP_COUNTER: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

/// Save `models` to the disk cache at `path`, best-effort: serialization
/// is our own `Vec<ModelInfo>` JSON array. Parent directories are
/// created, then the payload is written to a temp file in the same
/// directory and renamed over `path`, so a failed or interrupted save
/// never truncates an existing cache. Any error (unwritable directory,
/// rename failure, …) is swallowed and the temp file removed — caching
/// must never break catalog refresh.
#[allow(dead_code)]
pub fn save_cached_to(path: &std::path::Path, models: &[ModelInfo]) {
    let Ok(contents) = serde_json::to_string(models) else {
        return;
    };
    write_cached_contents(path, &contents);
}

/// Load the persisted voice catalog from `voices_cache_path`.
/// Missing, malformed, or empty files yield an empty map (the bundled
/// snapshot remains in effect); entries for non-voice providers are dropped.
#[must_use]
pub fn load_cached_voices() -> VoiceCatalog {
    load_cached_voices_from(&voices_cache_path())
}

/// Load a persisted voice catalog from `path` (see [`load_cached_voices`]).
#[must_use]
pub fn load_cached_voices_from(path: &std::path::Path) -> VoiceCatalog {
    let Ok(contents) = std::fs::read_to_string(path) else {
        return VoiceCatalog::new();
    };
    let Ok(mut voices) = serde_json::from_str::<VoiceCatalog>(&contents) else {
        return VoiceCatalog::new();
    };
    for list in voices.values_mut() {
        list.retain(|voice| !voice.id.is_empty() && !voice.name.is_empty() && !voice.api.is_empty());
    }
    voices.retain(|provider_id, list| is_voice_provider(provider_id) && !list.is_empty());
    voices
}

/// Persist `voices` to `voices_cache_path`, best-effort and atomic.
pub fn save_cached_voices(voices: &VoiceCatalog) {
    save_cached_voices_to(&voices_cache_path(), voices);
}

/// Persist `voices` to `path`, best-effort and atomic like
/// [`save_cached_to`].
#[allow(dead_code)]
pub fn save_cached_voices_to(path: &std::path::Path, voices: &VoiceCatalog) {
    let Ok(contents) = serde_json::to_string(voices) else {
        return;
    };
    write_cached_voices_contents(path, &contents);
}

fn write_cached_voices_contents(path: &std::path::Path, contents: &str) {
    let parent = path.parent().filter(|p| !p.as_os_str().is_empty());
    if let Some(parent) = parent
        && std::fs::create_dir_all(parent).is_err()
    {
        return;
    }
    let dir = parent.unwrap_or_else(|| std::path::Path::new("."));
    let n = CACHE_TMP_COUNTER.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let tmp = dir.join(format!(".voices.json.tmp-{}-{n}", std::process::id()));
    if std::fs::write(&tmp, contents).is_err() {
        let _ = std::fs::remove_file(&tmp);
        return;
    }
    if std::fs::rename(&tmp, path).is_err() {
        let _ = std::fs::remove_file(&tmp);
    }
}

/// Write already-serialized cache `contents` to `path`, best-effort and
/// atomically (temp file in the same directory, then rename). See
/// [`save_cached_to`].
fn write_cached_contents(path: &std::path::Path, contents: &str) {
    let parent = path.parent().filter(|p| !p.as_os_str().is_empty());
    if let Some(parent) = parent {
        if std::fs::create_dir_all(parent).is_err() {
            return;
        }
    }
    let dir = parent.unwrap_or_else(|| std::path::Path::new("."));
    let n = CACHE_TMP_COUNTER.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let tmp = dir.join(format!(".models.json.tmp-{}-{n}", std::process::id()));
    if std::fs::write(&tmp, contents).is_err() {
        let _ = std::fs::remove_file(&tmp);
        return;
    }
    if std::fs::rename(&tmp, path).is_err() {
        let _ = std::fs::remove_file(&tmp);
    }
}

#[cfg(test)]
mod cache_tests {
    use super::*;
    use std::path::{Path, PathBuf};
    use std::sync::atomic::{AtomicU64, Ordering};

    static COUNTER: AtomicU64 = AtomicU64::new(0);

    fn temp_root(name: &str) -> PathBuf {
        let n = COUNTER.fetch_add(1, Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!("opencode-rust-catalog-cache-test-{}-{name}-{n}", std::process::id()));
        std::fs::create_dir_all(&dir).expect("create temp dir");
        dir
    }

    fn cleanup(dir: &Path) {
        let _ = std::fs::remove_dir_all(dir);
    }

    fn tmp_leftovers(dir: &Path) -> Vec<String> {
        std::fs::read_dir(dir)
            .expect("read temp dir")
            .filter_map(Result::ok)
            .map(|entry| entry.file_name().to_string_lossy().into_owned())
            .filter(|name| name.contains(".tmp"))
            .collect()
    }

    #[test]
    fn cache_path_ends_with_opencode_rust_models_json() {
        let path = cache_path();
        assert!(
            path.ends_with("opencode-rust/models.json"),
            "unexpected cache path: {}",
            path.display()
        );
        assert_eq!(path.file_name().and_then(|n| n.to_str()), Some("models.json"));
    }

    #[test]
    fn cache_roundtrip_preserves_supported_models() {
        let dir = temp_root("roundtrip");
        // Nested parents do not exist yet: save must create them.
        let path = dir.join("opencode-rust").join("models.json");
        let models = fallback_models();

        save_cached_to(&path, &models);
        let loaded = load_cached_from(&path);

        assert_eq!(loaded.len(), models.len());
        for (got, want) in loaded.iter().zip(&models) {
            assert_eq!(got.id, want.id);
            assert_eq!(got.model_id, want.model_id);
            assert_eq!(got.provider_id, want.provider_id);
            assert_eq!(got.name, want.name);
            assert_eq!(got.variants, want.variants);
        }
        assert!(tmp_leftovers(path.parent().expect("cache parent")).is_empty());
        cleanup(&dir);
    }

    #[test]
    fn cache_save_overwrites_previous_contents() {
        let dir = temp_root("overwrite");
        let path = dir.join("models.json");
        let models = fallback_models();

        save_cached_to(&path, &models[..1]);
        assert_eq!(load_cached_from(&path).len(), 1);

        save_cached_to(&path, &models);
        let loaded = load_cached_from(&path);
        assert_eq!(loaded.len(), models.len());
        assert_eq!(loaded[0].id, models[0].id);
        assert!(tmp_leftovers(&dir).is_empty());
        cleanup(&dir);
    }

    #[test]
    fn load_cached_from_missing_or_malformed_is_empty() {
        let dir = temp_root("malformed");
        assert!(load_cached_from(&dir.join("missing.json")).is_empty());

        let path = dir.join("models.json");
        for contents in ["not json", "{}", "42", "\"models\""] {
            std::fs::write(&path, contents).expect("write malformed cache");
            assert!(load_cached_from(&path).is_empty(), "expected empty for {contents:?}");
        }
        std::fs::write(&path, "[]").expect("write empty cache");
        assert!(load_cached_from(&path).is_empty());
        cleanup(&dir);
    }

    #[test]
    fn load_cached_from_drops_unsupported_providers() {
        let dir = temp_root("filter");
        let path = dir.join("models.json");
        let models = fallback_models();
        let mut unsupported = models[0].clone();
        unsupported.id = "claude-x".into();
        unsupported.model_id = "claude-x".into();
        unsupported.provider_id = "anthropic".into();
        let cached = vec![unsupported, models[0].clone(), models[2].clone()];
        std::fs::write(&path, serde_json::to_string(&cached).expect("serialize cache")).expect("write cache");

        let loaded = load_cached_from(&path);
        assert_eq!(loaded.len(), 2);
        assert_eq!(
            loaded.iter().map(|m| m.provider_id.as_str()).collect::<Vec<_>>(),
            ["opencode-go", "openrouter"]
        );
        assert!(!loaded.iter().any(|m| m.id == "claude-x"));
        cleanup(&dir);
    }

    #[test]
    fn save_cached_to_unwritable_target_is_best_effort() {
        let dir = temp_root("unwritable");
        // Target is an existing directory: the rename must fail silently,
        // leave the directory untouched, and not leak the temp file.
        let target = dir.join("models.json");
        std::fs::create_dir(&target).expect("create target dir");

        save_cached_to(&target, &fallback_models());

        assert!(target.is_dir());
        assert!(load_cached_from(&target).is_empty());
        assert!(tmp_leftovers(&dir).is_empty());
        cleanup(&dir);
    }
}

/// Whether `model` is a chat model: its `model_type` is exactly `"chat"`.
///
/// models.dev may also carry non-chat models (`"embedding"`, `"image"`,
/// `"speech"`, …). `parse_models_dev`/`to_model_info` preserve those
/// types verbatim (raw `"type"` field; missing/empty/non-string defaults
/// to `"chat"`), so this is an exact-match predicate, with no case
/// folding or trimming.
#[must_use]
#[allow(dead_code)]
pub fn is_chat_model(model: &ModelInfo) -> bool {
    model.model_type == "chat"
}

/// Count `models` by `model_type`, keyed in sorted order (`BTreeMap`).
///
/// Every entry is counted under its verbatim `model_type` (including
/// `""` for a manually constructed model with an empty type): no types
/// are dropped, merged, or normalized. An empty slice yields an empty
/// map, and the counts always sum to `models.len()`.
#[must_use]
#[allow(dead_code)]
pub fn partition_by_type(models: &[ModelInfo]) -> BTreeMap<String, usize> {
    let mut counts = BTreeMap::new();
    for model in models {
        *counts.entry(model.model_type.clone()).or_insert(0) += 1;
    }
    counts
}

/// Cloned subset of `models` that are chat models (see [`is_chat_model`]),
/// in original order.
///
/// Intended for registry/provider fallback decisions that need a usable
/// chat model (e.g. picking a fallback when no chat model is available).
/// It is NOT used to drop non-chat models from `/api/model`: the catalog
/// retains every type (see [`parse_models_dev`]), and deciding which
/// types a `/api/model` response exposes is handled by the endpoint's
/// `types` filter, not by filtering the catalog here.
#[must_use]
#[allow(dead_code)]
pub fn chat_models(models: &[ModelInfo]) -> Vec<ModelInfo> {
    models.iter().filter(|model| is_chat_model(model)).cloned().collect()
}

#[cfg(test)]
mod model_type_tests {
    use super::*;

    fn model_with_type(id: &str, model_type: &str) -> ModelInfo {
        let mut model = fallback_models()[0].clone();
        model.id = id.to_owned();
        model.model_id = id.to_owned();
        model.model_type = model_type.to_owned();
        model
    }

    fn find_model<'a>(models: &'a [ModelInfo], id: &str) -> &'a ModelInfo {
        models
            .iter()
            .find(|m| m.id == id)
            .unwrap_or_else(|| panic!("model {id} not found in {models:?}"))
    }

    #[test]
    fn is_chat_model_is_exact_chat_match_only() {
        assert!(is_chat_model(&model_with_type("c", "chat")));
        for ty in ["embedding", "image", "speech", "language", "Chat", "CHAT", " chat", "chat ", ""] {
            assert!(!is_chat_model(&model_with_type("x", ty)), "expected non-chat for {ty:?}");
        }
    }

    #[test]
    fn partition_by_type_counts_every_model_sorted() {
        assert!(partition_by_type(&[]).is_empty());

        let models = vec![
            model_with_type("c1", "chat"),
            model_with_type("e1", "embedding"),
            model_with_type("i1", "image"),
            model_with_type("c2", "chat"),
            model_with_type("s1", "speech"),
            model_with_type("e2", "embedding"),
            model_with_type("blank", ""),
        ];
        let counts = partition_by_type(&models);
        assert_eq!(
            counts,
            BTreeMap::from([
                ("".to_owned(), 1),
                ("chat".to_owned(), 2),
                ("embedding".to_owned(), 2),
                ("image".to_owned(), 1),
                ("speech".to_owned(), 1),
            ])
        );
        // BTreeMap iteration is in sorted key order; counts sum to len.
        assert_eq!(
            counts.keys().map(String::as_str).collect::<Vec<_>>(),
            ["", "chat", "embedding", "image", "speech"]
        );
        assert_eq!(counts.values().sum::<usize>(), models.len());
    }

    #[test]
    fn chat_models_filters_clones_and_preserves_order() {
        assert!(chat_models(&[]).is_empty());
        assert!(chat_models(&[model_with_type("e1", "embedding")]).is_empty());

        let models = vec![
            model_with_type("emb", "embedding"),
            model_with_type("chat-1", "chat"),
            model_with_type("img", "image"),
            model_with_type("chat-2", "chat"),
        ];
        let mut filtered = chat_models(&models);
        assert_eq!(filtered.iter().map(|m| m.id.as_str()).collect::<Vec<_>>(), ["chat-1", "chat-2"]);
        assert!(filtered.iter().all(is_chat_model));

        // Returned models are clones: mutating them leaves the input intact.
        filtered[0].name = "Mutated".into();
        filtered[0].model_type = "image".into();
        assert_ne!(models[1].name, "Mutated");
        assert_eq!(models[1].model_type, "chat");

        // Curated fallback catalog is all-chat.
        let fallback = fallback_models();
        assert_eq!(chat_models(&fallback).len(), fallback.len());
        assert_eq!(partition_by_type(&fallback), BTreeMap::from([("chat".to_owned(), fallback.len())]));
    }

    #[test]
    fn parse_models_dev_preserves_non_chat_types_and_defaults_missing_to_chat() {
        let v = json!({
            "opencode-go": {"models": {
                "emb": {"id": "emb", "type": "embedding"},
                "img": {"id": "img", "type": "image"},
                "sp": {"id": "sp", "type": "speech"},
                "chat-explicit": {"id": "chat-explicit", "type": "chat"},
                "chat-default": {"id": "chat-default", "name": "No Type"},
                "chat-empty-type": {"id": "chat-empty-type", "type": ""},
                "chat-nonstring-type": {"id": "chat-nonstring-type", "type": 42}
            }}
        });
        let models = parse_models_dev(&v);

        // Non-chat types are preserved, not dropped by parsing.
        assert_eq!(models.len(), 7);
        assert_eq!(find_model(&models, "emb").model_type, "embedding");
        assert_eq!(find_model(&models, "img").model_type, "image");
        assert_eq!(find_model(&models, "sp").model_type, "speech");
        assert_eq!(find_model(&models, "chat-explicit").model_type, "chat");
        // Missing, empty, and non-string raw `type` all default to chat.
        assert_eq!(find_model(&models, "chat-default").model_type, "chat");
        assert_eq!(find_model(&models, "chat-empty-type").model_type, "chat");
        assert_eq!(find_model(&models, "chat-nonstring-type").model_type, "chat");

        assert_eq!(
            partition_by_type(&models),
            BTreeMap::from([
                ("chat".to_owned(), 4),
                ("embedding".to_owned(), 1),
                ("image".to_owned(), 1),
                ("speech".to_owned(), 1),
            ])
        );
        let chat_owned = chat_models(&models);
        let chats: Vec<&str> = chat_owned.iter().map(|m| m.id.as_str()).collect();
        assert_eq!(chats.len(), 4);
        for id in ["chat-explicit", "chat-default", "chat-empty-type", "chat-nonstring-type"] {
            assert!(chats.contains(&id), "expected {id} in chat_models: {chats:?}");
        }
        for id in ["emb", "img", "sp"] {
            assert!(!is_chat_model(find_model(&models, id)));
            assert!(!chats.contains(&id), "expected {id} excluded from chat_models");
        }
    }
}

#[cfg(test)]
mod config_variants_tests {
    use super::*;
    use serde_json::json;

    fn find_cfg<'a>(models: &'a [ModelInfo], id: &str) -> &'a ModelInfo {
        models
            .iter()
            .find(|m| m.id == id)
            .unwrap_or_else(|| panic!("model {id} not found in {models:?}"))
    }

    #[test]
    fn config_models_preserves_variants_array_verbatim() {
        let cfg = json!({
            "providers": {
                "custom": {
                    "models": {
                        "m": {
                            "name": "Em",
                            "variants": [
                                {"id": "low", "settings": {"reasoning": {"effort": "low"}}},
                                {"id": "custom", "settings": {"temperature": 0.2}, "body": {"x": 1}, "headers": {"h": "v"}}
                            ]
                        },
                        "no-variants": {},
                        "empty-variants": {"variants": []},
                        "bad-variants": {"variants": "nope"},
                        "mixed-variants": {"variants": [{"id": "ok", "settings": {}}, "junk", 42, null]}
                    }
                }
            }
        });
        let models = config_models(&cfg);

        // Provided variants pass through exactly: ids, nested settings,
        // and extra keys (`body`/`headers`) all survive.
        assert_eq!(
            find_cfg(&models, "m").variants,
            Arc::from([
                json!({"id": "low", "settings": {"reasoning": {"effort": "low"}}}),
                json!({"id": "custom", "settings": {"temperature": 0.2}, "body": {"x": 1}, "headers": {"h": "v"}})
            ])
        );
        // Absent, empty, and non-array variants yield none (no synthesis).
        assert!(find_cfg(&models, "no-variants").variants.is_empty());
        assert!(find_cfg(&models, "empty-variants").variants.is_empty());
        assert!(find_cfg(&models, "bad-variants").variants.is_empty());
        // Non-object entries are dropped, as in the live `variants_for` path.
        assert_eq!(
            find_cfg(&models, "mixed-variants").variants,
            Arc::from([json!({"id": "ok", "settings": {}})])
        );

        // Same passthrough via the legacy singular `provider` section with
        // array-form models.
        let legacy = json!({
            "provider": {
                "custom": {
                    "models": [
                        {"id": "arr", "variants": [{"id": "high", "settings": {"reasoning": {"effort": "high"}}}]}
                    ]
                }
            }
        });
        let legacy_models = config_models(&legacy);
        assert_eq!(
            find_cfg(&legacy_models, "arr").variants,
            Arc::from([json!({"id": "high", "settings": {"reasoning": {"effort": "high"}}})])
        );
    }

    #[test]
    fn merge_models_replaces_overlapping_model_wholesale() {
        let mut live = fallback_models()[0].clone();
        live.cost = Some(json!({"input": 1, "output": 2}).into());
        live.limit = Some(json!({"context": 1000}).into());
        assert!(!live.variants.is_empty());
        let other = fallback_models()[2].clone();

        // Config replacement for the same (provider_id, id): every field
        // wins, including clearing ones the config def left empty/`None`.
        let mut replacement = live.clone();
        replacement.name = "Config Wins".into();
        replacement.family = None;
        replacement.variants = Arc::from([json!({"id": "only", "settings": {"reasoning": {"effort": "max"}}})]);
        replacement.cost = None;
        replacement.limit = None;
        replacement.enabled = false;

        let merged = merge_models(vec![other.clone(), live.clone()], vec![replacement]);
        assert_eq!(merged.len(), 2);
        // Untouched entry keeps its slot; the overlap is replaced in place.
        assert_eq!(merged[0].id, other.id);
        let got = &merged[1];
        assert_eq!(got.name, "Config Wins");
        assert_eq!(got.family, None);
        assert_eq!(
            got.variants,
            Arc::from([json!({"id": "only", "settings": {"reasoning": {"effort": "max"}}})])
        );
        assert_eq!(got.cost, None);
        assert_eq!(got.limit, None);
        assert!(!got.enabled);

        // An empty-variants replacement clears the live model's variants
        // wholesale rather than falling back to them.
        let mut clearing = live.clone();
        clearing.variants = Arc::from([]);
        let merged = merge_models(vec![live], vec![clearing]);
        assert_eq!(merged.len(), 1);
        assert!(merged[0].variants.is_empty());

        // Upsert key matches on `model_id` even when `id` differs.
        let mut live = fallback_models()[0].clone();
        live.name = "Live".into();
        let mut by_model_id = live.clone();
        by_model_id.id = "renamed".into();
        by_model_id.name = "By Model ID".into();
        let merged = merge_models(vec![live], vec![by_model_id]);
        assert_eq!(merged.len(), 1);
        assert_eq!(merged[0].id, "renamed");
        assert_eq!(merged[0].name, "By Model ID");
    }
}

/// Drop a trailing `#variant` suffix (`provider/model#high`, the config
/// short-ref form) so the base model can be resolved; a leading `#`
/// (empty base) is left untouched and simply resolves to nothing.
#[allow(dead_code)]
fn strip_model_variant(model_ref: &str) -> &str {
    match model_ref.split_once('#') {
        Some((base, _variant)) if !base.trim().is_empty() => base,
        _ => model_ref,
    }
}

#[allow(dead_code)]
fn find_catalog_model(models: &[ModelInfo], provider_id: Option<&str>, model_id: &str) -> Option<ModelInfo> {
    models
        .iter()
        .find(|m| provider_id.is_none_or(|provider| m.provider_id == provider) && (m.id == model_id || m.model_id == model_id))
        .cloned()
}

/// Resolve a model reference against `models` (the catalog is a plain
/// `Vec<ModelInfo>`, e.g. `Registry::models_snapshot()` — there is no
/// catalog struct to adapt to).
///
/// Accepted forms, in priority order:
///
/// - `provider/model`: split on the **first** `/` (so slash-carrying model
///   ids survive: `openrouter/meta/muse-ember-1.1:free` → provider
///   `openrouter`, model `meta/muse-ember-1.1:free`), matched on
///   `provider_id` plus `id`/`model_id`. A trailing `#variant` is ignored.
/// - a bare model id (`deepseek-v4.1-flash`, or a slash-carrying id like
///   `meta/muse-ember-1.1:free` when the `provider/model` split matched no
///   provider): matched on `id`/`model_id` under any provider.
///
/// This is a pure lookup in slice order — it does not consult `enabled`
/// (mirroring `Registry::model`) and does no I/O. Empty/blank references
/// and unknown refs yield `None`.
#[must_use]
#[allow(dead_code)]
pub fn model_from_ref(models: &[ModelInfo], model_ref: &str) -> Option<ModelInfo> {
    let model_ref = strip_model_variant(model_ref.trim());
    if model_ref.is_empty() {
        return None;
    }
    if let Some((provider_id, model_id)) = model_ref.split_once('/') {
        let (provider_id, model_id) = (provider_id.trim(), model_id.trim());
        if !provider_id.is_empty() && !model_id.is_empty() {
            if let Some(model) = find_catalog_model(models, Some(provider_id), model_id) {
                return Some(model);
            }
        }
    }
    find_catalog_model(models, None, model_ref)
}

/// The `config.model` selection of a merged config value, resolved against
/// `models`. Handles every shape the codebase produces: a short-ref string
/// (`provider/model`, `provider/model#variant`, or a bare model id — see
/// [`model_from_ref`]), a wire `Model.Ref` object
/// (`{"providerID": ..., "id": ...}`), and the native config selection
/// object (`{"providerID": ..., "model": ...}`, see
/// `config::model_selection_value`). Anything else yields `None`.
#[allow(dead_code)]
fn model_from_config_value(models: &[ModelInfo], value: &Value) -> Option<ModelInfo> {
    match value {
        Value::String(raw) => model_from_ref(models, raw),
        Value::Object(map) => {
            let string_field = |keys: &[&str]| {
                keys.iter()
                    .find_map(|key| map.get(*key).and_then(Value::as_str))
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
            };
            let provider_id = string_field(&["providerID", "providerId", "provider_id", "provider"]);
            let model_id = string_field(&["id", "modelID", "modelId", "model_id", "model"]);
            match (provider_id, model_id) {
                (Some(provider_id), Some(model_id)) => find_catalog_model(models, Some(provider_id), strip_model_variant(model_id))
                    .or_else(|| model_from_ref(models, model_id)),
                (None, Some(model_id)) => model_from_ref(models, model_id),
                _ => None,
            }
        }
        _ => None,
    }
}

/// Pick the default model from `models` for the merged config `config`
/// (e.g. `config::load(directory).raw` for the server's base directory).
///
/// Resolution order:
///
/// 1. `config.model`, when present and resolvable (see
///    [`model_from_config_value`]). An explicitly configured model is
///    authoritative — it is returned even when `enabled` is `false`,
///    mirroring `Registry::model`; the `enabled` gate below applies only
///    to the fallback.
/// 2. The first `enabled` model in slice order.
///
/// Returns `None` only when no explicit model resolves and no model is
/// enabled (including an empty `models`). There is deliberately **no**
/// chat-type filter: callers that need a chat model (e.g. the generate
/// route) must still check [`is_chat_model`] on the result.
///
/// This function is pure: it reads only the `config` value it is given —
/// no filesystem, environment, or `process.cwd()` access — so passing the
/// base-directory config resolves the same model regardless of the server
/// process's working directory. The caller owns loading `config` for the
/// intended directory.
#[must_use]
#[allow(dead_code)]
pub fn default_model(models: &[ModelInfo], config: &Value) -> Option<ModelInfo> {
    config
        .get("model")
        .filter(|value| !value.is_null())
        .and_then(|value| model_from_config_value(models, value))
        .or_else(|| models.iter().find(|model| model.enabled).cloned())
}

/// Alias of [`default_model`] under the name the generate route wires
/// against: resolve the default model for `config` from the catalog
/// `models` (`Registry::models_snapshot()`), without depending on the
/// process working directory.
#[must_use]
#[allow(dead_code)]
pub fn resolve_default_model(models: &[ModelInfo], config: &Value) -> Option<ModelInfo> {
    default_model(models, config)
}

#[cfg(test)]
mod default_model_tests {
    use super::*;
    use serde_json::json;

    fn provider_and_id(model: Option<ModelInfo>) -> Option<(String, String)> {
        model.map(|m| (m.provider_id, m.id))
    }

    #[test]
    fn model_from_ref_resolves_provider_model_bare_and_slash_ids() {
        let models = fallback_models();

        // provider/model, split on the first slash only.
        assert_eq!(
            provider_and_id(model_from_ref(&models, "openrouter/meta/muse-ember-1.1:free")),
            Some(("openrouter".into(), "meta/muse-ember-1.1:free".into()))
        );
        assert_eq!(
            provider_and_id(model_from_ref(&models, "opencode-go/deepseek-v4.1-flash")),
            Some(("opencode-go".into(), "deepseek-v4.1-flash".into()))
        );
        // Bare model id, any provider.
        assert_eq!(
            provider_and_id(model_from_ref(&models, "deepseek-v4.1-flash")),
            Some(("opencode-go".into(), "deepseek-v4.1-flash".into()))
        );
        // Slash-carrying bare id: the `meta/...` split matches no provider,
        // so the whole string is tried as a model id.
        assert_eq!(
            provider_and_id(model_from_ref(&models, "meta/muse-ember-1.1:free")),
            Some(("openrouter".into(), "meta/muse-ember-1.1:free".into()))
        );
        // `#variant` suffix is ignored; surrounding whitespace is trimmed.
        assert_eq!(
            provider_and_id(model_from_ref(&models, " opencode-go/deepseek-v4.1-flash#high ")),
            Some(("opencode-go".into(), "deepseek-v4.1-flash".into()))
        );
        // Unknown, malformed, and empty refs resolve to nothing.
        assert_eq!(model_from_ref(&models, "nowhere/nothing"), None);
        assert_eq!(model_from_ref(&models, "no-such-model"), None);
        assert_eq!(model_from_ref(&models, ""), None);
        assert_eq!(model_from_ref(&models, "  "), None);
        assert_eq!(model_from_ref(&models, "/deepseek-v4.1-flash"), None);
        assert_eq!(model_from_ref(&[], "opencode-go/deepseek-v4.1-flash"), None);
    }

    #[test]
    fn default_model_reads_config_model_without_cwd_or_fs() {
        // The config is an in-memory value: resolution needs no directory,
        // no filesystem, and no process.cwd(), so the same value resolves
        // identically wherever the test (or server) process runs from.
        let models = fallback_models();

        let provider_model = json!({"model": "openrouter/meta/muse-ember-1.1:free"});
        assert_eq!(
            provider_and_id(default_model(&models, &provider_model)),
            Some(("openrouter".into(), "meta/muse-ember-1.1:free".into()))
        );
        assert_eq!(
            provider_and_id(resolve_default_model(&models, &provider_model)),
            provider_and_id(default_model(&models, &provider_model))
        );

        let bare_id = json!({"model": "deepseek-v4.1-flash"});
        assert_eq!(
            provider_and_id(default_model(&models, &bare_id)),
            Some(("opencode-go".into(), "deepseek-v4.1-flash".into()))
        );

        // Wire Model.Ref object form.
        let wire_ref = json!({"model": {"providerID": "openrouter", "id": "meta/muse-ember-1.1:free"}});
        assert_eq!(
            provider_and_id(default_model(&models, &wire_ref)),
            Some(("openrouter".into(), "meta/muse-ember-1.1:free".into()))
        );

        // Native config selection object form (`providerID` + `model`).
        let native_ref = json!({"model": {"providerID": "opencode-go", "model": "deepseek-v4.1-flash"}});
        assert_eq!(
            provider_and_id(default_model(&models, &native_ref)),
            Some(("opencode-go".into(), "deepseek-v4.1-flash".into()))
        );
    }

    #[test]
    fn default_model_falls_back_to_first_enabled() {
        let mut models = fallback_models();
        models[0].enabled = false;

        // No (usable) config.model: first enabled model wins.
        for config in [
            json!({}),
            json!(null),
            json!({"model": null}),
            json!({"model": ""}),
            json!({"model": 42}),
            json!({"model": "nowhere/nothing"}),
            json!({"model": {"providerID": "nowhere", "id": "nothing"}}),
        ] {
            assert_eq!(
                provider_and_id(default_model(&models, &config)),
                Some(("opencode-go".into(), "deepseek-v4.1-flash".into())),
                "config {config}"
            );
            assert_eq!(
                provider_and_id(resolve_default_model(&models, &config)),
                Some(("opencode-go".into(), "deepseek-v4.1-flash".into())),
                "config {config}"
            );
        }

        // An explicitly configured model is authoritative even when the
        // catalog marks it disabled; `enabled` gates only the fallback.
        let explicit_disabled = json!({"model": "opencode-go/muse-ember-1.1-free"});
        let resolved = default_model(&models, &explicit_disabled).expect("explicit model resolves");
        assert_eq!(resolved.id, "muse-ember-1.1-free");
        assert!(!resolved.enabled);

        // No enabled model and no explicit hit: nothing resolves.
        for model in &mut models {
            model.enabled = false;
        }
        assert_eq!(default_model(&models, &json!({})), None);
        assert!(default_model(&[], &json!({"model": "opencode-go/deepseek-v4.1-flash"})).is_none());
    }
}

#[cfg(test)]
mod voice_catalog_tests {
    use super::*;
    use serde_json::json;
    use std::path::{Path, PathBuf};
    use std::sync::atomic::{AtomicU64, Ordering};

    static COUNTER: AtomicU64 = AtomicU64::new(0);

    fn temp_root(name: &str) -> PathBuf {
        let n = COUNTER.fetch_add(1, Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!("opencode-rust-voice-catalog-test-{}-{name}-{n}", std::process::id()));
        std::fs::create_dir_all(&dir).expect("create temp dir");
        dir
    }

    fn cleanup(dir: &Path) {
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn bundled_voices_match_snapshot_filter_and_provider_order() {
        let catalog = bundled_voices();
        assert_eq!(
            catalog.keys().map(String::as_str).collect::<Vec<_>>(),
            ["google", "openai", "opencode", "xai"]
        );
        let openai = catalog.get("openai").expect("openai voices");
        assert_eq!(
            openai
                .iter()
                .map(|voice| (voice.id.as_str(), voice.api.as_str(), voice.release_date.as_str()))
                .collect::<Vec<_>>(),
            [
                ("gpt-live-1.2", "live", "2026-12-18"),
                ("gpt-live-1.1", "live", "2026-11-19"),
                ("gpt-realtime-2.1", "realtime", "2026-07-06"),
                ("gpt-realtime-2.1-mini", "realtime", "2026-07-06"),
                ("gpt-realtime-1.5", "realtime", "2026-02-23"),
            ]
        );
        assert_eq!(
            catalog.get("xai").expect("xai voices"),
            &[voice_info("grok-voice-3.0", "Grok Voice 3.0", "realtime", "2026-10-14")]
        );
        assert_eq!(
            catalog
                .get("google")
                .expect("google voices")
                .iter()
                .map(|voice| (voice.id.as_str(), voice.api.as_str(), voice.release_date.as_str()))
                .collect::<Vec<_>>(),
            [
                ("gemini-live-1", "bidi-generate-content", "2026-12-16"),
                ("gemini-4-live", "bidi-generate-content", "2026-12-02"),
                ("gemini-3.8-live-extended-thinking", "bidi-generate-content", "2026-09-15"),
                ("gemini-3.8-live", "bidi-generate-content", "2026-09-15"),
                ("gemini-3.1-flash-live-preview", "bidi-generate-content", "2026-03-26"),
                (
                    "gemini-2.5-flash-native-audio-preview-12-2025",
                    "bidi-generate-content",
                    "2025-12-12"
                ),
            ]
        );
        assert_eq!(
            catalog
                .get("opencode")
                .expect("opencode voices")
                .iter()
                .map(|voice| voice.id.as_str())
                .collect::<Vec<_>>(),
            ["gpt-live-1.1", "gpt-live-1"]
        );
        assert_eq!(catalog.values().map(Vec::len).sum::<usize>(), 14);
    }

    #[test]
    fn streaming_payload_parses_models_and_filters_voice_candidates() {
        let payload = json!({
            "opencode-go": {"models": {
                "go-chat": {"id": "go-chat", "name": "Go Chat"}
            }},
            "openrouter": {"models": {
                "vendor/or-chat": {"id": "vendor/or-chat", "name": "OR Chat"}
            }},
            "openai": {"name": "OpenAI", "models": {
                "live": {
                    "id": "live", "name": "Live", "type": "realtime",
                    "release_date": "2026-11-19",
                    "modalities": {"input": ["text"], "output": ["text", "audio/pcm"]},
                    "capabilities": {"tools": {"supported": true}},
                    "api": {"live": {"base_url": "x"}, "realtime": {}}
                },
                "first-key-order": {
                    "id": "first-key-order", "name": "Order", "type": "realtime",
                    "release_date": "2026-01-01",
                    "modalities": {"output": ["audio/pcm"]},
                    "capabilities": {"tools": {"supported": true}},
                    "api": {"zeta": {}, "alpha": {}}
                },
                "deprecated": {
                    "id": "deprecated", "name": "Old", "type": "realtime",
                    "release_date": "2025-01-01", "status": "deprecated",
                    "modalities": {"output": ["audio/pcm"]},
                    "capabilities": {"tools": {"supported": true}},
                    "api": {"realtime": {}}
                },
                "no-tools": {
                    "id": "no-tools", "name": "No Tools", "type": "realtime",
                    "release_date": "2026-01-01",
                    "modalities": {"output": ["audio/pcm"]},
                    "capabilities": {"tools": {"supported": false}},
                    "api": {"realtime": {}}
                },
                "no-audio": {
                    "id": "no-audio", "name": "No Audio", "type": "realtime",
                    "release_date": "2026-01-01",
                    "modalities": {"output": ["text"]},
                    "capabilities": {"tools": {"supported": true}},
                    "api": {"realtime": {}}
                },
                "chat": {
                    "id": "chat", "name": "Chat", "type": "chat",
                    "release_date": "2026-01-01",
                    "modalities": {"output": ["text", "audio/pcm"]},
                    "capabilities": {"tools": {"supported": true}},
                    "api": {"live": {}}
                },
                "empty-api": {
                    "id": "empty-api", "name": "Empty API", "type": "realtime",
                    "release_date": "2026-01-01",
                    "modalities": {"output": ["audio/pcm"]},
                    "capabilities": {"tools": {"supported": true}},
                    "api": {}
                },
                "missing-date": {
                    "id": "missing-date", "name": "No Date", "type": "realtime",
                    "modalities": {"output": ["audio/pcm"]},
                    "capabilities": {"tools": {"supported": true}},
                    "api": {"live": {}}
                },
                "not-an-object": 42
            }},
            "xai": {"models": {
                "grok": {
                    "id": "grok", "name": "Grok", "type": "realtime",
                    "release_date": "2026-10-14",
                    "modalities": {"output": ["audio/pcm"]},
                    "capabilities": {"tools": {"supported": true}},
                    "api": {"realtime": {}}
                }
            }},
            "google": {"models": {
                "gem": {
                    "id": "gem", "name": "Gem", "type": "realtime",
                    "release_date": "2026-09-15",
                    "modalities": {"output": ["audio/pcm"]},
                    "capabilities": {"tools": {"supported": true}},
                    "api": {"bidi-generate-content": {}}
                }
            }},
            "opencode": {"models": {
                "hosted": {
                    "id": "hosted", "name": "Hosted", "type": "realtime",
                    "release_date": "2026-09-10",
                    "modalities": {"output": ["audio/pcm"]},
                    "capabilities": {"tools": {"supported": true}},
                    "api": {"live": {}}
                }
            }},
            "anthropic": {"models": {
                "ignored-voice": {
                    "id": "ignored-voice", "name": "Ignored", "type": "realtime",
                    "release_date": "2026-01-01",
                    "modalities": {"output": ["audio/pcm"]},
                    "capabilities": {"tools": {"supported": true}},
                    "api": {"realtime": {}}
                }
            }}
        });
        let bytes = serde_json::to_vec(&payload).expect("serialize payload");
        let parsed = parse_models_dev_payload(&bytes).expect("parse payload");
        assert_eq!(
            parsed.models.iter().map(|model| model.id.as_str()).collect::<Vec<_>>(),
            ["go-chat", "vendor/or-chat"]
        );
        assert_eq!(
            parsed
                .voices
                .get("openai")
                .expect("openai voices")
                .iter()
                .map(|voice| (voice.id.as_str(), voice.api.as_str()))
                .collect::<Vec<_>>(),
            [("first-key-order", "alpha"), ("live", "live")]
        );
        assert_eq!(parsed.voices.get("xai").expect("xai voices")[0].id, "grok");
        assert_eq!(parsed.voices.get("google").expect("google voices")[0].api, "bidi-generate-content");
        assert_eq!(parsed.voices.get("opencode").expect("opencode voices")[0].id, "hosted");
        assert!(!parsed.voices.contains_key("anthropic"));
    }

    #[test]
    fn first_api_key_preserves_document_order() {
        // Raw JSON text, not `json!` (whose BTreeMap serializes keys
        // alphabetically): the first `api` key in the document wins, as
        // upstream `Object.keys(model.api)[0]` does.
        let payload = br#"{
            "openai": {"models": {"voice": {
                "id": "voice", "name": "Voice", "type": "realtime",
                "release_date": "2026-01-01",
                "modalities": {"output": ["audio/pcm"]},
                "capabilities": {"tools": {"supported": true}},
                "api": {"zeta": {"base_url": "x"}, "alpha": {}}
            }}},
            "google": {"models": {"gem": {
                "id": "gem", "name": "Gem", "type": "realtime",
                "release_date": "2026-01-01",
                "modalities": {"output": ["audio/pcm"]},
                "capabilities": {"tools": {"supported": true}},
                "api": {"bidi-generate-content": {}, "alpha": {}}
            }}}
        }"#;
        let parsed = parse_models_dev_payload(payload).expect("parse raw payload");
        assert_eq!(parsed.voices["openai"][0].api, "zeta");
        assert_eq!(parsed.voices["google"][0].api, "bidi-generate-content");
    }

    #[test]
    fn payload_non_object_has_no_models_or_voices() {
        for payload in [&b"null"[..], &b"[]"[..], &b"42"[..], &b"\"text\""[..]] {
            let parsed = parse_models_dev_payload(payload).expect("parse non-object");
            assert!(parsed.models.is_empty());
            assert!(parsed.voices.is_empty());
        }
        assert!(parse_models_dev_payload(b"not json").is_err());
    }

    #[test]
    fn voice_cache_roundtrip_path_and_filtering() {
        let dir = temp_root("cache");
        let path = dir.join("voices.json");
        assert!(voices_cache_path().ends_with("opencode-rust/voices.json"));

        let voices = bundled_voices();
        save_cached_voices_to(&path, &voices);
        assert_eq!(load_cached_voices_from(&path), voices);

        let malformed = dir.join("malformed.json");
        for contents in ["not json", "[]", "\"voices\""] {
            std::fs::write(&malformed, contents).expect("write malformed");
            assert!(load_cached_voices_from(&malformed).is_empty());
        }
        assert!(load_cached_voices_from(&dir.join("missing.json")).is_empty());

        let filtered = dir.join("filtered.json");
        std::fs::write(
            &filtered,
            serde_json::to_string(&json!({
                "openai": [
                    {"id": "keep", "name": "Keep", "api": "live", "releaseDate": "2026-01-01"},
                    {"id": "", "name": "Drop", "api": "live", "releaseDate": "2026-01-01"},
                    {"id": "no-api", "name": "No API", "api": "", "releaseDate": "2026-01-01"}
                ],
                "anthropic": [{"id": "ignored", "name": "Ignored", "api": "live", "releaseDate": "2026-01-01"}],
                "xai": []
            }))
            .expect("serialize filtered"),
        )
        .expect("write filtered");
        let loaded = load_cached_voices_from(&filtered);
        assert_eq!(loaded.len(), 1);
        assert_eq!(loaded["openai"].len(), 1);
        assert_eq!(loaded["openai"][0].id, "keep");
        cleanup(&dir);
    }
    #[test]
    fn config_settings_filter_foreign_bedrock_and_vertex_connection_settings() {
        let cfg = json!({
            "providers": {
                "proxy": {
                    "canonical": "amazon-bedrock",
                    "package": "@opencode/ai/providers/openai-compatible",
                    "settings": {
                        "region": "us-east-1",
                        "profile": "work",
                        "auth": "sigv4",
                        "credentials": {"accessKeyId": "fixture", "secretAccessKey": "fixture"},
                        "custom_option": "keep"
                    },
                    "models": {
                        "chat": {"settings": {"baseURL": "https://proxy.${AWS_REGION}.example.com/v1"}},
                        "audio": {
                            "type": "transcription",
                            "package": "@opencode/ai/protocols/openai-transcription",
                            "settings": {"baseURL": "https://proxy.${AWS_REGION}.example.com/v1"}
                        },
                        "override": {
                            "settings": {"baseURL": "https://proxy.example.com/v1", "region": "model-region"},
                            "variants": [{"id": "local", "settings": {"region": "variant-region"}}]
                        },
                        "custom": {"package": "custom-provider"},
                        "alibaba": {"package": "@opencode/ai/providers/alibaba/chat"}
                    }
                },
                "model-garden": {
                    "canonical": "google-vertex",
                    "package": "@opencode/ai/providers/anthropic",
                    "settings": {
                        "baseURL": "https://proxy.example.com/v1",
                        "project": "my-project",
                        "location": "global",
                        "custom_option": "keep"
                    },
                    "models": {"claude": {}}
                }
            }
        });
        let models = config_models(&cfg);
        let find = |provider: &str, id: &str| {
            models
                .iter()
                .find(|model| model.provider_id == provider && model.id == id)
                .unwrap_or_else(|| panic!("missing {provider}/{id}: {models:?}"))
        };
        let chat = find("proxy", "chat");
        assert_eq!(chat.settings["custom_option"], json!("keep"));
        assert_eq!(chat.settings["baseURL"], json!("https://proxy.us-east-1.example.com/v1"));
        for removed in ["region", "profile", "auth", "credentials"] {
            assert!(
                chat.settings.get(removed).is_none(),
                "{removed} leaked into chat settings: {chat:?}"
            );
        }
        let audio = find("proxy", "audio");
        assert_eq!(audio.settings["baseURL"], json!("https://proxy.us-east-1.example.com/v1"));
        assert_eq!(audio.settings["custom_option"], json!("keep"));
        assert!(audio.settings.get("region").is_none());
        let custom = find("proxy", "custom");
        assert_eq!(custom.settings["region"], json!("us-east-1"));
        assert_eq!(custom.settings["profile"], json!("work"));
        let alibaba = find("proxy", "alibaba");
        assert_eq!(alibaba.settings["region"], json!("us-east-1"));
        assert!(alibaba.settings.get("profile").is_none());
        let overridden = find("proxy", "override");
        assert_eq!(overridden.settings["region"], json!("model-region"));
        let with_variant = crate::providers::openrouter::with_variant(overridden, Some("local"));
        assert_eq!(with_variant.settings["region"], json!("variant-region"));
        let garden = find("model-garden", "claude");
        assert_eq!(garden.settings["baseURL"], json!("https://proxy.example.com/v1"));
        assert_eq!(garden.settings["custom_option"], json!("keep"));
        assert!(garden.settings.get("project").is_none());
        assert!(garden.settings.get("location").is_none());
    }

    #[test]
    fn config_models_preserve_provider_and_model_compatibility() {
        let cfg = json!({
            "providers": {
                "custom": {
                    "compatibility": {"requireAssistantAfterTool": true, "supportsPromptCacheKey": false},
                    "models": {
                        "m": {
                            "compatibility": {"supportsSystemUpdates": true, "supportsPromptCacheKey": true}
                        }
                    }
                }
            }
        });
        let models = config_models(&cfg);
        let compatibility = &models[0].settings["compatibility"];
        assert_eq!(compatibility["requireAssistantAfterTool"], json!(true));
        assert_eq!(compatibility["supportsSystemUpdates"], json!(true));
        assert_eq!(compatibility["supportsPromptCacheKey"], json!(true));
    }

    #[test]
    fn responses_models_declaring_disabled_effort_get_persistent_variant() {
        let payload = json!({
            "opencode-go": {"models": {
                "gpt-6.3-astra": {
                    "id": "gpt-6.3-astra",
                    "reasoning": true,
                    "reasoning_options": [{"type": "effort", "values": ["disabled", "low", "high"]}]
                }
            }},
            "openrouter": {"models": {
                "anthropic/claude-test": {
                    "id": "anthropic/claude-test",
                    "reasoning": true,
                    "reasoning_options": [{"type": "effort", "values": ["disabled", "low", "high"]}]
                }
            }}
        });
        let models = parse_models_dev(&payload);
        let go = models.iter().find(|model| model.id == "gpt-6.3-astra").expect("go model");
        let ids: Vec<&str> = go.variants.iter().filter_map(|v| v["id"].as_str()).collect();
        assert_eq!(ids, ["persistent", "low", "high"]);
        assert_eq!(
            go.variants[0],
            json!({
                "id": "persistent",
                "settings": {
                    "reasoningEffort": "disabled",
                    "reasoningSummary": "auto",
                    "include": ["reasoning.encrypted_content"]
                }
            })
        );
        let non_responses = models
            .iter()
            .find(|model| model.id == "anthropic/claude-test")
            .expect("openrouter model");
        let ids: Vec<&str> = non_responses.variants.iter().filter_map(|v| v["id"].as_str()).collect();
        assert_eq!(ids, ["disabled", "low", "high"]);
    }

    #[test]
    fn route_capabilities_add_effort_system_and_tool_update_compatibility() {
        let payload = json!({
            "opencode-go": {"models": {
                "m": {
                    "id": "m",
                    "api": {
                        "responses": {
                            "capabilities": {
                                "effort_updates": true,
                                "system_updates": true,
                                "tools": {"updates": ["add", "remove", "add", "bogus"]}
                            }
                        }
                    },
                    "recommended_api": "responses"
                },
                "plain": {"id": "plain"}
            }}
        });
        let models = parse_models_dev(&payload);
        let find_model = |id: &str| models.iter().find(|model| model.id == id).expect("model");
        let compat = &find_model("m").settings["compatibility"];
        assert_eq!(compat["supportsEffortUpdates"], json!(true));
        assert_eq!(compat["supportsSystemUpdates"], json!(true));
        assert_eq!(compat["supportsToolUpdates"], json!(["add", "remove"]));
        assert!(find_model("plain").settings.get("compatibility").is_none());
        let bytes = serde_json::to_vec(&payload).unwrap();
        assert_eq!(parse_models_dev_bytes(&bytes).unwrap(), models);
    }
}
