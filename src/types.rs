use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::BTreeMap;
use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;

pub type BoxStream = Pin<Box<dyn futures_util::Stream<Item = anyhow::Result<StreamEvent>> + Send>>;

/// Read an environment variable using its official `OPENCODE_*` name first,
/// falling back to the legacy `OPENCODE_RUST_*` name. Pass the legacy name
/// (for example `OPENCODE_RUST_PORT`): the helper checks `OPENCODE_PORT`
/// before the legacy key, so existing deployments keep working while new
/// ones can use drop-in OpenCode environment names.
pub fn env_var_compat(legacy_name: &str) -> Result<String, std::env::VarError> {
    if let Some(rest) = legacy_name.strip_prefix("OPENCODE_RUST_") {
        let official = format!("OPENCODE_{rest}");
        if let Ok(value) = std::env::var(&official) {
            return Ok(value);
        }
    }
    std::env::var(legacy_name)
}

/// `var_os` counterpart of [`env_var_compat`].
pub fn env_var_os_compat(legacy_name: &str) -> Option<std::ffi::OsString> {
    if let Some(rest) = legacy_name.strip_prefix("OPENCODE_RUST_") {
        let official = format!("OPENCODE_{rest}");
        if let Some(value) = std::env::var_os(&official) {
            return Some(value);
        }
    }
    std::env::var_os(legacy_name)
}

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
    /// Optional wire encoding of the tool's single required string field
    /// (`{type: "lark", grammar}` / `text` / `regex`), matching upstream
    /// `Tool.Freeform`. Execution and internal call inputs stay JSON objects.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub freeform: Option<Value>,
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

/// Decoded transcription request passed to a provider adapter.
#[derive(Debug, Clone, Default)]
pub struct TranscriptionInput {
    pub audio: Vec<u8>,
    pub mime: String,
    pub language: Option<String>,
    pub prompt: Option<String>,
    pub timestamps: Option<String>,
}

/// One timed transcript span or word.
#[derive(Debug, Clone, PartialEq)]
pub struct TranscriptionTiming {
    pub text: String,
    pub start_seconds: f64,
    pub end_seconds: f64,
}

/// Normalized provider transcription result (`Generate.TranscriptionResult`).
#[derive(Debug, Clone, Default, PartialEq)]
pub struct TranscriptionOutput {
    pub text: String,
    pub language: Option<String>,
    pub duration: Option<f64>,
    pub segments: Option<Vec<TranscriptionTiming>>,
    pub words: Option<Vec<TranscriptionTiming>>,
    pub tokens: Option<Value>,
    pub native: Option<Value>,
}

/// Decoded speech request passed to a provider adapter.
#[derive(Debug, Clone, Default)]
pub struct SpeechInput {
    pub text: String,
    pub voice: Option<String>,
    pub format: Option<String>,
    pub speed: Option<f64>,
    pub language: Option<String>,
    pub instructions: Option<String>,
}

pub trait Provider: Send + Sync {
    fn id(&self) -> &str;
    /// Stream a chat completion. `trace_headers` carries inbound W3C
    /// trace-context pairs (see `providers::traceparent_headers`) to
    /// echo on the outbound request; empty means no trace context.
    /// Implementations must deduplicate against any per-model headers
    /// they also send (case-insensitive) so a name is not sent twice.
    fn stream_chat<'a>(
        &'a self,
        model: &'a ModelInfo,
        messages: &'a [ChatMessage],
        tools: &'a [ToolDef],
        session_id: &'a str,
        trace_headers: &'a [(String, String)],
    ) -> Pin<Box<dyn Future<Output = anyhow::Result<BoxStream>> + Send + 'a>>;

    /// Owned-message variant used by production call paths so providers can
    /// release the materialized transcript before serializing/sending the
    /// request body. Defaults to borrowing through `stream_chat` for simple
    /// test providers.
    fn stream_chat_owned<'a>(
        &'a self,
        model: &'a ModelInfo,
        messages: Vec<ChatMessage>,
        tools: &'a [ToolDef],
        session_id: &'a str,
        trace_headers: &'a [(String, String)],
    ) -> Pin<Box<dyn Future<Output = anyhow::Result<BoxStream>> + Send + 'a>> {
        Box::pin(async move { self.stream_chat(model, &messages, tools, session_id, trace_headers).await })
    }

    /// Owned-message variant carrying stable per-message cache keys and the
    /// session cache epoch. Providers may reuse previously lowered/serialized
    /// wire fragments for unchanged message prefixes; the default ignores the
    /// hints and forwards to [`Provider::stream_chat_owned`].
    fn stream_chat_cached<'a>(
        &'a self,
        model: &'a ModelInfo,
        messages: Vec<Arc<ChatMessage>>,
        message_keys: &'a [u64],
        cache_epoch: u64,
        tools: &'a [ToolDef],
        session_id: &'a str,
        trace_headers: &'a [(String, String)],
    ) -> Pin<Box<dyn Future<Output = anyhow::Result<BoxStream>> + Send + 'a>> {
        let owned = messages.into_iter().map(|message| (*message).clone()).collect();
        let _ = (message_keys, cache_epoch);
        self.stream_chat_owned(model, owned, tools, session_id, trace_headers)
    }

    /// Transcribe audio with a transcription model. Providers that do not
    /// implement the media API fail with a provider error.
    fn transcribe<'a>(
        &'a self,
        model: &'a ModelInfo,
        input: TranscriptionInput,
    ) -> Pin<Box<dyn Future<Output = anyhow::Result<TranscriptionOutput>> + Send + 'a>> {
        let provider = self.id().to_owned();
        let model_id = model.model_id.clone();
        Box::pin(async move {
            let _ = (model, input);
            anyhow::bail!("provider {provider} does not support transcription for {model_id}")
        })
    }

    /// Synthesize speech with a speech model.
    fn speech<'a>(
        &'a self,
        model: &'a ModelInfo,
        input: SpeechInput,
    ) -> Pin<Box<dyn Future<Output = anyhow::Result<Vec<u8>>> + Send + 'a>> {
        let provider = self.id().to_owned();
        let model_id = model.model_id.clone();
        Box::pin(async move {
            let _ = (model, input);
            anyhow::bail!("provider {provider} does not support speech for {model_id}")
        })
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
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
    pub settings: Arc<Value>,
    #[serde(default)]
    pub headers: Arc<BTreeMap<String, String>>,
    #[serde(default)]
    pub capabilities: Arc<Value>,
    #[serde(default)]
    pub variants: Arc<[Value]>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cost: Option<Arc<Value>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub limit: Option<Arc<Value>>,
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
    #[serde(default, skip_serializing_if = "is_empty_json_object")]
    pub settings: Value,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub headers: BTreeMap<String, String>,
}

fn is_empty_json_object(value: &Value) -> bool {
    value.as_object().is_some_and(|object| object.is_empty())
}

#[derive(Debug, Clone, Serialize)]
#[allow(dead_code)]
pub struct Location {
    pub directory: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub project: Option<Value>,
}

#[derive(Debug, Clone, Serialize)]
#[allow(dead_code)]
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

struct UrandomSource {
    file: Option<std::fs::File>,
    buf: [u8; 1024],
    pos: usize,
    len: usize,
}

/// Fill `buf` from one process-wide `/dev/urandom` handle. Returns false
/// when the device cannot be opened/read (callers keep their fallback).
/// The handle is drained through an in-memory buffer so ID generation does
/// not pay a mutex acquisition + syscall for every 14–16 byte suffix.
pub(crate) fn read_urandom(buf: &mut [u8]) -> bool {
    use std::io::Read as _;
    use std::sync::Mutex;
    static URANDOM: std::sync::OnceLock<Mutex<UrandomSource>> = std::sync::OnceLock::new();
    let handle = URANDOM.get_or_init(|| {
        Mutex::new(UrandomSource {
            file: std::fs::File::open("/dev/urandom").ok(),
            buf: [0u8; 1024],
            pos: 0,
            len: 0,
        })
    });
    let mut guard = handle.lock().unwrap_or_else(|err| err.into_inner());
    let state = &mut *guard;
    let Some(file) = state.file.as_mut() else {
        return false;
    };
    let capacity = state.buf.len();
    if buf.len() > capacity {
        return file.read_exact(buf).is_ok();
    }
    if state.len - state.pos < buf.len() {
        if file.read_exact(&mut state.buf).is_err() {
            state.pos = 0;
            state.len = 0;
            return false;
        }
        state.pos = 0;
        state.len = capacity;
    }
    let pos = state.pos;
    let end = pos + buf.len();
    buf.copy_from_slice(&state.buf[pos..end]);
    state.pos = end;
    true
}

/// Upstream `packages/schema/src/identifier.ts`: 12 lowercase hex timestamp/counter chars + 14 charset chars.
static ID_STATE: std::sync::Mutex<(u64, u64, u64)> = std::sync::Mutex::new((0, 0, 0));

fn identifier_random_suffix() -> String {
    const CHARS: &[u8] = b"0123456789ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz";
    let mut bytes = [0u8; 14];
    if !read_urandom(&mut bytes) {
        use std::sync::atomic::{AtomicU64, Ordering};
        static FALLBACK: AtomicU64 = AtomicU64::new(0x243f_6a88_85a3_08d3);
        let mut value = FALLBACK.fetch_add(0x9e37_79b9_7f4a_7c15, Ordering::Relaxed);
        for chunk in bytes.chunks_mut(8) {
            value = value.wrapping_add(0x9e37_79b9_7f4a_7c15);
            let mut z = value;
            z = (z ^ (z >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
            z = (z ^ (z >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
            z ^= z >> 31;
            chunk.copy_from_slice(&z.to_le_bytes()[..chunk.len()]);
        }
    }
    bytes.iter().map(|byte| CHARS[usize::from(*byte) % 62] as char).collect()
}

/// Upstream `Identifier.create(descending, timestamp)`.
pub(crate) fn identifier_create(descending: bool, timestamp: i64) -> String {
    let timestamp = u64::try_from(timestamp).unwrap_or(0);
    let mut state = ID_STATE.lock().unwrap_or_else(|error| error.into_inner());
    let (last_timestamp, last_time, counter) = &mut *state;
    if timestamp < *last_timestamp || timestamp > *last_time {
        *last_time = timestamp;
        *counter = 0;
    }
    *last_timestamp = timestamp;
    if *counter == 0xfff {
        *last_time += 1;
        *counter = 0;
    }
    *counter += 1;
    let current = last_time.wrapping_mul(0x1000).wrapping_add(*counter);
    let value = if descending { !current } else { current } & 0xffff_ffff_ffff;
    format!("{value:012x}{}", identifier_random_suffix())
}

pub(crate) fn ascending_id() -> String {
    identifier_create(false, now_ms())
}

pub(crate) fn descending_id() -> String {
    identifier_create(true, now_ms())
}

/// Upstream-style id: `<prefix>_<26 chars: timestamp/counter + random>`.
pub fn gen_id(prefix: &str) -> String {
    let id = match prefix {
        "ses" | "b" | "blob" | "v" | "video" => descending_id(),
        _ => ascending_id(),
    };
    format!("{prefix}_{id}")
}

/// Lowercase RFC 4122 version 4 UUID (upstream `crypto.randomUUID`): scratch
/// project directories use one as the folder name and project id suffix.
pub(crate) fn gen_uuid_v4() -> String {
    let mut bytes = [0u8; 16];
    if !read_urandom(&mut bytes) {
        let seed = (now_ms() as u128) ^ ((std::process::id() as u128) << 32);
        bytes = seed.to_le_bytes();
    }
    bytes[6] = (bytes[6] & 0x0f) | 0x40;
    bytes[8] = (bytes[8] & 0x3f) | 0x80;
    let hex: String = bytes.iter().map(|b| format!("{b:02x}")).collect();
    format!("{}-{}-{}-{}-{}", &hex[0..8], &hex[8..12], &hex[12..16], &hex[16..20], &hex[20..32])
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
    if tag == "UnknownError" && !map.contains_key("ref") {
        map.insert("ref".into(), Value::String(error_ref()));
    }
    Value::Object(map)
}

/// Upstream error reference: `err_` + 8 lowercase hex digits
/// (`^err_[0-9a-f]{8}$`), minted by `failedMessageDecode`
/// (`handlers/session-error.ts`). Randomness mirrors [`gen_id`]
/// (`/dev/urandom` bytes mixed with time + a process counter); only the
/// low 32 bits are rendered. [`err_body`]'s auto-`ref` for
/// `UnknownError` uses this, as do explicit-ref call sites.
pub fn error_ref() -> String {
    use std::sync::atomic::{AtomicU64, Ordering};
    static CTR: AtomicU64 = AtomicU64::new(0);
    let c = CTR.fetch_add(1, Ordering::Relaxed);
    let mut buf = [0u8; 4];
    let _ = read_urandom(&mut buf);
    let mix = buf.iter().fold(now_ms() as u64 ^ c.wrapping_mul(0x9e3779b97f4a7c15), |a, b| {
        a.wrapping_mul(1099511628211) ^ (*b as u64)
    });
    format!("err_{:08x}", (mix & 0xffff_ffff) as u32)
}

/// Upstream storage-failure message for a SQLite primary result
/// code (upstream `packages/core/src/database/storage-failure.ts`;
/// see `docs/r27-defect.md` §1). Extended codes are masked with
/// `& 0xff`, mirroring upstream: e.g. `SQLITE_BUSY_SNAPSHOT`
/// (`5 | (5 << 8)`) still maps via primary code 5. Codes with no
/// upstream storage message return `None` (callers fall back to the
/// raw message).
pub fn storage_failure_message_for_code(code: i32) -> Option<&'static str> {
    match code & 0xff {
        5 | 6 => Some("Storage is in use by another process"),
        8 => Some("Storage is read-only"),
        10 => Some("Storage couldn't be read or written"),
        11 | 26 => Some("Storage is damaged"),
        13 => Some("Storage is full"),
        14 => Some("Storage couldn't be opened"),
        _ => None,
    }
}

/// Same mapping keyed by rusqlite's typed primary code
/// (`rusqlite::Error::sqlite_error_code`, which already reports the
/// primary code). Single table in
/// [`storage_failure_message_for_code`]; this only translates the
/// enum variant to its primary code.
pub fn storage_failure_message(code: rusqlite::ErrorCode) -> Option<&'static str> {
    use rusqlite::ErrorCode::*;
    let primary = match code {
        DatabaseBusy => 5,
        DatabaseLocked => 6,
        ReadOnly => 8,
        SystemIoFailure => 10,
        DatabaseCorrupt => 11,
        DiskFull => 13,
        CannotOpen => 14,
        NotADatabase => 26,
        _ => return None,
    };
    storage_failure_message_for_code(primary)
}

/// `true` iff the (extended-masked) primary code is a *permanent*
/// storage failure — `13 FULL`, `8 READONLY`, `11 CORRUPT`,
/// `26 NOTADB`, `14 CANTOPEN` (r43 propagation table). Retrying the
/// same write without operator/storage intervention cannot succeed,
/// so synchronous HTTP sites propagate these as the typed
/// `500 UnknownError` defect. See `session::storage_permanent_error`
/// for the per-site table.
pub fn is_permanent_storage_code(code: i32) -> bool {
    matches!(code & 0xff, 13 | 8 | 11 | 26 | 14)
}

/// `true` iff the (extended-masked) primary code is *transient* —
/// `5 BUSY`, `6 LOCKED`, `10 IOERR` (r43). Memory-first synchronous
/// sites swallow these (log-and-continue) rather than flipping a
/// request whose in-memory state is already coherent to a 500.
pub fn is_transient_storage_code(code: i32) -> bool {
    matches!(code & 0xff, 5 | 6 | 10)
}

/// Log class for a primary storage code: `"permanent"`, `"transient"`
/// or `"other"` (`None`/unmapped). For structured failure logs that
/// must carry the code/class without leaking raw error payloads
/// (e.g. `session::record_event`).
pub fn storage_code_class(code: Option<i32>) -> &'static str {
    match code {
        Some(c) if is_permanent_storage_code(c) => "permanent",
        Some(c) if is_transient_storage_code(c) => "transient",
        _ => "other",
    }
}

/// Map a propagating DB/storage error's text to the upstream
/// storage-failure message. This is the *text fallback* for errors
/// that have already been stringified and lost their typed code
/// (e.g. a session-layer `SessionError::Storage(String)` chain): canonical
/// rusqlite/sqlite3 message texts are matched per primary code —
/// `13 "database or disk is full"`, `5/6 "database (table) is
/// locked"`, `8 "attempt to write a readonly database"`,
/// `10 "disk I/O error"`, `11 "database disk image is malformed"`,
/// `26 "file is not a database"`, `14 "unable to open database
/// file"`. All other messages pass through unchanged. Prefer the
/// typed [`db_error_message_for_anyhow`] wherever the original
/// error value is still available. Swallowed write sites
/// (log-only) must not use this.
pub fn db_error_message(message: &str) -> String {
    if message.contains("database or disk is full") {
        "Storage is full".to_string()
    } else if message.contains("database table is locked") || message.contains("database is locked") {
        "Storage is in use by another process".to_string()
    } else if message.contains("attempt to write a readonly database") {
        "Storage is read-only".to_string()
    } else if message.contains("disk I/O error") {
        "Storage couldn't be read or written".to_string()
    } else if message.contains("database disk image is malformed") || message.contains("file is not a database") {
        "Storage is damaged".to_string()
    } else if message.contains("unable to open database file") {
        "Storage couldn't be opened".to_string()
    } else {
        message.to_string()
    }
}

/// Typed variant of [`db_error_message`]: walk the anyhow chain for
/// a `rusqlite::Error` and map its primary code
/// (`sqlite_error_code`) via [`storage_failure_message`]. Falls
/// back to the text mapping over the rendered chain
/// (`{err:#}`) when no cause carries a mapped code (stringified
/// errors, non-DB errors).
pub fn db_error_message_for_anyhow(err: &anyhow::Error) -> String {
    for cause in err.chain() {
        if let Some(re) = cause.downcast_ref::<rusqlite::Error>() {
            if let Some(mapped) = re.sqlite_error_code().and_then(storage_failure_message) {
                return mapped.to_string();
            }
        }
    }
    db_error_message(&format!("{err:#}"))
}

/// Typed `500 UnknownError` body for a propagating DB/storage
/// error value; see [`db_error_message_for_anyhow`].
pub fn db_error_body_for_anyhow(err: &anyhow::Error) -> Value {
    err_body("UnknownError", &db_error_message_for_anyhow(err), vec![])
}

/// `500 UnknownError` body for a propagating DB/storage error:
/// `{_tag, message: db_error_message(message), ref}` (auto-`ref`
/// via [`err_body`]). Use at propagating DB error mappings only
/// (e.g. session import), never at swallowed log-only write sites.
pub fn db_error_body(message: &str) -> Value {
    err_body("UnknownError", &db_error_message(message), vec![])
}

/// Code-aware variant of [`db_error_body`]: a recognised primary
/// code (`storage_failure_message_for_code`, extended masked) wins
/// over the text fallback; unknown/`None` codes fall back to
/// [`db_error_message`]. For callers that preserved the typed code
/// (e.g. `storage::ImportError::Storage { code, .. }`).
pub fn db_error_body_for_code(message: &str, code: Option<i32>) -> Value {
    if let Some(mapped) = code.and_then(storage_failure_message_for_code) {
        return err_body("UnknownError", mapped, vec![]);
    }
    db_error_body(message)
}

/// `failedMessageDecode` response body (upstream
/// `handlers/session-error.ts`): exactly
/// `{_tag: "UnknownError", message, ref}`. `session_id`/`message_id` are
/// NOT wire fields — upstream carries them only in the log annotation
/// (`session::log_message_decode_failure`) — so they are accepted for
/// call-site context (same values logged) and deliberately not emitted.
/// `ref_id` should come from [`error_ref`] and match the logged `ref`.
pub fn message_decode_error_body(ref_id: &str, _session_id: &str, _message_id: &str) -> Value {
    err_body(
        "UnknownError",
        "Unexpected server error. Check server logs for details.",
        vec![("ref", Value::String(ref_id.into()))],
    )
}

/// `400 InvalidRequestErrorEncoded`: exactly `{_tag, message}`. Optional
/// `kind`/`field` are omitted (absent optionals are omitted, not `null`);
/// for `kind: "Payload"` pass `("kind", json!("Payload"))` via `err_body`.
pub fn invalid_request(message: &str) -> Value {
    err_body("InvalidRequestError", message, Vec::new())
}

/// `409 ConflictErrorEncoded`: exactly `{_tag, message}`; the optional
/// `resource` field is omitted (use `err_body` if one is ever required).
#[allow(dead_code)]
pub fn conflict(message: &str) -> Value {
    err_body("ConflictError", message, Vec::new())
}

/// Single-string-id `*NotFoundError` body `{_tag, <id_key>, message}`, with
/// synthesized message `"<id_key> not found: <id>"`. Multi-id errors
/// (`MessageNotFoundError`, `ModelNotFoundError`, `Integration*NotFoundError`)
/// and `LocationNotFoundError` (`location` is an object) need `err_body`.
/// Where an exact upstream message is asserted, use `err_body` with it.
pub fn not_found(tag: &str, id_key: &str, id: &str) -> Value {
    // Upstream SessionNotFoundError message is "Session not found: {id}",
    // not "{id_key} not found: {id}" (handlers/session-error).
    let message = if tag == "SessionNotFoundError" {
        format!("Session not found: {id}")
    } else {
        format!("{id_key} not found: {id}")
    };
    err_body(tag, &message, vec![(id_key, Value::String(id.into()))])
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
    if let Some(metadata) = out.get("metadata").cloned() {
        match crate::session::side::public_metadata(&metadata) {
            Some(public) => {
                out.insert("metadata".into(), public);
            }
            None => {
                out.remove("metadata");
            }
        }
    }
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

/// Stamp `time.busy` / `time.idle` on a session-info object in place.
///
/// Upstream semantics (verified in `/tmp/opencode/upstream`):
/// `Session.Info.time` (`packages/schema/src/session.ts:46-55`) — `busy` =
/// start of most recent execution (previous `idle` kept while it runs),
/// `idle` = end of most recent completed execution, `viewed` = optional
/// monotone watermark. `packages/core/src/session/projector.ts`:
/// `Execution.Started` sets `time_busy = event.created` and leaves
/// `time_updated` untouched (1121-1125); terminal
/// Succeeded/Failed/Interrupted (except shutdown-interrupted) go through
/// `projectIdle`/`terminalSummary` (865-901) — `time_idle` = terminal time
/// forced to advance past the previous idle (at least +1ms, so unread
/// `idle > viewed` stays strict), and `time_busy` is *not* removed: it is
/// clamped to `min(busy, terminal)` unless a newer start (`busy > idle`)
/// is still running. Running is therefore derived as
/// `busy.is_some() && (idle.is_none() || busy > idle)`
/// (`session/compaction-subagents.ts:99`, `plugin/provider/opencode-watches.ts:162`);
/// unread as `idle.is_some() && (viewed.is_none() || idle > viewed)`
/// (tui `session-tabs.tsx`), with `viewed` only ever advancing via
/// `Session.view` (projector 1054-1062). No terminal: `idle` = null and
/// `busy` kept iff running.
///
/// This helper's contract deliberately differs in two ways: on idle it
/// *removes* `busy` (absent == not running here, instead of upstream's
/// retained start time) and stamps wall-clock `now_ms()` (instead of the
/// terminal message time). While busy it preserves any previous `idle`
/// (upstream), so `busy > idle` also holds. `time.updated` is never
/// touched (upstream Started/terminal/Viewed all leave it unchanged);
/// `session_info_wire` fills `created`/`updated` if absent.
///
/// `busy=true`: sets `time.busy = now`.
/// `busy=false` (idle transition): removes `time.busy` and sets
/// `time.idle = now` — but only if a busy stamp was present or no idle is
/// recorded yet, so a repeated idle call does not bump `idle`. Missing or
/// non-object `info`/`time` is (re)created as an object.
#[allow(dead_code)]
pub fn touch_session_times(info: &mut Value, busy: bool) {
    if !info.is_object() {
        *info = Value::Object(serde_json::Map::new());
    }
    let obj = info.as_object_mut().expect("info just ensured object");
    if !matches!(obj.get("time"), Some(Value::Object(_))) {
        obj.insert("time".into(), Value::Object(serde_json::Map::new()));
    }
    let time = obj
        .get_mut("time")
        .and_then(Value::as_object_mut)
        .expect("time just ensured object");
    let now = now_ms();
    if busy {
        time.insert("busy".into(), Value::from(now));
    } else {
        let was_busy = matches!(time.get("busy"), Some(v) if !v.is_null());
        time.remove("busy");
        let has_idle = matches!(time.get("idle"), Some(v) if !v.is_null());
        if was_busy || !has_idle {
            time.insert("idle".into(), Value::from(now));
        }
    }
}

/// `Session.Message.Assistant.Text` (`AssistantContent` variant, openapi
/// `Session.Message.Assistant.Text_1`): required `type`/`text`, no other
/// keys emitted (`native` is optional upstream and omitted).
#[allow(dead_code)]
pub fn text_part(text: &str) -> Value {
    serde_json::json!({"type": "text", "text": text})
}

/// `Session.Message.Assistant.Reasoning` (openapi
/// `Session.Message.Assistant.Reasoning_1`): required `type`/`text`;
/// optional `native`/`time{created}` are omitted.
#[allow(dead_code)]
pub fn reasoning_part(text: &str) -> Value {
    serde_json::json!({"type": "reasoning", "text": text})
}

/// `Session.Message.Assistant.Tool` (openapi
/// `Session.Message.Assistant.Tool_1`): required
/// `type`/`id`/`name`/`state`/`time{created}`; `executed`/`native` omitted.
/// There is no top-level `input` upstream — input lives in
/// `state.input` (object, except `streaming` where it is a string).
///
/// `state` is a full ToolState object
/// (`{status: "streaming"|"running"|"completed"|"error", ...}`) or a bare
/// status string shorthand. Normalization: a missing/null `status`
/// defaults to `"running"`; a missing/null `state.input` is filled from
/// `input` (stringified for `streaming`, verbatim otherwise) while a
/// present `state.input` wins over `input`; `running` gains `metadata: {}`
/// if absent. `completed` (`content`/`metadata`) and `error` (`error`)
/// fields are caller-supplied via `state` and are not fabricated.
/// `time.created` is stamped with `now_ms()`.
#[allow(dead_code)]
pub fn tool_part(id: &str, name: &str, input: Value, state: Value) -> Value {
    fn streaming_input(v: Value) -> Value {
        match v {
            Value::String(_) => v,
            other => Value::String(other.to_string()),
        }
    }
    fn has_non_null(map: &serde_json::Map<String, Value>, key: &str) -> bool {
        matches!(map.get(key), Some(v) if !v.is_null())
    }
    let fallback_input = input.clone();
    let mut state_map = match state {
        Value::Object(map) => map,
        Value::String(status) => {
            let mut map = serde_json::Map::new();
            let effective_input = if status == "streaming" { streaming_input(input) } else { input };
            map.insert("status".into(), Value::String(status.clone()));
            map.insert("input".into(), effective_input);
            if status == "running" {
                map.insert("metadata".into(), Value::Object(serde_json::Map::new()));
            }
            map
        }
        _ => {
            let mut map = serde_json::Map::new();
            map.insert("status".into(), Value::String("running".into()));
            map.insert(
                "input".into(),
                if input.is_object() {
                    input
                } else {
                    Value::Object(serde_json::Map::new())
                },
            );
            map.insert("metadata".into(), Value::Object(serde_json::Map::new()));
            map
        }
    };
    if !has_non_null(&state_map, "status") {
        state_map.insert("status".into(), Value::String("running".into()));
    }
    let status = state_map.get("status").and_then(Value::as_str).unwrap_or("running").to_string();
    if !has_non_null(&state_map, "input") {
        let effective_input = if status == "streaming" {
            streaming_input(fallback_input)
        } else {
            fallback_input
        };
        state_map.insert("input".into(), effective_input);
    }
    if status == "running" && !has_non_null(&state_map, "metadata") {
        state_map.insert("metadata".into(), Value::Object(serde_json::Map::new()));
    }
    serde_json::json!({
        "type": "tool",
        "id": id,
        "name": name,
        "state": Value::Object(state_map),
        "time": {"created": now_ms()},
    })
}

/// `Session.Inbox.User` (the user variant of `Session.Inbox.Info`, openapi
/// `additionalProperties: false`): required `id`, `sessionID`, `time{created}`,
/// `type: "user"`, `payload`, `delivery`. `payload` is the minimal
/// `Session.Inbox.UserPayload` — required `text` only; optional
/// `agents`/`files`/`metadata`/`skills` are omitted. `delivery` is the
/// `Session.Inbox.Delivery` enum (`"steer"` | `"queue"`), emitted verbatim.
#[allow(dead_code)]
pub fn inbox_user_wire(id: &str, session_id: &str, text: &str, delivery: &str, created: i64) -> Value {
    serde_json::json!({
        "id": id,
        "sessionID": session_id,
        "time": {"created": created},
        "type": "user",
        "payload": {"text": text},
        "delivery": delivery,
    })
}

/// `Session.Inbox.Item` (generic): every variant requires only
/// `type`, `payload`, `delivery` (`additionalProperties: false`) — unlike
/// `Session.Inbox.Info` there is no `id`/`sessionID`/`time`. `kind` becomes
/// `type` verbatim (upstream: `"user"` | `"synthetic"` | `"compaction"` |
/// `"move"`); `payload` is emitted verbatim against the per-kind payload
/// schema (`UserPayload`/`SyntheticPayload`: required `text`;
/// `CompactionPayload`: any non-null; `MovePayload{_1}`: required
/// `projectID` + `location`, optional `subpath`).
#[allow(dead_code)]
pub fn inbox_item_wire(kind: &str, payload: Value, delivery: &str) -> Value {
    serde_json::json!({"type": kind, "payload": payload, "delivery": delivery})
}

/// `Session.Revert` (`additionalProperties: false`): required `messageID`
/// only; optional `files` (`FileDiff.Info[]`), `partID` (string), and
/// `snapshot` (`Snapshot.ID`). There is no `type` enum and no `state` key,
/// so `state` is accepted for call-site compatibility but intentionally not
/// emitted, and the optional fields are omitted (never fabricated).
#[allow(dead_code)]
pub fn revert_wire(state: &str, message_id: &str) -> Value {
    let _ = state;
    serde_json::json!({"messageID": message_id})
}

/// `Permission.Request` (`additionalProperties: false`): required `id`
/// (`Permission.ID`, e.g. a `per_...` id), `sessionID`, `action`,
/// `resources` (string array); optional `message`, `metadata` (object),
/// `save` (string array), `source` (`Permission.Source`:
/// `{type: "tool", messageID, id}`). This matches the inline entry built in
/// `routes_misc::permission_create` (`save`/`metadata` always present,
/// `source`/`message` only when supplied), except that helper also copies an
/// optional `agent`, which the schema does not allow — it is not emitted
/// here. `effect` is likewise absent: it appears only in the create
/// response (`{id, effect}`), not in the stored request. `source` is
/// emitted only when `Some` and non-null; `resources`/`save`/`metadata` are
/// emitted verbatim (callers pass `[]`/`{}` for the routes_misc defaults).
#[allow(dead_code)]
pub fn permission_request_wire(
    id: &str,
    session_id: &str,
    action: &str,
    resources: Value,
    save: Value,
    metadata: Value,
    source: Option<Value>,
    message: Option<&str>,
) -> Value {
    let mut map = serde_json::Map::new();
    map.insert("id".into(), Value::String(id.into()));
    map.insert("sessionID".into(), Value::String(session_id.into()));
    map.insert("action".into(), Value::String(action.into()));
    map.insert("resources".into(), resources);
    map.insert("save".into(), save);
    map.insert("metadata".into(), metadata);
    if let Some(source) = source.filter(|v| !v.is_null()) {
        map.insert("source".into(), source);
    }
    if let Some(message) = message {
        map.insert("message".into(), Value::String(message.into()));
    }
    Value::Object(map)
}

/// Integer count from a `by_type` stats bag (`stats_wire`): first present
/// numeric key wins, clamped to the spec minimum of 0.
#[allow(dead_code)]
fn stats_count(by_type: &Value, keys: &[&str]) -> i64 {
    let src = by_type.as_object();
    for key in keys {
        if let Some(value) = wire_get(src, key) {
            let n = value
                .as_i64()
                .or_else(|| value.as_u64().and_then(|v| i64::try_from(v).ok()))
                .or_else(|| value.as_f64().map(|v| v as i64))
                .unwrap_or(0);
            return n.max(0);
        }
    }
    0
}

/// `SessionStats.Tools` union: `{mode: "none"}` |
/// `{mode: "summary", totals}` | `{mode: "detail", totals, usage}`.
/// A caller-supplied object in `by_type["tools"]` is filtered to its mode's
/// keys with required totals/usage fields filled; anything else (absent,
/// non-object, unknown mode) degrades to the minimal valid `{"mode": "none"}`.
#[allow(dead_code)]
fn wire_stats_tools(by_type: &Value) -> Value {
    let src = wire_get(by_type.as_object(), "tools").and_then(Value::as_object);
    let mode = wire_get(src, "mode").and_then(Value::as_str).unwrap_or("");
    let totals_src = wire_get(src, "totals").and_then(Value::as_object);
    let totals = || {
        let mut totals = wire_filtered(totals_src, &["calls", "succeeded", "failed", "unfinished"]);
        for key in ["calls", "succeeded", "failed", "unfinished"] {
            wire_ensure(&mut totals, key, Value::from(0));
        }
        Value::Object(totals)
    };
    match mode {
        "summary" => serde_json::json!({"mode": "summary", "totals": totals()}),
        "detail" => {
            let usage_src = wire_get(src, "usage").and_then(Value::as_array);
            let usage: Vec<Value> = usage_src
                .map(|items| {
                    items
                        .iter()
                        .map(|item| {
                            let item_src = item.as_object();
                            let mut usage = wire_filtered(item_src, &["name", "calls", "succeeded", "failed", "unfinished", "durationP50"]);
                            wire_ensure(&mut usage, "name", Value::String(String::new()));
                            for key in ["calls", "succeeded", "failed", "unfinished"] {
                                wire_ensure(&mut usage, key, Value::from(0));
                            }
                            Value::Object(usage)
                        })
                        .collect()
                })
                .unwrap_or_default();
            serde_json::json!({"mode": "detail", "totals": totals(), "usage": usage})
        }
        _ => serde_json::json!({"mode": "none"}),
    }
}

/// Wire shape for upstream `SessionStats.Info` (`additionalProperties: false`,
/// verified in `docs/spec/openapi.json`). All 12 keys are required and always
/// emitted: `range{from,to}, sessions, subagents, prompts, steps, tokens,
/// cost, tools, activeDays, streak, activity, models`.
///
/// Argument mapping (the spec has no `sessionID`/`total`/`byType` keys):
/// `session_id` is accepted for call-site compatibility but not emitted (the
/// stats endpoint is aggregate, not per-session — cf. `revert_wire`'s
/// dropped `state`); `total` becomes `sessions`; `by_type` is a counts bag —
/// `prompts`/`steps` read the `prompts`|`user` / `steps`|`assistant` keys,
/// `subagents`/`activeDays`/`streak` read same-named numeric keys (all
/// clamped to >= 0, default 0), `activity`/`models` pass through verbatim
/// when arrays (else `[]`), and `tools` is normalized by `wire_stats_tools`
/// (default `{"mode": "none"}`). `first`/`last` become `range.from`/`to`;
/// `tokens` is normalized via `wire_tokens`; `cost` passes through when a
/// number, else `0`.
#[allow(dead_code)]
pub fn stats_wire(session_id: &str, total: i64, by_type: &Value, tokens: &Value, cost: &Value, first: i64, last: i64) -> Value {
    let _ = session_id;
    let cost = if cost.is_number() { cost.clone() } else { Value::from(0) };
    let activity = by_type
        .as_object()
        .and_then(|map| map.get("activity"))
        .filter(|v| v.is_array())
        .cloned()
        .unwrap_or_else(|| Value::Array(Vec::new()));
    let models = by_type
        .as_object()
        .and_then(|map| map.get("models"))
        .filter(|v| v.is_array())
        .cloned()
        .unwrap_or_else(|| Value::Array(Vec::new()));
    serde_json::json!({
        "range": {"from": first, "to": last},
        "sessions": total.max(0),
        "subagents": stats_count(by_type, &["subagents", "subagent"]),
        "prompts": stats_count(by_type, &["prompts", "user"]),
        "steps": stats_count(by_type, &["steps", "assistant"]),
        "tokens": wire_tokens(Some(tokens)),
        "cost": cost,
        "tools": wire_stats_tools(by_type),
        "activeDays": stats_count(by_type, &["activeDays"]),
        "streak": stats_count(by_type, &["streak"]),
        "activity": activity,
        "models": models,
    })
}

/// One `SessionContextUsage.RawPart` (`additionalProperties: false`):
/// required `index, slot, wire, role, category, title, chars, tokens,
/// offsetTokens`; optional `meta, ref, text` kept only when present/non-null.
/// Absent/null required fields are filled — `index` = array position,
/// `offsetTokens` = cumulative `tokens` of preceding parts, `slot`
/// `"messages"`, `role` `"user"`, `category` `"chat"`, `wire`/`title` `""`,
/// `chars`/`tokens` `0`. A present object `ref` (`ItemRef`: required `kind`
/// only) is filtered to its allowed keys with `kind` filled as `"message"`.
#[allow(dead_code)]
fn wire_raw_part(part: &Value, index: usize, offset_tokens: i64) -> Value {
    let src = part.as_object();
    let mut out = wire_filtered(
        src,
        &[
            "index",
            "slot",
            "wire",
            "role",
            "category",
            "title",
            "chars",
            "tokens",
            "offsetTokens",
            "meta",
            "ref",
            "text",
        ],
    );
    wire_ensure(&mut out, "index", Value::from(index));
    wire_ensure(&mut out, "slot", Value::String("messages".into()));
    wire_ensure(&mut out, "wire", Value::String(String::new()));
    wire_ensure(&mut out, "role", Value::String("user".into()));
    wire_ensure(&mut out, "category", Value::String("chat".into()));
    wire_ensure(&mut out, "title", Value::String(String::new()));
    wire_ensure(&mut out, "chars", Value::from(0));
    wire_ensure(&mut out, "tokens", Value::from(0));
    wire_ensure(&mut out, "offsetTokens", Value::from(offset_tokens));
    if let Some(reference) = out.get("ref").cloned() {
        match reference.as_object() {
            Some(map) => {
                let mut filtered = wire_filtered(Some(map), &["kind", "source", "messageID", "partID", "index", "name", "toolName"]);
                wire_ensure(&mut filtered, "kind", Value::String("message".into()));
                out.insert("ref".into(), Value::Object(filtered));
            }
            None => {
                out.remove("ref");
            }
        }
    }
    Value::Object(out)
}

/// Minimal `SessionContextUsage.RawInfo` (`additionalProperties: false`):
/// required keys are exactly `sessionID, throughSeq, source, measuredPrompt,
/// parts` — all emitted here; the optional `model` (`Model.Ref`) is omitted.
/// `source` passes through verbatim (upstream enum `"live"` | `"estimated"`).
/// `parts` must be a `RawPart` array; each entry is normalized by
/// `wire_raw_part` (non-array `parts` becomes `[]`).
#[allow(dead_code)]
pub fn raw_context_wire(session_id: &str, through_seq: i64, source: &str, measured_prompt: i64, parts: Value) -> Value {
    let mut offset_tokens: i64 = 0;
    let normalized: Vec<Value> = parts
        .as_array()
        .map(|items| {
            items
                .iter()
                .enumerate()
                .map(|(index, part)| {
                    let wired = wire_raw_part(part, index, offset_tokens);
                    offset_tokens += wired.get("tokens").and_then(Value::as_i64).unwrap_or(0);
                    wired
                })
                .collect()
        })
        .unwrap_or_default();
    serde_json::json!({
        "sessionID": session_id,
        "throughSeq": through_seq,
        "source": source,
        "measuredPrompt": measured_prompt,
        "parts": normalized,
    })
}

/// Wire shape for one `SessionLogItem` (`GET .../session/{sessionID}/log`
/// items are `SessionLogItemEncoded` strings of this):
/// `Session.Event.Durable | EventLog.Synced` (verified in
/// `docs/spec/openapi.json`). There is no flat `{seq, type, data, created}`
/// schema upstream — `seq` exists only inside `durable`.
///
/// Durable variants require exactly `id, created, type, durable, data`
/// (common core; per-variant `data` schemas are the caller's responsibility).
/// Emitted: a generated `id` (`Event.ID`, `^evt_`), `created`/`type`/`data`
/// verbatim, and `durable{aggregateID, seq, version}` where `aggregateID` is
/// `data.sessionID` when `data` is an object carrying that string (else `""`),
/// and `version` is `2` for the five v2 session events (`session.tool.success`,
/// `session.tool.failed`, `session.instructions.updated`, `session.forked`,
/// `session.deleted`) and `1` for all other session types (45 of 50 durable
/// variants in the spec). The `log.synced` marker instead emits its exact
/// shape `{type, aggregateID, seq}` (`aggregateID` from `data.aggregateID`,
/// else `data.sessionID`, else `""`); `data`/`created` are then unused.
pub fn log_entry_wire(seq: i64, ty: &str, data: Value, created: i64) -> Value {
    let aggregate_id = |key: &str| {
        data.as_object()
            .and_then(|map| map.get(key))
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string()
    };
    if ty == "log.synced" {
        let aggregate_id = if data.as_object().is_some_and(|map| map.contains_key("aggregateID")) {
            aggregate_id("aggregateID")
        } else {
            aggregate_id("sessionID")
        };
        return serde_json::json!({"type": "log.synced", "aggregateID": aggregate_id, "seq": seq});
    }
    let version = durable_event_version(ty).unwrap_or(1);
    let aggregate = durable_aggregate_id(ty, None, &data);
    serde_json::json!({
        "id": gen_id("evt"),
        "created": created,
        "type": ty,
        "durable": {"aggregateID": aggregate, "seq": seq, "version": version},
        "data": data,
    })
}

/// The 50 `V2Event` members whose schema requires a `durable`
/// `{aggregateID, seq, version}` object (verified against
/// `docs/spec/openapi.json`; transient deltas/progress/status/idle are
/// intentionally absent).
pub const DURABLE_EVENT_TYPES: &[&str] = &[
    "session.created",
    "session.agent.selected",
    "session.model.selected",
    "session.moved",
    "session.renamed",
    "session.metadata.updated",
    "session.permissions",
    "session.viewed",
    "session.archived",
    "session.unarchived",
    "session.message.content.updated",
    "session.usage.recorded",
    "session.deleted",
    "session.forked",
    "session.inbox.delivered",
    "session.inbox.enqueued",
    "session.inbox.cancelled",
    "session.inbox.delivery.changed",
    "session.execution.started",
    "session.execution.succeeded",
    "session.execution.failed",
    "session.execution.interrupted",
    "session.instructions.updated",
    "session.synthetic",
    "session.skill.activated",
    "session.shell.started",
    "session.shell.ended",
    "session.step.started",
    "session.step.first-token",
    "session.step.streamed",
    "session.step.ended",
    "session.step.failed",
    "session.text.started",
    "session.text.ended",
    "session.reasoning.started",
    "session.reasoning.ended",
    "session.tool.input.started",
    "session.tool.input.ended",
    "session.tool.called",
    "session.tool.durable",
    "session.tool.success",
    "session.tool.failed",
    "session.retry.scheduled",
    "session.compaction.started",
    "session.compaction.ended",
    "session.compaction.failed",
    "session.revert.staged",
    "session.revert.cleared",
    "session.revert.committed",
    "worktree.resolved",
];

/// Durable-event version for `ty`: `Some(2)` for the five v2 session
/// variants (`session.deleted`, `session.forked`,
/// `session.instructions.updated`, `session.tool.success`,
/// `session.tool.failed`), `Some(1)` for the other durable members, and
/// `None` for transient/non-durable types.
#[must_use]
pub fn durable_event_version(ty: &str) -> Option<u32> {
    if !DURABLE_EVENT_TYPES.contains(&ty) {
        return None;
    }
    Some(match ty {
        "session.tool.success" | "session.tool.failed" | "session.instructions.updated" | "session.forked" | "session.deleted" => 2,
        _ => 1,
    })
}

/// Aggregate id for a durable event envelope: the session aggregate for
/// session events, `projectID` for `worktree.resolved`, falling back to
/// `data.aggregateID` / `data.sessionID` / empty string. An explicit
/// envelope `session_id` argument wins for session-scoped variants.
#[must_use]
pub fn durable_aggregate_id(ty: &str, session_id: Option<&str>, data: &Value) -> String {
    if ty == "worktree.resolved" {
        if let Some(project) = data.get("projectID").and_then(Value::as_str) {
            return project.to_string();
        }
    }
    if let Some(session_id) = session_id.filter(|id| !id.is_empty()) {
        return session_id.to_string();
    }
    for key in ["sessionID", "projectID", "aggregateID"] {
        if let Some(value) = data.get(key).and_then(Value::as_str).filter(|value| !value.is_empty()) {
            return value.to_string();
        }
    }
    String::new()
}

/// `Machine.Invite` (`additionalProperties: false`): exactly `name`, `join`,
/// `expires`, `reach`, all required (verified in `docs/spec/openapi.json`).
/// `name` is the first parameter because it is a required field — a
/// `join`/`expires`/`reach`-only constructor could only emit `""` for it.
/// `expires_ms` is emitted as `expires` (ms epoch) verbatim; `reach` is
/// emitted verbatim (array of `Machine.Reach` `{type: "url", url}` and/or
/// server-appended `{type: "iroh", relays?}` items — caller's responsibility).
#[allow(dead_code)]
pub fn machine_invite_wire(name: &str, join: &str, expires_ms: i64, reach: Value) -> Value {
    serde_json::json!({"name": name, "join": join, "expires": expires_ms, "reach": reach})
}

/// Minimal `Machine.Info` (`additionalProperties: false`): required `id` and
/// `status` only. The minimal valid `status` is the `unpaired` variant —
/// `{type: "unpaired"}` (known, never paired; its only required key is
/// `type`). No transport/os/arch claims are fabricated here.
#[allow(dead_code)]
pub fn machine_info_wire(name: &str) -> Value {
    serde_json::json!({"id": name, "status": {"type": "unpaired"}})
}

/// `Project` (`additionalProperties: false`): required `id`, `canonical`,
/// `time`, `sandboxes`. `directory` is emitted as `canonical`; `time` carries
/// all required `Project.Time` fields (`created`/`updated`/`active`, one
/// `now_ms()` stamp; optional `archived` omitted); `sandboxes` is `[]`.
/// Optional `vcs`/`icon`/`commands` are omitted; `name` is emitted only when
/// `Some` (absent, never `null`, when `None`).
#[allow(dead_code)]
pub fn project_wire(id: &str, directory: &str, name: Option<&str>) -> Value {
    let now = now_ms();
    let mut map = serde_json::Map::new();
    map.insert("id".into(), Value::String(id.into()));
    map.insert("canonical".into(), Value::String(directory.into()));
    if let Some(name) = name {
        map.insert("name".into(), Value::String(name.into()));
    }
    map.insert("time".into(), serde_json::json!({"created": now, "updated": now, "active": now}));
    map.insert("sandboxes".into(), Value::Array(Vec::new()));
    Value::Object(map)
}

/// `MachineNotFoundErrorEncoded` (`additionalProperties: false`): exactly
/// `{_tag, machine, message}`. `name` is always the `machine` field (a
/// machine name or a `wrk_...` workspace id). `workspace` selects the wording
/// only: `None` → `No machine named "<name>".`; `Some(_)` →
/// `No workspace named "<name>".` (the value is ignored; pass the same id as
/// `name`, e.g. `machine_not_found(&prefix, Some(&prefix))`).
pub fn machine_not_found(name: &str, workspace: Option<&str>) -> Value {
    let message = if workspace.is_some() {
        format!("No workspace named \"{name}\".")
    } else {
        format!("No machine named \"{name}\".")
    };
    err_body("MachineNotFoundError", &message, vec![("machine", Value::String(name.into()))])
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
    fn error_ref_matches_upstream_shape() {
        for _ in 0..64 {
            let r = error_ref();
            assert_eq!(r.len(), 12, "{r}");
            assert!(r.starts_with("err_"), "{r}");
            assert!(
                r[4..].chars().all(|c| c.is_ascii_hexdigit() && !c.is_ascii_uppercase()),
                "expected 8 lowercase hex after err_: {r}"
            );
        }
    }

    #[test]
    fn err_body_unknown_error_auto_ref_matches_upstream_shape() {
        for _ in 0..64 {
            let v = err_body("UnknownError", "boom", vec![]);
            let r = v["ref"].as_str().expect("auto ref");
            assert_eq!(r.len(), 12, "{r}");
            assert!(r.starts_with("err_"), "{r}");
            assert!(
                r[4..].chars().all(|c| c.is_ascii_hexdigit() && !c.is_ascii_uppercase()),
                "expected 8 lowercase hex after err_: {r}"
            );
        }
        // Non-UnknownError tags get no auto-ref.
        let v = err_body("InvalidRequestError", "bad", vec![]);
        assert!(v.get("ref").is_none());
    }

    #[test]
    fn db_error_message_maps_storage_codes_by_text() {
        assert_eq!(db_error_message("database or disk is full"), "Storage is full");
        // Wrapped/embedded rusqlite text still maps.
        assert_eq!(db_error_message("failed: database or disk is full (13)"), "Storage is full");
        assert_eq!(db_error_message("database is locked"), "Storage is in use by another process");
        assert_eq!(db_error_message("database table is locked"), "Storage is in use by another process");
        assert_eq!(db_error_message("attempt to write a readonly database"), "Storage is read-only");
        assert_eq!(db_error_message("disk I/O error"), "Storage couldn't be read or written");
        assert_eq!(db_error_message("database disk image is malformed"), "Storage is damaged");
        assert_eq!(db_error_message("file is not a database"), "Storage is damaged");
        assert_eq!(db_error_message("unable to open database file"), "Storage couldn't be opened");
        // Non-storage messages pass through unchanged.
        assert_eq!(db_error_message("no such table: sessions"), "no such table: sessions");
        assert_eq!(db_error_message("boom"), "boom");
    }

    #[test]
    fn storage_failure_message_for_code_table_and_extended_masking() {
        use rusqlite::ErrorCode::*;
        // Primary-code table (upstream storage-failure.ts).
        assert_eq!(storage_failure_message_for_code(5), Some("Storage is in use by another process"));
        assert_eq!(storage_failure_message_for_code(6), Some("Storage is in use by another process"));
        assert_eq!(storage_failure_message_for_code(8), Some("Storage is read-only"));
        assert_eq!(storage_failure_message_for_code(10), Some("Storage couldn't be read or written"));
        assert_eq!(storage_failure_message_for_code(11), Some("Storage is damaged"));
        assert_eq!(storage_failure_message_for_code(26), Some("Storage is damaged"));
        assert_eq!(storage_failure_message_for_code(13), Some("Storage is full"));
        assert_eq!(storage_failure_message_for_code(14), Some("Storage couldn't be opened"));
        // Extended codes mask to primary (& 0xff): SQLITE_BUSY_SNAPSHOT
        // is 5 | (5 << 8), SQLITE_FULL_RETRY-ish 13 | (1 << 8).
        assert_eq!(
            storage_failure_message_for_code(5 | (5 << 8)),
            Some("Storage is in use by another process")
        );
        assert_eq!(storage_failure_message_for_code(13 | (1 << 8)), Some("Storage is full"));
        assert_eq!(storage_failure_message_for_code(26 | (2 << 8)), Some("Storage is damaged"));
        // Unmapped primaries stay None (raw-message fallback upstream).
        for code in [0, 1, 7, 9, 12, 19, 25] {
            assert_eq!(storage_failure_message_for_code(code), None, "code {code}");
        }
        // Typed rusqlite variants map to the same table.
        assert_eq!(storage_failure_message(DatabaseBusy), Some("Storage is in use by another process"));
        assert_eq!(
            storage_failure_message(DatabaseLocked),
            Some("Storage is in use by another process")
        );
        assert_eq!(storage_failure_message(ReadOnly), Some("Storage is read-only"));
        assert_eq!(
            storage_failure_message(SystemIoFailure),
            Some("Storage couldn't be read or written")
        );
        assert_eq!(storage_failure_message(DatabaseCorrupt), Some("Storage is damaged"));
        assert_eq!(storage_failure_message(NotADatabase), Some("Storage is damaged"));
        assert_eq!(storage_failure_message(DiskFull), Some("Storage is full"));
        assert_eq!(storage_failure_message(CannotOpen), Some("Storage couldn't be opened"));
        assert_eq!(storage_failure_message(ConstraintViolation), None);
        assert_eq!(storage_failure_message(Unknown), None);
    }

    #[test]
    fn storage_code_classification_and_code_aware_body() {
        // Permanent (r43 propagation set): 13/8/11/26/14, masked.
        for code in [13, 8, 11, 26, 14, 13 | (1 << 8), 26 | (2 << 8)] {
            assert!(is_permanent_storage_code(code), "code {code}");
            assert!(!is_transient_storage_code(code), "code {code}");
            assert_eq!(storage_code_class(Some(code)), "permanent", "code {code}");
        }
        // Transient: 5/6/10, masked.
        for code in [5, 6, 10, 5 | (5 << 8)] {
            assert!(is_transient_storage_code(code), "code {code}");
            assert!(!is_permanent_storage_code(code), "code {code}");
            assert_eq!(storage_code_class(Some(code)), "transient", "code {code}");
        }
        for code in [0, 1, 19, 25] {
            assert_eq!(storage_code_class(Some(code)), "other", "code {code}");
        }
        assert_eq!(storage_code_class(None), "other");

        // Typed code wins over (even misleading) text; unmapped
        // codes fall back to the text mapping / passthrough.
        let body = db_error_body_for_code("database is locked", Some(13));
        assert_eq!(body["_tag"], "UnknownError");
        assert_eq!(body["message"], "Storage is full");
        assert!(body["ref"].as_str().unwrap().starts_with("err_"), "{body}");
        assert_eq!(
            db_error_body_for_code("database or disk is full", None)["message"],
            "Storage is full"
        );
        assert_eq!(
            db_error_body_for_code("attempt to write a readonly database", Some(19))["message"],
            "Storage is read-only"
        );
        assert_eq!(db_error_body_for_code("boom", Some(19))["message"], "boom");
        assert_eq!(db_error_body_for_code("boom", None)["message"], "boom");
    }

    #[test]
    fn db_error_body_for_anyhow_maps_real_rusqlite_codes() {
        use anyhow::Context as _;
        use rusqlite::ErrorCode::*;
        fn temp_db(tag: &str) -> std::path::PathBuf {
            use std::sync::atomic::{AtomicU64, Ordering};
            static CTR: AtomicU64 = AtomicU64::new(0);
            let p = std::env::temp_dir().join(format!(
                "opencode-rust-types-{}-{}-{}.db",
                tag,
                std::process::id(),
                CTR.fetch_add(1, Ordering::Relaxed)
            ));
            let _ = std::fs::remove_file(&p);
            p
        }
        fn cleanup(p: &std::path::Path) {
            for suffix in ["", "-wal", "-shm", "-journal"] {
                let _ = std::fs::remove_file(format!("{}{suffix}", p.display()));
            }
        }
        fn mapped(err: rusqlite::Error) -> String {
            // Exercise the typed walk over a context-wrapped chain,
            // the shape session/storage layers actually hand us.
            let wrapped = anyhow::Error::new(err).context("persist session");
            db_error_message_for_anyhow(&wrapped)
        }

        // SQLITE_READONLY (8): query_only pragma rejects the write.
        {
            let conn = rusqlite::Connection::open_in_memory().unwrap();
            conn.execute_batch("CREATE TABLE t (x TEXT); PRAGMA query_only = ON;").unwrap();
            let err = conn.execute("INSERT INTO t VALUES ('x')", []).unwrap_err();
            assert_eq!(err.sqlite_error_code(), Some(ReadOnly), "{err}");
            assert_eq!(mapped(err), "Storage is read-only");
        }
        // SQLITE_CANTOPEN (14): parent directory does not exist.
        {
            let path = std::env::temp_dir().join(format!("opencode-rust-no-such-dir-{}/db.sqlite", std::process::id()));
            let err = match rusqlite::Connection::open(&path) {
                Err(e) => e,
                Ok(conn) => conn.query_row("PRAGMA page_count", [], |r| r.get::<_, i64>(0)).unwrap_err(),
            };
            assert_eq!(err.sqlite_error_code(), Some(CannotOpen), "{err}");
            assert_eq!(mapped(err), "Storage couldn't be opened");
        }
        // SQLITE_NOTADB (26) / SQLITE_CORRUPT (11): garbage file body.
        // (Either primary maps to "Storage is damaged" upstream; which
        // one SQLite reports depends on where the garbage lands.)
        {
            let path = temp_db("notadb");
            std::fs::write(&path, vec![0x5a; 4096]).unwrap();
            let conn = rusqlite::Connection::open(&path).unwrap();
            let err = conn
                .query_row("SELECT name FROM sqlite_master", [], |r| r.get::<_, String>(0))
                .unwrap_err();
            assert!(
                matches!(err.sqlite_error_code(), Some(NotADatabase | DatabaseCorrupt)),
                "{err} code={:?}",
                err.sqlite_error_code()
            );
            assert_eq!(mapped(err), "Storage is damaged");
            drop(conn);
            cleanup(&path);
        }
        // SQLITE_BUSY (5): exclusive lock held by a second connection.
        {
            let path = temp_db("busy");
            let holder = rusqlite::Connection::open(&path).unwrap();
            holder.execute_batch("CREATE TABLE t (x TEXT)").unwrap();
            holder.execute_batch("BEGIN EXCLUSIVE").unwrap();
            let writer = rusqlite::Connection::open(&path).unwrap();
            writer.busy_timeout(std::time::Duration::ZERO).unwrap();
            let err = writer.execute("INSERT INTO t VALUES ('x')", []).unwrap_err();
            assert_eq!(err.sqlite_error_code(), Some(DatabaseBusy), "{err}");
            assert_eq!(mapped(err), "Storage is in use by another process");
            let _ = holder.execute_batch("ROLLBACK");
            drop(writer);
            drop(holder);
            cleanup(&path);
        }
        // SQLITE_FULL (13): max_page_count capped at current size
        // (the upstream leg-1 trick), oversized insert needs new pages.
        {
            let path = temp_db("full");
            let conn = rusqlite::Connection::open(&path).unwrap();
            conn.execute_batch("CREATE TABLE t (x TEXT); INSERT INTO t VALUES ('seed')")
                .unwrap();
            let pages: i64 = conn.query_row("PRAGMA page_count", [], |r| r.get(0)).unwrap();
            conn.execute_batch(&format!("PRAGMA max_page_count = {pages}")).unwrap();
            let err = conn.execute("INSERT INTO t VALUES (?1)", ["x".repeat(200_000)]).unwrap_err();
            assert_eq!(err.sqlite_error_code(), Some(DiskFull), "{err}");
            assert_eq!(mapped(err), "Storage is full");
            drop(conn);
            cleanup(&path);
        }
        // Body shape over the typed path + non-DB fallback.
        {
            let conn = rusqlite::Connection::open_in_memory().unwrap();
            conn.execute_batch("CREATE TABLE t (x TEXT); PRAGMA query_only = ON;").unwrap();
            let err = conn.execute("INSERT INTO t VALUES ('x')", []).unwrap_err();
            let body = db_error_body_for_anyhow(&anyhow::Error::new(err));
            assert_eq!(body["_tag"], "UnknownError");
            assert_eq!(body["message"], "Storage is read-only");
            assert!(body["ref"].as_str().is_some_and(|r| r.starts_with("err_")));
            let plain = anyhow::anyhow!("database or disk is full");
            assert_eq!(db_error_message_for_anyhow(&plain), "Storage is full");
            let other = anyhow::anyhow!("boom");
            assert_eq!(db_error_message_for_anyhow(&other), "boom");
        }
    }

    #[test]
    fn db_error_body_storage_full_shape() {
        let v = db_error_body("database or disk is full");
        assert_eq!(keys(&v), BTreeSet::from(["_tag", "message", "ref"]));
        assert_eq!(v["_tag"], "UnknownError");
        assert_eq!(v["message"], "Storage is full");
        let r = v["ref"].as_str().expect("ref");
        assert_eq!(r.len(), 12, "{r}");
        assert!(r.starts_with("err_"), "{r}");
        assert!(r[4..].chars().all(|c| c.is_ascii_hexdigit() && !c.is_ascii_uppercase()), "{r}");
        // Non-full messages pass through unchanged.
        let v = db_error_body("boom");
        assert_eq!(v["message"], "boom");
    }

    #[test]
    fn message_decode_error_body_exact_keys_and_message() {
        let v = message_decode_error_body("err_0123abcd", "ses_1", "msg_1");
        assert_eq!(keys(&v), BTreeSet::from(["_tag", "message", "ref"]));
        assert_eq!(v["_tag"], "UnknownError");
        assert_eq!(v["message"], "Unexpected server error. Check server logs for details.");
        assert_eq!(v["ref"], "err_0123abcd");
        // session/message ids travel in the log annotation, never the body.
        assert!(v.get("sessionID").is_none());
        assert!(v.get("messageID").is_none());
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
        assert_eq!(v["message"], "Session not found: ses_123");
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

    #[test]
    fn text_and_reasoning_parts_exact() {
        assert_eq!(text_part("hi"), json!({"type": "text", "text": "hi"}));
        assert_eq!(keys(&text_part("")), BTreeSet::from(["text", "type"]));
        assert_eq!(reasoning_part("thinking"), json!({"type": "reasoning", "text": "thinking"}));
        assert_eq!(keys(&reasoning_part("")), BTreeSet::from(["text", "type"]));
    }

    #[test]
    fn tool_part_upstream_shape_input_fills_state() {
        let before = now_ms();
        let v = tool_part("call_1", "web_search", json!({"q": "x"}), json!({"status": "running"}));
        let after = now_ms();
        assert_eq!(keys(&v), BTreeSet::from(["id", "name", "state", "time", "type"]));
        assert_eq!(v["type"], "tool");
        assert_eq!(v["id"], "call_1");
        assert_eq!(v["name"], "web_search");
        assert_eq!(keys(&v["state"]), BTreeSet::from(["input", "metadata", "status"]));
        assert_eq!(v["state"]["status"], "running");
        assert_eq!(v["state"]["input"], json!({"q": "x"}));
        assert_eq!(v["state"]["metadata"], json!({}));
        assert_eq!(keys(&v["time"]), BTreeSet::from(["created"]));
        let created = v["time"]["created"].as_i64().expect("created is a number");
        assert!((before..=after).contains(&created));
    }

    #[test]
    fn tool_part_state_input_wins_and_status_shorthand() {
        // Present `state.input` wins over the `input` argument.
        let v = tool_part(
            "c2",
            "bash",
            json!({"cmd": "ignored"}),
            json!({"status": "running", "input": {"cmd": "ls"}, "metadata": {"k": 1}}),
        );
        assert_eq!(v["state"]["input"], json!({"cmd": "ls"}));
        assert_eq!(v["state"]["metadata"], json!({"k": 1}));
        // Bare status string shorthand builds the state object.
        let v = tool_part("c3", "bash", json!({"cmd": "ls"}), json!("running"));
        assert_eq!(v["state"], json!({"status": "running", "input": {"cmd": "ls"}, "metadata": {}}));
        // Missing status defaults to running.
        let v = tool_part("c4", "bash", json!({}), json!({}));
        assert_eq!(v["state"]["status"], "running");
        assert!(v["state"]["input"].is_object());
    }

    #[test]
    fn tool_part_streaming_input_is_string() {
        let v = tool_part("c5", "bash", json!("{\"cmd\":"), json!("streaming"));
        assert_eq!(v["state"], json!({"status": "streaming", "input": "{\"cmd\":"}));
        // Non-string streaming input is stringified (compact JSON).
        let v = tool_part("c6", "bash", json!({"cmd": "ls"}), json!({"status": "streaming"}));
        assert_eq!(v["state"]["input"], "{\"cmd\":\"ls\"}");
    }

    #[test]
    fn tool_part_completed_state_passes_through() {
        let state = json!({
            "status": "completed", "input": {"cmd": "ls"},
            "content": [{"type": "text", "text": "out"}], "metadata": {},
        });
        let v = tool_part("c7", "bash", json!({"cmd": "ignored"}), state.clone());
        assert_eq!(v["state"], state);
    }

    #[test]
    fn touch_session_times_busy_then_idle() {
        let mut info = json!({
            "id": "ses_1",
            "time": {"created": 10, "updated": 20, "idle": 5, "viewed": 6},
        });
        let before = now_ms();
        touch_session_times(&mut info, true);
        let after = now_ms();
        let busy = info["time"]["busy"].as_i64().expect("busy stamped");
        assert!((before..=after).contains(&busy));
        // Previous idle/viewed and created/updated preserved while busy.
        assert_eq!(info["time"]["idle"], 5);
        assert_eq!(info["time"]["viewed"], 6);
        assert_eq!(info["time"]["created"], 10);
        assert_eq!(info["time"]["updated"], 20);
        assert_eq!(info["id"], "ses_1");

        let before = now_ms();
        touch_session_times(&mut info, false);
        let after = now_ms();
        assert!(info["time"].as_object().is_some_and(|t| !t.contains_key("busy")));
        let idle = info["time"]["idle"].as_i64().expect("idle stamped");
        assert!((before..=after).contains(&idle));
        assert_eq!(info["time"]["created"], 10);
        assert_eq!(info["time"]["updated"], 20);
        assert_eq!(info["time"]["viewed"], 6);
    }

    #[test]
    fn touch_session_times_idle_without_busy() {
        // No busy and no idle yet: first idle is recorded.
        let mut info = json!({});
        touch_session_times(&mut info, false);
        assert!(info["time"]["idle"].is_number());
        assert!(info["time"].as_object().is_some_and(|t| !t.contains_key("busy")));
        // Repeated idle call (already idle) does not bump `idle`.
        let first = info["time"]["idle"].clone();
        touch_session_times(&mut info, false);
        assert_eq!(info["time"]["idle"], first);
        // Already-idle with a pre-existing stamp is left alone.
        let mut info = json!({"time": {"created": 1, "updated": 2, "idle": 42}});
        touch_session_times(&mut info, false);
        assert_eq!(info["time"]["idle"], 42);
    }

    #[test]
    fn touch_session_times_creates_missing_objects() {
        let mut info = json!(null);
        touch_session_times(&mut info, true);
        assert!(info["time"]["busy"].is_number());
        let mut info = json!({"id": "ses_2", "time": "bogus"});
        touch_session_times(&mut info, true);
        assert!(info["time"]["busy"].is_number());
        assert_eq!(info["id"], "ses_2");
    }

    #[test]
    fn inbox_user_wire_exact_keys() {
        let v = inbox_user_wire("msg_1", "ses_1", "hi", "steer", 42);
        assert_eq!(
            v,
            json!({
                "id": "msg_1", "sessionID": "ses_1", "time": {"created": 42},
                "type": "user", "payload": {"text": "hi"}, "delivery": "steer",
            })
        );
        assert_eq!(keys(&v), BTreeSet::from(["delivery", "id", "payload", "sessionID", "time", "type"]));
        assert_eq!(keys(&v["payload"]), BTreeSet::from(["text"]));
        assert_eq!(keys(&v["time"]), BTreeSet::from(["created"]));
        // `queue` delivery passes through verbatim.
        let v = inbox_user_wire("msg_2", "ses_1", "", "queue", 0);
        assert_eq!(v["delivery"], "queue");
        assert_eq!(v["payload"], json!({"text": ""}));
    }

    #[test]
    fn inbox_item_wire_exact_keys_generic() {
        // `Session.Inbox.Item`: only `type`/`payload`/`delivery` (no id/sessionID/time).
        let v = inbox_item_wire("synthetic", json!({"text": "note", "description": "d"}), "queue");
        assert_eq!(keys(&v), BTreeSet::from(["delivery", "payload", "type"]));
        assert_eq!(
            v,
            json!({"type": "synthetic", "payload": {"text": "note", "description": "d"}, "delivery": "queue"})
        );
        let v = inbox_item_wire("move", json!({"projectID": "p1", "location": {"directory": "/a"}}), "steer");
        assert_eq!(keys(&v), BTreeSet::from(["delivery", "payload", "type"]));
        assert_eq!(v["type"], "move");
        assert_eq!(v["payload"]["projectID"], "p1");
    }

    #[test]
    fn revert_wire_exact_keys_message_id_only() {
        // `Session.Revert` has no `type`/`state` key; only `messageID` is required.
        for state in ["staged", ""] {
            let v = revert_wire(state, "msg_1");
            assert_eq!(keys(&v), BTreeSet::from(["messageID"]));
            assert_eq!(v, json!({"messageID": "msg_1"}));
        }
    }

    #[test]
    fn permission_request_wire_exact_keys() {
        // Minimal/routes_misc shape: save + metadata always present, no source/message.
        let v = permission_request_wire("per_1", "ses_1", "shell", json!(["pwd"]), json!([]), json!({}), None, None);
        assert_eq!(
            keys(&v),
            BTreeSet::from(["action", "id", "metadata", "resources", "save", "sessionID"])
        );
        assert_eq!(v["id"], "per_1");
        assert_eq!(v["sessionID"], "ses_1");
        assert_eq!(v["resources"], json!(["pwd"]));
        // Null source is treated as absent.
        let v = permission_request_wire("per_2", "ses_1", "shell", json!([]), json!([]), json!({}), Some(Value::Null), None);
        assert_eq!(
            keys(&v),
            BTreeSet::from(["action", "id", "metadata", "resources", "save", "sessionID"])
        );
    }

    #[test]
    fn permission_request_wire_optional_source_and_message() {
        let source = json!({"type": "tool", "messageID": "msg_1", "id": "call_1"});
        let v = permission_request_wire(
            "per_1",
            "ses_1",
            "shell",
            json!(["pwd"]),
            json!(["pwd"]),
            json!({"k": 1}),
            Some(source.clone()),
            Some("allow?"),
        );
        assert_eq!(
            keys(&v),
            BTreeSet::from(["action", "id", "message", "metadata", "resources", "save", "sessionID", "source"])
        );
        assert_eq!(v["source"], source);
        assert_eq!(v["message"], "allow?");
        assert_eq!(v["save"], json!(["pwd"]));
        assert_eq!(v["metadata"], json!({"k": 1}));
    }

    #[test]
    fn stats_wire_exact_keys_and_mapping() {
        // SessionStats.Info: all 12 keys required, additionalProperties false.
        // No sessionID/total/by_type keys exist on the wire.
        let by_type = json!({
            "user": 10, "assistant": 7, "subagents": 1, "activeDays": 2, "streak": 1, "bogus": 9,
        });
        let tokens = json!({"input": 100, "cache": {"read": 5}});
        let v = stats_wire("ses_1", 3, &by_type, &tokens, &json!(1.25), 1000, 2000);
        assert_eq!(
            keys(&v),
            BTreeSet::from([
                "activeDays",
                "activity",
                "cost",
                "models",
                "prompts",
                "range",
                "sessions",
                "steps",
                "streak",
                "subagents",
                "tokens",
                "tools",
            ])
        );
        assert_eq!(v["range"], json!({"from": 1000, "to": 2000}));
        assert_eq!(v["sessions"], 3);
        assert_eq!(v["prompts"], 10);
        assert_eq!(v["steps"], 7);
        assert_eq!(v["subagents"], 1);
        assert_eq!(v["activeDays"], 2);
        assert_eq!(v["streak"], 1);
        assert_eq!(
            v["tokens"],
            json!({"input": 100, "output": 0, "reasoning": 0, "cache": {"read": 5, "write": 0}})
        );
        assert_eq!(v["cost"], 1.25);
        assert_eq!(v["tools"], json!({"mode": "none"}));
        assert_eq!(v["activity"], json!([]));
        assert_eq!(v["models"], json!([]));
    }

    #[test]
    fn stats_wire_prompts_steps_keys_tools_and_passthrough() {
        let activity = json!([{"date": "2026-01-01", "steps": 5}]);
        let models = json!([{
            "model": {"id": "m1", "providerID": "p1"}, "steps": 2, "cost": 0.5,
            "tokens": {"input": 1, "output": 0, "reasoning": 0, "cache": {"read": 0, "write": 0}},
        }]);
        let by_type = json!({
            "prompts": 4, "steps": 5, "activity": activity, "models": models,
            "tools": {"mode": "summary", "totals": {"calls": 9, "succeeded": 8, "bogus": 1}, "usage": []},
        });
        let v = stats_wire("ses_2", 1, &by_type, &json!({}), &json!(0), 0, 10);
        assert_eq!(v["prompts"], 4);
        assert_eq!(v["steps"], 5);
        assert_eq!(
            v["tools"],
            json!({"mode": "summary", "totals": {"calls": 9, "succeeded": 8, "failed": 0, "unfinished": 0}})
        );
        assert_eq!(v["activity"], activity);
        assert_eq!(v["models"], models);
        // Non-object `tools`/unknown mode degrade to the minimal none variant.
        let by_type = json!({"tools": {"mode": "bogus"}});
        let v = stats_wire("ses_2", 1, &by_type, &json!({}), &json!(0), 0, 10);
        assert_eq!(v["tools"], json!({"mode": "none"}));
    }

    #[test]
    fn stats_wire_defaults_and_clamps() {
        let v = stats_wire("ses_3", -2, &Value::Null, &Value::Null, &json!("free"), 5, 9);
        assert_eq!(v["sessions"], 0);
        assert_eq!(v["prompts"], 0);
        assert_eq!(v["steps"], 0);
        assert_eq!(v["subagents"], 0);
        assert_eq!(v["activeDays"], 0);
        assert_eq!(v["streak"], 0);
        assert_eq!(
            v["tokens"],
            json!({"input": 0, "output": 0, "reasoning": 0, "cache": {"read": 0, "write": 0}})
        );
        assert_eq!(v["cost"], 0);
        assert_eq!(v["range"], json!({"from": 5, "to": 9}));
    }

    #[test]
    fn raw_context_wire_exact_keys_and_part_normalization() {
        // RawInfo required: sessionID, throughSeq, source, measuredPrompt, parts.
        let parts = json!([
            {
                "index": 0, "slot": "system", "wire": "sys", "role": "system", "category": "baseline",
                "title": "sys", "chars": 10, "tokens": 3, "offsetTokens": 0, "kind": "x", "id": "drop",
            },
            {"slot": "messages", "role": "user", "category": "chat", "title": "m", "chars": 5, "tokens": 2},
        ]);
        let v = raw_context_wire("ses_1", 42, "estimated", 5, parts);
        assert_eq!(
            keys(&v),
            BTreeSet::from(["measuredPrompt", "parts", "sessionID", "source", "throughSeq"])
        );
        assert_eq!(v["sessionID"], "ses_1");
        assert_eq!(v["throughSeq"], 42);
        assert_eq!(v["source"], "estimated");
        assert_eq!(v["measuredPrompt"], 5);
        let parts = v["parts"].as_array().expect("parts is an array");
        assert_eq!(parts.len(), 2);
        // RawPart required keys only: kind/id extras dropped.
        assert_eq!(
            keys(&parts[0]),
            BTreeSet::from([
                "category",
                "chars",
                "index",
                "offsetTokens",
                "role",
                "slot",
                "title",
                "tokens",
                "wire"
            ])
        );
        assert_eq!(parts[0]["tokens"], 3);
        // Missing required fields filled: index by position, offset cumulative.
        assert_eq!(
            keys(&parts[1]),
            BTreeSet::from([
                "category",
                "chars",
                "index",
                "offsetTokens",
                "role",
                "slot",
                "title",
                "tokens",
                "wire"
            ])
        );
        assert_eq!(parts[1]["index"], 1);
        assert_eq!(parts[1]["wire"], "");
        assert_eq!(parts[1]["offsetTokens"], 3);
    }

    #[test]
    fn raw_context_wire_non_array_parts_becomes_empty() {
        let v = raw_context_wire("ses_2", 0, "live", 0, json!({"bogus": true}));
        assert_eq!(
            keys(&v),
            BTreeSet::from(["measuredPrompt", "parts", "sessionID", "source", "throughSeq"])
        );
        assert_eq!(v["parts"], json!([]));
        assert!(!v.as_object().expect("object").contains_key("model"));
    }

    #[test]
    fn log_entry_wire_durable_exact_keys() {
        // Session.Event.Durable common core: id, created, type, durable, data.
        // seq lives only inside durable; there is no top-level seq upstream.
        let v = log_entry_wire(7, "session.created", json!({"sessionID": "ses_1", "slug": "s"}), 42);
        assert_eq!(keys(&v), BTreeSet::from(["created", "data", "durable", "id", "type"]));
        assert!(v["id"].as_str().expect("id is a string").starts_with("evt_"));
        assert_eq!(v["created"], 42);
        assert_eq!(v["type"], "session.created");
        assert_eq!(v["data"], json!({"sessionID": "ses_1", "slug": "s"}));
        assert_eq!(keys(&v["durable"]), BTreeSet::from(["aggregateID", "seq", "version"]));
        assert_eq!(v["durable"], json!({"aggregateID": "ses_1", "seq": 7, "version": 1}));
    }

    #[test]
    fn log_entry_wire_version_two_and_missing_session_id() {
        // The five v2 session durable events carry version 2, all others 1.
        for ty in [
            "session.tool.success",
            "session.tool.failed",
            "session.instructions.updated",
            "session.forked",
            "session.deleted",
        ] {
            let v = log_entry_wire(1, ty, json!({"sessionID": "ses_1"}), 0);
            assert_eq!(v["durable"]["version"], 2, "{ty}");
        }
        let v = log_entry_wire(3, "session.step.ended", json!({"finish": "stop"}), 9);
        assert_eq!(v["durable"], json!({"aggregateID": "", "seq": 3, "version": 1}));
        let v = log_entry_wire(4, "session.step.ended", json!("payload"), 9);
        assert_eq!(v["durable"]["aggregateID"], "");
        assert_eq!(v["data"], "payload");
    }

    #[test]
    fn log_entry_wire_synced_marker_exact_keys() {
        // EventLog.Synced: required type + aggregateID, optional seq; no
        // id/created/durable/data keys.
        let v = log_entry_wire(11, "log.synced", json!({"sessionID": "ses_9"}), 99);
        assert_eq!(keys(&v), BTreeSet::from(["aggregateID", "seq", "type"]));
        assert_eq!(v, json!({"type": "log.synced", "aggregateID": "ses_9", "seq": 11}));
        let v = log_entry_wire(12, "log.synced", json!({"aggregateID": "agg_1", "sessionID": "ses_9"}), 0);
        assert_eq!(v["aggregateID"], "agg_1");
    }

    #[test]
    fn machine_invite_wire_exact_keys() {
        // Machine.Invite: name, join, expires, reach — all required, no extras.
        let reach = json!([{"type": "url", "url": "https://example.com:4096"}]);
        let v = machine_invite_wire("build-box", "ocjoin_abc", 1730000000000, reach.clone());
        assert_eq!(keys(&v), BTreeSet::from(["expires", "join", "name", "reach"]));
        assert_eq!(v["name"], "build-box");
        assert_eq!(v["join"], "ocjoin_abc");
        assert_eq!(v["expires"], json!(1730000000000i64));
        assert_eq!(v["reach"], reach);
    }

    #[test]
    fn machine_info_wire_minimal_exact_keys() {
        // Machine.Info required: id + status; minimal status is unpaired.
        let v = machine_info_wire("build-box");
        assert_eq!(keys(&v), BTreeSet::from(["id", "status"]));
        assert_eq!(v["id"], "build-box");
        assert_eq!(v["status"], json!({"type": "unpaired"}));
        assert_eq!(keys(&v["status"]), BTreeSet::from(["type"]));
    }

    #[test]
    fn project_wire_required_keys_with_and_without_name() {
        // Project required: id, canonical, time{created,updated,active}, sandboxes.
        let v = project_wire("global", "/tmp/proj", Some("proj"));
        assert_eq!(keys(&v), BTreeSet::from(["canonical", "id", "name", "sandboxes", "time"]));
        assert_eq!(v["id"], "global");
        assert_eq!(v["canonical"], "/tmp/proj");
        assert_eq!(v["name"], "proj");
        assert_eq!(v["sandboxes"], json!([]));
        assert_eq!(keys(&v["time"]), BTreeSet::from(["active", "created", "updated"]));
        assert!(v["time"]["created"].is_number());
        assert_eq!(v["time"]["created"], v["time"]["updated"]);
        assert_eq!(v["time"]["created"], v["time"]["active"]);

        // `name: None` omits the key entirely (never null).
        let v = project_wire("p1", "/srv", None);
        assert_eq!(keys(&v), BTreeSet::from(["canonical", "id", "sandboxes", "time"]));
        assert_eq!(v["canonical"], "/srv");
    }

    #[test]
    fn machine_not_found_exact_keys_and_messages() {
        // MachineNotFoundErrorEncoded: exactly {_tag, machine, message}.
        let v = machine_not_found("build-box", None);
        assert_eq!(keys(&v), BTreeSet::from(["_tag", "machine", "message"]));
        assert_eq!(v["_tag"], "MachineNotFoundError");
        assert_eq!(v["machine"], "build-box");
        assert_eq!(v["message"], "No machine named \"build-box\".");

        // Workspace variant (r6 §4.7): same machine field, workspace wording.
        let v = machine_not_found("wrk_nope", Some("wrk_nope"));
        assert_eq!(keys(&v), BTreeSet::from(["_tag", "machine", "message"]));
        assert_eq!(v["_tag"], "MachineNotFoundError");
        assert_eq!(v["machine"], "wrk_nope");
        assert_eq!(v["message"], "No workspace named \"wrk_nope\".");
    }
}

/// `Tool.FileContent` (`docs/spec/openapi.json`, also `Tool.FileContent_1`):
/// required `type: "file"`, `uri`, `mime`; optional `name` (string|null).
/// No `source`/`bytes`/`data` keys — those belong to the user-message
/// `Prompt.FileAttachment`/`Prompt.MediaFileAttachment` shapes instead.
/// Reached via `Tool.Content` in `Session.Message.ToolState.Completed`
/// `content[]` of an assistant `tool` part (`Session.Message.Assistant.Tool`).
///
/// Wire form of the upstream media reference in
/// `packages/server/test/media.test.ts:153` (content part):
/// `{type: "file", uri: media(png), mime: "image/png", name: "shot.png"}`
/// where `media(png)` is `` `media:${sha256hex}` `` (line 85). `hash` here
/// is that bare lowercase-hex SHA-256, so `uri` is `media:<hash>`.
/// `name: None` omits the key entirely (never `null`).
#[allow(dead_code)]
pub fn media_ref_wire(hash: &str, mime: &str, name: Option<&str>) -> Value {
    let mut map = serde_json::Map::new();
    map.insert("type".into(), Value::String("file".into()));
    map.insert("uri".into(), Value::String(format!("media:{hash}")));
    map.insert("mime".into(), Value::String(mime.into()));
    if let Some(name) = name {
        map.insert("name".into(), Value::String(name.into()));
    }
    Value::Object(map)
}

/// Minimal `Prompt.FileAttachment` (`docs/spec/openapi.json`,
/// `additionalProperties: false`): required `data` (`Prompt.Base64`),
/// `mime`, `source` (`Prompt.FileSource` union: `{type: "inline"}` |
/// `{type: "uri", uri}`); optional `name`/`description`/`mention` omitted
/// (no parameters for them here). Emits the inline source — cf. upstream
/// `media.test.ts` user files
/// `{data: png, mime: "image/png", source: {type: "inline"}, name: "shot.png"}`.
#[allow(dead_code)]
pub fn file_attachment_data_wire(mime: &str, data_b64: &str) -> Value {
    serde_json::json!({
        "data": data_b64,
        "mime": mime,
        "source": {"type": "inline"},
    })
}

#[cfg(test)]
mod media_wire_tests {
    use super::*;
    use serde_json::json;
    use std::collections::BTreeSet;

    fn mkeys(v: &Value) -> BTreeSet<&str> {
        v.as_object().expect("wire is an object").keys().map(String::as_str).collect()
    }

    #[test]
    fn media_ref_wire_with_name_exact_keys() {
        // Tool.FileContent media ref (media.test.ts:153): type/uri/mime/name.
        let hash = "a".repeat(64);
        let v = media_ref_wire(&hash, "image/png", Some("shot.png"));
        assert_eq!(
            v,
            json!({
                "type": "file",
                "uri": format!("media:{hash}"),
                "mime": "image/png",
                "name": "shot.png",
            })
        );
        assert_eq!(mkeys(&v), BTreeSet::from(["mime", "name", "type", "uri"]));
    }

    #[test]
    fn media_ref_wire_without_name_omits_name_key() {
        let v = media_ref_wire("abc123", "text/plain", None);
        assert_eq!(mkeys(&v), BTreeSet::from(["mime", "type", "uri"]));
        assert_eq!(v, json!({"type": "file", "uri": "media:abc123", "mime": "text/plain"}));
        assert!(!v.as_object().expect("object").contains_key("name"));
    }

    #[test]
    fn file_attachment_data_wire_exact_keys_inline_source() {
        // Prompt.FileAttachment minimal: required data/mime/source only.
        let v = file_attachment_data_wire("image/png", "iVBORw0KGgo=");
        assert_eq!(mkeys(&v), BTreeSet::from(["data", "mime", "source"]));
        assert_eq!(
            v,
            json!({"data": "iVBORw0KGgo=", "mime": "image/png", "source": {"type": "inline"}})
        );
        assert_eq!(mkeys(&v["source"]), BTreeSet::from(["type"]));
        assert_eq!(v["source"]["type"], "inline");
    }
}

/// `400 InvalidRequestErrorEncoded` with optional `kind`/`field`
/// (`docs/spec/openapi.json`: required `_tag`/`message`, optional
/// `kind`/`field` strings, `additionalProperties: false`).
///
/// Distinct from [`invalid_request`] only in emitting those optional keys:
/// `fields` entries other than `kind`/`field`, and null values, are dropped;
/// an empty (or all-dropped) slice yields exactly `invalid_request(msg)`.
/// Upstream uses both together, e.g. `{kind: "Payload"}` for decode
/// failures (`schema-error.test.ts`) and `{kind: "invalid_name",
/// field: "name"}` (`machine-routes.test.ts`).
#[allow(dead_code)]
pub fn invalid_request_wire(msg: &str, fields: &[(&str, Value)]) -> Value {
    let extra: Vec<(&str, Value)> = fields
        .iter()
        .filter(|(key, value)| (*key == "kind" || *key == "field") && !value.is_null())
        .map(|(key, value)| (*key, value.clone()))
        .collect();
    err_body("InvalidRequestError", msg, extra)
}

/// `404 LocationNotFoundErrorEncoded` (`docs/spec/openapi.json`): exactly
/// `{_tag, location: {directory}, message}`, where `location` is
/// `Location.PublicRef` (only `directory`, required) and `message` is
/// `"Location not found: <directory>"` verbatim (upstream
/// `packages/server/src/location.ts` `locationErrors`; pinned by
/// `fetch.test.ts` missing-folder/deleted-directory cases).
///
/// Pure wire constructor: `directory` is emitted as given (no stat, no
/// absolutizing). `config::location_error` already covers the
/// exists-check + absolutize case and builds this same body via
/// `err_body`; [`not_found`] cannot be used here because `location` is
/// an object, not a string id.
#[allow(dead_code)]
pub fn location_not_found_wire(directory: &str) -> Value {
    err_body(
        "LocationNotFoundError",
        &format!("Location not found: {directory}"),
        vec![("location", serde_json::json!({"directory": directory}))],
    )
}

/// `503 ServiceUnavailableErrorEncoded` (`docs/spec/openapi.json`):
/// required `_tag`/`message`, optional `service` string — emitted here
/// verbatim (upstream tests pin `{_tag, service: "shell"}` in
/// `session-shell.test.ts`, `"vcs"`/`"pty"` likewise; the no-service
/// variant stays covered by `err_body("ServiceUnavailableError", msg,
/// vec![])`).
#[allow(dead_code)]
pub fn service_unavailable_wire(service: &str, msg: &str) -> Value {
    err_body("ServiceUnavailableError", msg, vec![("service", Value::String(service.into()))])
}

/// Unsupported-content failure. There is no `UnsupportedContent*` schema
/// among the `*ErrorEncoded` schemas in `docs/spec/openapi.json` (the
/// only unsupported-flavoured tags are `UnsupportedModelErrorEncoded`,
/// `{_tag, providerID, modelID, capability, message}`, and
/// `PtyFeatureUnsupportedErrorEncoded`, `{_tag, feature, message}` —
/// neither is a generic content error, and neither can be built from a
/// single detail string without fabricating fields). Upstream
/// `unsupportedContent(route, role, types)`
/// (`packages/ai/src/protocols/shared.ts`) lowers exactly to an
/// invalid-request error carrying the full detail message, so the wire
/// shape is `InvalidRequestErrorEncoded` (`{_tag, message}`) with
/// `detail` as `message` verbatim — i.e. this is [`invalid_request`]
/// under a named alias, adding no keys. (The client-side
/// `UnsupportedContentType` reason in `packages/client` is not an HTTP
/// wire body and is deliberately not reproduced here.)
#[allow(dead_code)]
pub fn unsupported_content_wire(detail: &str) -> Value {
    invalid_request(detail)
}

#[cfg(test)]
mod residual_error_wire_tests {
    use super::*;
    use serde_json::json;
    use std::collections::BTreeSet;

    fn ekeys(v: &Value) -> BTreeSet<&str> {
        v.as_object().expect("error body is an object").keys().map(String::as_str).collect()
    }

    #[test]
    fn invalid_request_wire_empty_fields_matches_invalid_request() {
        let v = invalid_request_wire("bad input", &[]);
        assert_eq!(ekeys(&v), BTreeSet::from(["_tag", "message"]));
        assert_eq!(v, invalid_request("bad input"));
    }

    #[test]
    fn invalid_request_wire_field_and_kind_exact_keys() {
        let v = invalid_request_wire("diff `from` must be a user message", &[("field", json!("from"))]);
        assert_eq!(ekeys(&v), BTreeSet::from(["_tag", "field", "message"]));
        assert_eq!(v["_tag"], "InvalidRequestError");
        assert_eq!(v["field"], "from");

        let v = invalid_request_wire("bad payload", &[("kind", json!("Payload")), ("field", json!("types"))]);
        assert_eq!(ekeys(&v), BTreeSet::from(["_tag", "field", "kind", "message"]));
        assert_eq!(v["kind"], "Payload");
        assert_eq!(v["field"], "types");
    }

    #[test]
    fn invalid_request_wire_drops_unknown_and_null_fields() {
        // `additionalProperties: false`: unknown keys and null optionals
        // are omitted rather than emitted.
        let v = invalid_request_wire("nope", &[("bogus", json!(1)), ("kind", Value::Null), ("_tag", json!("EvilError"))]);
        assert_eq!(ekeys(&v), BTreeSet::from(["_tag", "message"]));
        assert_eq!(v["_tag"], "InvalidRequestError");
    }

    #[test]
    fn location_not_found_wire_exact_shape() {
        // LocationNotFoundErrorEncoded: {_tag, location:{directory}, message}.
        let v = location_not_found_wire("/tmp/missing-proj");
        assert_eq!(ekeys(&v), BTreeSet::from(["_tag", "location", "message"]));
        assert_eq!(
            v,
            json!({
                "_tag": "LocationNotFoundError",
                "location": {"directory": "/tmp/missing-proj"},
                "message": "Location not found: /tmp/missing-proj",
            })
        );
        assert_eq!(ekeys(&v["location"]), BTreeSet::from(["directory"]));
    }

    #[test]
    fn service_unavailable_wire_exact_keys() {
        // ServiceUnavailableErrorEncoded with service: {_tag, message, service}.
        let v = service_unavailable_wire("shell", "host has no execution plane");
        assert_eq!(ekeys(&v), BTreeSet::from(["_tag", "message", "service"]));
        assert_eq!(v["_tag"], "ServiceUnavailableError");
        assert_eq!(v["service"], "shell");
        assert_eq!(v["message"], "host has no execution plane");
    }

    #[test]
    fn unsupported_content_wire_is_invalid_request_shape() {
        // No distinct UnsupportedContent* tag in the spec: the upstream
        // unsupportedContent() failure is an InvalidRequestError body.
        let detail = "Unsupported fetched image content type: image/png";
        let v = unsupported_content_wire(detail);
        assert_eq!(ekeys(&v), BTreeSet::from(["_tag", "message"]));
        assert_eq!(v, invalid_request(detail));
        assert_eq!(v["_tag"], "InvalidRequestError");
        assert_eq!(v["message"], detail);
    }
}
