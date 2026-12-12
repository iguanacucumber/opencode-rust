use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::BTreeMap;
use std::future::Future;
use std::pin::Pin;

pub type BoxStream = Pin<Box<dyn futures_util::Stream<Item = anyhow::Result<StreamEvent>> + Send>>;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ChatMessage {
    pub role: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub content: Option<Value>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tool_calls: Option<Value>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tool_call_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
}

impl ChatMessage {
    pub fn text(role: &str, content: impl Into<String>) -> Self {
        Self {
            role: role.into(),
            content: Some(Value::String(content.into())),
            tool_calls: None,
            tool_call_id: None,
            name: None,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ToolDef {
    pub name: String,
    pub description: String,
    pub parameters: Value,
}

#[derive(Debug, Clone)]
pub enum StreamEvent {
    TextDelta(String),
    ReasoningDelta(String),
    ToolCallDelta {
        index: usize,
        id: Option<String>,
        name: Option<String>,
        args_delta: String,
    },
    Usage(Value),
    Done {
        finish_reason: Option<String>,
    },
}

pub trait Provider: Send + Sync {
    fn id(&self) -> &str;
    fn stream_chat<'a>(
        &'a self,
        model: &'a ModelInfo,
        messages: &'a [ChatMessage],
        tools: &'a [ToolDef],
        session_id: &'a str,
    ) -> Pin<Box<dyn Future<Output = anyhow::Result<BoxStream>> + Send + 'a>>;
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ModelInfo {
    pub id: String,
    #[serde(rename = "modelID")]
    pub model_id: String,
    #[serde(rename = "providerID")]
    pub provider_id: String,
    #[serde(rename = "type", default = "default_model_type")]
    pub model_type: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub family: Option<String>,
    pub name: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub package: Option<String>,
    #[serde(default)]
    pub settings: Value,
    #[serde(default)]
    pub headers: BTreeMap<String, String>,
    #[serde(default)]
    pub capabilities: Value,
    #[serde(default)]
    pub variants: Vec<Value>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cost: Option<Value>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub limit: Option<Value>,
    #[serde(default = "default_true")]
    pub enabled: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub status: Option<String>,
}

fn default_model_type() -> String {
    "chat".into()
}
fn default_true() -> bool {
    true
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ProviderInfo {
    pub id: String,
    #[serde(rename = "integrationID", default, skip_serializing_if = "Option::is_none")]
    pub integration_id: Option<String>,
    pub name: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub activation: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub package: Option<String>,
    #[serde(default)]
    pub settings: Value,
    #[serde(default)]
    pub headers: BTreeMap<String, String>,
}

#[derive(Debug, Clone, Serialize)]
pub struct Location {
    pub directory: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub project: Option<Value>,
}

#[derive(Debug, Clone, Serialize)]
pub struct Located<T> {
    pub location: Location,
    pub data: T,
}

pub fn now_ms() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0)
}

/// Upstream-style id: `<prefix>_<22 chars base-ish>` e.g. ses_xxx, msg_xxx, cred_xxx
pub fn gen_id(prefix: &str) -> String {
    use std::sync::atomic::{AtomicU64, Ordering};
    static CTR: AtomicU64 = AtomicU64::new(0);
    let c = CTR.fetch_add(1, Ordering::Relaxed);
    let mut buf = [0u8; 16];
    if let Ok(mut f) = std::fs::File::open("/dev/urandom") {
        use std::io::Read;
        let _ = f.read_exact(&mut buf);
    }
    let mix = buf.iter().fold(now_ms() as u64 ^ (c.wrapping_mul(0x9e3779b97f4a7c15)), |a, b| {
        a.wrapping_mul(1099511628211) ^ (*b as u64)
    });
    const CHARS: &[u8] = b"0123456789ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz";
    let mut s: Vec<u8> = (0..22)
        .map(|i| CHARS[((mix >> ((i % 8) * 8)) ^ (buf[i % 16] as u64)).wrapping_mul(2654435761) as usize % 62])
        .collect();
    s[0] = CHARS[(mix as usize) % 62];
    format!("{prefix}_{}", String::from_utf8_lossy(&s))
}

/// Bare upstream error body: `{_tag, message, ...extra}` (never wrapped in `{data}`).
///
/// Every `*ErrorEncoded` schema is `additionalProperties: false`, so `extra`
/// must hold only keys allowed for `tag` (spec-matrix §4) — never `name`/
/// `data` unless that schema allows them. `extra` entries named `_tag` or
/// `message` are ignored: the parameters win. Exception: `WorktreeError`
/// has no `message` field (`{_tag, name, data}`), so for that tag `message`
/// is not emitted; put the text in `data.message` via `extra` instead.
pub fn err_body(tag: &str, message: &str, extra: Vec<(&str, Value)>) -> Value {
    let mut map = serde_json::Map::new();
    map.insert("_tag".into(), Value::String(tag.into()));
    if tag != "WorktreeError" {
        map.insert("message".into(), Value::String(message.into()));
    }
    for (key, value) in extra {
        if key == "_tag" || key == "message" {
            continue;
        }
        map.insert(key.into(), value);
    }
    Value::Object(map)
}

/// `400 InvalidRequestErrorEncoded`: exactly `{_tag, message}`. Optional
/// `kind`/`field` are omitted (absent optionals are omitted, not `null`);
/// for `kind: "Payload"` pass `("kind", json!("Payload"))` via `err_body`.
pub fn invalid_request(message: &str) -> Value {
    err_body("InvalidRequestError", message, Vec::new())
}

/// `409 ConflictErrorEncoded`: exactly `{_tag, message}`; the optional
/// `resource` field is omitted (use `err_body` if one is ever required).
pub fn conflict(message: &str) -> Value {
    err_body("ConflictError", message, Vec::new())
}

/// Single-string-id `*NotFoundError` body `{_tag, <id_key>, message}`, with
/// synthesized message `"<id_key> not found: <id>"`. Multi-id errors
/// (`MessageNotFoundError`, `ModelNotFoundError`, `Integration*NotFoundError`)
/// and `LocationNotFoundError` (`location` is an object) need `err_body`.
/// Where an exact upstream message is asserted, use `err_body` with it.
pub fn not_found(tag: &str, id_key: &str, id: &str) -> Value {
    err_body(tag, &format!("{id_key} not found: {id}"), vec![(id_key, Value::String(id.into()))])
}

/// Keep only `allowed` non-null keys from an optional JSON object.
fn wire_filtered(src: Option<&serde_json::Map<String, Value>>, allowed: &[&str]) -> serde_json::Map<String, Value> {
    let mut out = serde_json::Map::new();
    if let Some(map) = src {
        for key in allowed {
            if let Some(value) = map.get(*key).filter(|v| !v.is_null()) {
                out.insert((*key).to_string(), value.clone());
            }
        }
    }
    out
}

fn wire_get<'a>(src: Option<&'a serde_json::Map<String, Value>>, key: &str) -> Option<&'a Value> {
    src.and_then(|map| map.get(key)).filter(|v| !v.is_null())
}

fn wire_ensure(map: &mut serde_json::Map<String, Value>, key: &str, value: Value) {
    if !map.contains_key(key) {
        map.insert(key.to_string(), value);
    }
}

/// `TokenUsage.Info`: required `input/output/reasoning/cache{read,write}`,
/// `additionalProperties: false` at both levels.
fn wire_tokens(v: Option<&Value>) -> Value {
    let src = v.and_then(Value::as_object);
    let cache_src = wire_get(src, "cache").and_then(Value::as_object);
    let num = |k: &str| wire_get(src, k).cloned().unwrap_or_else(|| Value::from(0));
    let cache_num = |k: &str| wire_get(cache_src, k).cloned().unwrap_or_else(|| Value::from(0));
    serde_json::json!({
        "input": num("input"),
        "output": num("output"),
        "reasoning": num("reasoning"),
        "cache": {"read": cache_num("read"), "write": cache_num("write")},
    })
}

/// `Location.PublicRef`: only `directory`, required.
fn wire_location(loc: Option<&Value>, fallback_directory: Option<&Value>) -> Value {
    let directory = loc
        .and_then(Value::as_object)
        .and_then(|map| map.get("directory"))
        .filter(|v| !v.is_null())
        .or_else(|| fallback_directory.filter(|v| !v.is_null()))
        .cloned()
        .unwrap_or_else(|| Value::String(String::new()));
    serde_json::json!({"directory": directory})
}

/// `Model.Ref`: allowed `id/providerID/variant`; the first two are required
/// upstream, filled only when `fill_required` (e.g. `model-switched`).
fn wire_model_ref(v: &Value, fill_required: bool) -> Value {
    match v.as_object() {
        Some(map) => {
            let mut out = wire_filtered(Some(map), &["id", "providerID", "variant"]);
            if fill_required {
                wire_ensure(&mut out, "id", Value::String(String::new()));
                wire_ensure(&mut out, "providerID", Value::String(String::new()));
            }
            Value::Object(out)
        }
        None => v.clone(),
    }
}

fn wire_filter_nested(map: &mut serde_json::Map<String, Value>, key: &str, allowed: &[&str]) {
    if let Some(value) = map.get(key).cloned() {
        if let Some(obj) = value.as_object() {
            let filtered = wire_filtered(Some(obj), allowed);
            map.insert(key.to_string(), Value::Object(filtered));
        }
    }
}

/// Wire shape for upstream `Session.Info` (`additionalProperties: false`).
///
/// Allowed keys (verified in `docs/spec/openapi.json`): `id, parentID, fork,
/// projectID, agent, model, cost, tokens, outcome, time, title, subpath,
/// metadata, permissions, revert, location`. Everything else — internal keys
/// such as top-level `directory` and `role` — is dropped (a legacy top-level
/// `directory` is salvaged into `location.directory` when needed).
/// Required keys `id, projectID, cost, tokens, time, location` are filled
/// when absent/null: `id ""`, `projectID "global"`, `cost 0`, zeroed
/// `tokens`, `time{created,updated}` = now, `location{directory}` = salvaged
/// directory or `""`. Nested `tokens`/`time`/`location` are likewise filtered
/// to their allowed keys with required subfields filled.
pub fn session_info_wire(info: &Value) -> Value {
    const ALLOWED: &[&str] = &[
        "id",
        "parentID",
        "fork",
        "projectID",
        "agent",
        "model",
        "cost",
        "tokens",
        "outcome",
        "time",
        "title",
        "subpath",
        "metadata",
        "permissions",
        "revert",
        "location",
    ];
    let src = info.as_object();
    let mut out = wire_filtered(src, ALLOWED);
    let now = now_ms();
    wire_ensure(&mut out, "id", Value::String(String::new()));
    wire_ensure(&mut out, "projectID", Value::String("global".into()));
    wire_ensure(&mut out, "cost", Value::from(0));
    let tokens = wire_tokens(wire_get(src, "tokens"));
    out.insert("tokens".into(), tokens);
    let time_src = wire_get(src, "time").and_then(Value::as_object);
    let mut time = wire_filtered(time_src, &["created", "updated", "busy", "idle", "viewed", "archived"]);
    wire_ensure(&mut time, "created", Value::from(now));
    wire_ensure(&mut time, "updated", Value::from(now));
    out.insert("time".into(), Value::Object(time));
    let location = wire_location(wire_get(src, "location"), wire_get(src, "directory"));
    out.insert("location".into(), location);
    wire_filter_nested(&mut out, "fork", &["sessionID", "boundary"]);
    wire_filter_nested(&mut out, "model", &["id", "providerID", "variant"]);
    Value::Object(out)
}

/// Wire shape for one upstream `Session.Message.Info` union variant
/// (every variant is `additionalProperties: false`).
///
/// The variant is selected by `type` (falling back to the internal `role`
/// key, which is itself dropped). Only that variant's allowed keys are kept;
/// other internal keys (`role`, `sessionID`, `content` on user messages, …)
/// are dropped. Required fields are filled when absent/null: `id ""`,
/// `time{created}` = now (filtered to the variant's time keys), and per-type
/// `text ""` (user/synthetic/system/skill), `content []` (assistant).
/// Per the task spec, assistant `agent`/`model`/`finish` are kept when
/// present but not synthesized (upstream `Session.Message.Assistant`
/// actually lists `agent`/`model` as required — callers that need a fully
/// validating assistant message should set them). Present `tokens`/`model`/
/// `location`/`snapshot`/`output` values are filtered to their schema keys.
pub fn message_wire(msg: &Value) -> Value {
    const UNION_ALLOWED: &[&str] = &[
        "id",
        "metadata",
        "time",
        "type",
        "text",
        "description",
        "files",
        "agents",
        "skills",
        "agent",
        "model",
        "content",
        "snapshot",
        "finish",
        "rawFinish",
        "native",
        "cost",
        "tokens",
        "error",
        "retry",
        "previous",
        "projectID",
        "subpath",
        "location",
        "skill",
        "name",
        "shellID",
        "command",
        "status",
        "exit",
        "output",
        "outcome",
        "reason",
        "summary",
    ];
    let src = msg.as_object();
    let ty = wire_get(src, "type")
        .and_then(Value::as_str)
        .or_else(|| wire_get(src, "role").and_then(Value::as_str))
        .unwrap_or("")
        .to_string();
    let status = wire_get(src, "status").and_then(Value::as_str).unwrap_or("").to_string();
    let (allowed, time_allowed): (&[&str], &[&str]) = match ty.as_str() {
        "user" => (
            &["id", "metadata", "time", "text", "files", "agents", "skills", "type"],
            &["created"],
        ),
        "assistant" => (
            &[
                "id",
                "metadata",
                "time",
                "type",
                "agent",
                "model",
                "content",
                "snapshot",
                "finish",
                "rawFinish",
                "native",
                "cost",
                "tokens",
                "error",
                "retry",
            ],
            &["created", "firstToken", "streamed", "completed"],
        ),
        "synthetic" => (&["id", "metadata", "time", "text", "description", "type"], &["created"]),
        "system" => (&["id", "metadata", "time", "type", "text", "description"], &["created"]),
        "agent-switched" => (&["id", "metadata", "time", "type", "agent", "previous"], &["created"]),
        "model-switched" => (&["id", "metadata", "time", "type", "model", "previous"], &["created"]),
        "location-switched" => (
            &["id", "metadata", "time", "type", "projectID", "subpath", "location", "previous"],
            &["created"],
        ),
        "skill" => (&["id", "metadata", "time", "type", "skill", "name", "text"], &["created"]),
        "shell" => (
            &["id", "metadata", "time", "type", "shellID", "command", "status", "exit", "output"],
            &["created", "completed"],
        ),
        "idle" => (&["id", "metadata", "time", "type", "outcome", "error"], &["created"]),
        "compaction" => match status.as_str() {
            "completed" => (
                &[
                    "type", "id", "metadata", "time", "status", "reason", "model", "native", "summary", "cost", "tokens",
                ],
                &["created"],
            ),
            "failed" => (
                &["type", "id", "metadata", "time", "status", "reason", "error", "cost", "tokens"],
                &["created"],
            ),
            _ => (&["type", "id", "metadata", "time", "status", "reason", "summary"], &["created"]),
        },
        _ => (UNION_ALLOWED, &["created", "firstToken", "streamed", "completed"]),
    };
    let mut out = wire_filtered(src, allowed);
    let empty = || Value::String(String::new());
    wire_ensure(&mut out, "id", empty());
    out.insert("type".into(), Value::String(ty.clone()));
    match ty.as_str() {
        "user" | "synthetic" | "system" => wire_ensure(&mut out, "text", empty()),
        "assistant" => wire_ensure(&mut out, "content", Value::Array(Vec::new())),
        "skill" => {
            wire_ensure(&mut out, "skill", empty());
            wire_ensure(&mut out, "name", empty());
            wire_ensure(&mut out, "text", empty());
        }
        "agent-switched" => wire_ensure(&mut out, "agent", empty()),
        "model-switched" => wire_ensure(&mut out, "model", serde_json::json!({"id": "", "providerID": ""})),
        "location-switched" => {
            let location = wire_location(wire_get(src, "location"), wire_get(src, "directory"));
            out.insert("location".into(), location);
        }
        "shell" => {
            wire_ensure(&mut out, "shellID", empty());
            wire_ensure(&mut out, "command", empty());
            wire_ensure(&mut out, "status", empty());
        }
        "idle" => wire_ensure(&mut out, "outcome", empty()),
        "compaction" => {
            wire_ensure(
                &mut out,
                "status",
                Value::String(if status.is_empty() { "running".into() } else { status.clone() }),
            );
            wire_ensure(&mut out, "reason", empty());
            if status == "failed" {
                wire_ensure(&mut out, "error", empty());
            } else {
                wire_ensure(&mut out, "summary", empty());
            }
        }
        _ => {}
    }
    // `time`: filter to the variant's keys, fill required `created`.
    let time_src = wire_get(src, "time").and_then(Value::as_object);
    let mut time = wire_filtered(time_src, time_allowed);
    wire_ensure(&mut time, "created", Value::from(now_ms()));
    out.insert("time".into(), Value::Object(time));
    // Nested values, only when present in the input.
    if out.contains_key("tokens") {
        let v = out.get("tokens").cloned();
        let tokens = wire_tokens(v.as_ref());
        out.insert("tokens".into(), tokens);
    }
    if out.contains_key("model") {
        let v = out.get("model").cloned().unwrap_or(Value::Null);
        let model = wire_model_ref(&v, ty == "model-switched");
        out.insert("model".into(), model);
    }
    wire_filter_nested(&mut out, "snapshot", &["start", "end", "files"]);
    if let Some(value) = out.get("output").cloned() {
        if let Some(obj) = value.as_object() {
            let mut output = wire_filtered(Some(obj), &["output", "cursor", "size", "truncated"]);
            wire_ensure(&mut output, "output", empty());
            wire_ensure(&mut output, "cursor", Value::from(0));
            wire_ensure(&mut output, "size", Value::from(0));
            wire_ensure(&mut output, "truncated", Value::Bool(false));
            out.insert("output".into(), Value::Object(output));
        }
    }
    Value::Object(out)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use std::collections::BTreeSet;

    fn keys(v: &Value) -> BTreeSet<&str> {
        v.as_object().expect("error body is an object").keys().map(String::as_str).collect()
    }

    #[test]
    fn err_body_exact_keys() {
        let v = err_body("SessionNotFoundError", "nope", vec![("sessionID", json!("ses_1"))]);
        assert_eq!(keys(&v), BTreeSet::from(["_tag", "message", "sessionID"]));
        assert_eq!(v["_tag"], "SessionNotFoundError");
        assert_eq!(v["message"], "nope");
        assert_eq!(v["sessionID"], "ses_1");
    }

    #[test]
    fn err_body_extra_cannot_shadow_tag_or_message() {
        let v = err_body(
            "SessionNotFoundError",
            "real",
            vec![
                ("_tag", json!("EvilError")),
                ("message", json!("evil")),
                ("sessionID", json!("ses_1")),
            ],
        );
        assert_eq!(keys(&v), BTreeSet::from(["_tag", "message", "sessionID"]));
        assert_eq!(v["_tag"], "SessionNotFoundError");
        assert_eq!(v["message"], "real");
    }

    #[test]
    fn err_body_multi_id() {
        let v = err_body(
            "MessageNotFoundError",
            "nope",
            vec![("sessionID", json!("ses_1")), ("messageID", json!("msg_1"))],
        );
        assert_eq!(keys(&v), BTreeSet::from(["_tag", "message", "messageID", "sessionID"]));
    }

    #[test]
    fn err_body_worktree_error_has_no_message() {
        let v = err_body(
            "WorktreeError",
            "boom",
            vec![("name", json!("WorktreeError")), ("data", json!({"message": "boom"}))],
        );
        assert_eq!(keys(&v), BTreeSet::from(["_tag", "data", "name"]));
        assert_eq!(v["_tag"], "WorktreeError");
    }

    #[test]
    fn invalid_request_exact_keys_no_kind_or_field() {
        let v = invalid_request("bad input");
        assert_eq!(keys(&v), BTreeSet::from(["_tag", "message"]));
        assert_eq!(v["_tag"], "InvalidRequestError");
        assert_eq!(v["message"], "bad input");
    }

    #[test]
    fn invalid_request_kind_payload_via_err_body() {
        let v = err_body("InvalidRequestError", "bad payload", vec![("kind", json!("Payload"))]);
        assert_eq!(keys(&v), BTreeSet::from(["_tag", "kind", "message"]));
        assert_eq!(v["kind"], "Payload");
    }

    #[test]
    fn conflict_exact_keys_no_resource() {
        let v = conflict("already exists");
        assert_eq!(keys(&v), BTreeSet::from(["_tag", "message"]));
        assert_eq!(v["_tag"], "ConflictError");
        assert_eq!(v["message"], "already exists");
    }

    #[test]
    fn not_found_session_exact_keys() {
        let v = not_found("SessionNotFoundError", "sessionID", "ses_123");
        assert_eq!(keys(&v), BTreeSet::from(["_tag", "message", "sessionID"]));
        assert_eq!(v["_tag"], "SessionNotFoundError");
        assert_eq!(v["sessionID"], "ses_123");
        assert_eq!(v["message"], "sessionID not found: ses_123");
    }

    #[test]
    fn not_found_generic_id_key() {
        let v = not_found("ShellNotFoundError", "id", "sh_1");
        assert_eq!(keys(&v), BTreeSet::from(["_tag", "id", "message"]));
        assert_eq!(v["_tag"], "ShellNotFoundError");
        assert_eq!(v["id"], "sh_1");
        assert_eq!(v["message"], "id not found: sh_1");
    }

    #[test]
    fn session_info_wire_drops_internal_keys_and_fills_required() {
        let v = session_info_wire(&json!({
            "id": "ses_1", "directory": "/tmp/proj", "role": "assistant",
            "agent": "build", "bogus": 1,
        }));
        assert_eq!(
            keys(&v),
            BTreeSet::from(["agent", "cost", "id", "location", "projectID", "time", "tokens"])
        );
        assert_eq!(v["id"], "ses_1");
        assert_eq!(v["agent"], "build");
        assert_eq!(v["projectID"], "global");
        assert_eq!(v["cost"], 0);
        assert_eq!(
            v["tokens"],
            json!({"input": 0, "output": 0, "reasoning": 0, "cache": {"read": 0, "write": 0}})
        );
        assert_eq!(keys(&v["tokens"]), BTreeSet::from(["cache", "input", "output", "reasoning"]));
        assert_eq!(keys(&v["tokens"]["cache"]), BTreeSet::from(["read", "write"]));
        assert_eq!(keys(&v["time"]), BTreeSet::from(["created", "updated"]));
        assert!(v["time"]["created"].is_number());
        assert!(v["time"]["updated"].is_number());
        // Legacy top-level `directory` dropped, salvaged into `location`.
        assert_eq!(v["location"], json!({"directory": "/tmp/proj"}));
    }

    #[test]
    fn session_info_wire_keeps_allowed_and_drops_nested_extras() {
        let v = session_info_wire(&json!({
            "id": "ses_2", "parentID": "ses_0", "projectID": "p1", "cost": 1.5,
            "tokens": {"input": 1, "output": 2, "reasoning": 3, "cache": {"read": 4, "write": 5, "extra": 9}, "extraTok": 1},
            "time": {"created": 10, "updated": 20, "busy": 30, "zzz": 1},
            "location": {"directory": "/a", "project": {"id": "p1"}},
            "title": "t", "unknown": "x",
        }));
        assert_eq!(
            keys(&v),
            BTreeSet::from(["cost", "id", "location", "parentID", "projectID", "time", "title", "tokens"])
        );
        assert_eq!(v["cost"], 1.5);
        assert_eq!(
            v["tokens"],
            json!({"input": 1, "output": 2, "reasoning": 3, "cache": {"read": 4, "write": 5}})
        );
        assert_eq!(keys(&v["tokens"]["cache"]), BTreeSet::from(["read", "write"]));
        assert_eq!(keys(&v["time"]), BTreeSet::from(["busy", "created", "updated"]));
        assert_eq!(v["time"]["created"], 10);
        assert_eq!(v["time"]["updated"], 20);
        assert_eq!(keys(&v["location"]), BTreeSet::from(["directory"]));
        assert_eq!(v["location"]["directory"], "/a");
    }

    #[test]
    fn session_info_wire_non_object_gets_only_required_keys() {
        let v = session_info_wire(&Value::Null);
        assert_eq!(keys(&v), BTreeSet::from(["cost", "id", "location", "projectID", "time", "tokens"]));
        assert_eq!(v["id"], "");
        assert_eq!(v["location"], json!({"directory": ""}));
    }

    #[test]
    fn message_wire_user_exact_keys() {
        let v = message_wire(&json!({
            "id": "msg_1", "role": "user", "sessionID": "ses_1", "type": "user",
            "text": "hi", "time": {"created": 5, "completed": 9},
            "content": [{"type": "text", "text": "hi"}], "bogus": 1,
        }));
        assert_eq!(keys(&v), BTreeSet::from(["id", "text", "time", "type"]));
        assert_eq!(v["text"], "hi");
        assert_eq!(v["type"], "user");
        // User `time` allows only `created` upstream.
        assert_eq!(keys(&v["time"]), BTreeSet::from(["created"]));
        assert_eq!(v["time"]["created"], 5);
    }

    #[test]
    fn message_wire_user_fills_missing_required() {
        let v = message_wire(&json!({"type": "user", "role": "user", "extra": 1}));
        assert_eq!(keys(&v), BTreeSet::from(["id", "text", "time", "type"]));
        assert_eq!(v["id"], "");
        assert_eq!(v["text"], "");
        assert_eq!(keys(&v["time"]), BTreeSet::from(["created"]));
        assert!(v["time"]["created"].is_number());
    }

    #[test]
    fn message_wire_assistant_exact_keys_without_agent_model() {
        let v = message_wire(&json!({
            "id": "msg_2", "role": "assistant", "sessionID": "ses_1", "type": "assistant",
            "time": {"created": 7, "completed": 8},
            "content": [{"type": "text", "text": "yo"}], "finish": "stop", "bogus": 2,
        }));
        // Per task spec `agent`/`model` stay optional (not synthesized).
        assert_eq!(keys(&v), BTreeSet::from(["content", "finish", "id", "time", "type"]));
        assert_eq!(v["finish"], "stop");
        assert_eq!(keys(&v["time"]), BTreeSet::from(["completed", "created"]));
    }

    #[test]
    fn message_wire_assistant_fills_content_and_filters_nested() {
        let v = message_wire(&json!({
            "type": "assistant", "agent": "build",
            "model": {"id": "m", "providerID": "p", "variant": "v", "extra": 1},
            "tokens": {"input": 1, "extra": 2},
        }));
        assert_eq!(
            keys(&v),
            BTreeSet::from(["agent", "content", "id", "model", "time", "tokens", "type"])
        );
        assert_eq!(v["content"], json!([]));
        assert_eq!(keys(&v["model"]), BTreeSet::from(["id", "providerID", "variant"]));
        assert_eq!(
            v["tokens"],
            json!({"input": 1, "output": 0, "reasoning": 0, "cache": {"read": 0, "write": 0}})
        );
        assert_eq!(keys(&v["tokens"]["cache"]), BTreeSet::from(["read", "write"]));
    }

    #[test]
    fn message_wire_type_derived_from_role_and_role_dropped() {
        let v = message_wire(&json!({"role": "assistant", "sessionID": "ses_1", "content": []}));
        assert_eq!(keys(&v), BTreeSet::from(["content", "id", "time", "type"]));
        assert_eq!(v["type"], "assistant");
    }
}
