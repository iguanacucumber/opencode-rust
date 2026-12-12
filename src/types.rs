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
}
