use crate::events::EventBus;
use crate::providers::Registry;
use crate::storage::Db;
use crate::tools;
use crate::types::*;
// Re-exported so the `failedMessageDecode` parity seam is reachable as
// `session::{error_ref, message_decode_error_body}` as well as via `types`.
pub use crate::types::{error_ref, message_decode_error_body};
use anyhow::Context;
use futures_util::StreamExt;
use serde_json::Value;
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

pub struct SessionState {
    pub info: Value,
    pub messages: Vec<Value>,
}

/// One pending (not yet delivered) inbox item for a session, in the
/// spec `Session.Inbox.*` model (`Session.Inbox.Item` = User |
/// Synthetic | Compaction | Move). `id` carries the `msg_` prefix
/// (`Session.Message.ID`, as in upstream): when a `user` item is
/// delivered its id becomes the user message id (see
/// [`Engine::run_prompt`]). `kind` is one of `user` / `synthetic` /
/// `compaction` / `move` ([`INBOX_KINDS`]); `delivery` is `steer` or
/// `queue` ([`INBOX_DELIVERIES`], default `steer`). Storage is the
/// in-memory `Engine::inbox` map, written through to the `inbox_items`
/// table (`Db::insert_inbox` / `delete_inbox` / `set_inbox_delivery` /
/// `mark_inbox_consumed`) on every mutation and hydrated back from it
/// on load, so pending items survive a restart.
#[derive(Clone, Debug, PartialEq)]
pub struct InboxItem {
    pub id: String,
    pub session_id: String,
    pub kind: String,
    pub payload: Value,
    pub delivery: String,
    pub time_created: i64,
}

impl InboxItem {
    /// Wire shape `Session.Inbox.Item`:
    /// `{id, sessionID, time: {created}, type, payload, delivery}`
    /// (exactly the variant fields; `type` is the spec name for `kind`).
    pub fn to_wire(&self) -> Value {
        serde_json::json!({
            "id": self.id,
            "sessionID": self.session_id,
            "time": {"created": self.time_created},
            "type": self.kind,
            "payload": self.payload,
            "delivery": self.delivery,
        })
    }

    /// Parse the wire shape ([`InboxItem::to_wire`], as returned by
    /// `Db::list_inbox`) back into an item; `None` without a usable
    /// `id`/`sessionID`. Kind/delivery are normalized like
    /// [`Engine::enqueue`]; a missing payload/`time.created` defaults
    /// to null/0.
    pub fn from_wire(wire: &Value) -> Option<Self> {
        let id = wire.get("id")?.as_str().filter(|s| !s.is_empty())?;
        let session_id = wire
            .get("sessionID")
            .or_else(|| wire.get("session_id"))?
            .as_str()
            .filter(|s| !s.is_empty())?;
        let kind = wire.get("type").or_else(|| wire.get("kind")).and_then(|v| v.as_str()).unwrap_or("");
        let delivery = wire.get("delivery").and_then(|v| v.as_str()).unwrap_or("");
        let time_created = wire
            .pointer("/time/created")
            .and_then(|v| v.as_i64())
            .or_else(|| wire.get("time_created").and_then(|v| v.as_i64()))
            .or_else(|| wire.get("created").and_then(|v| v.as_i64()))
            .unwrap_or(0);
        Some(Self {
            id: id.to_string(),
            session_id: session_id.to_string(),
            kind: normalize_inbox_kind(kind),
            payload: wire.get("payload").cloned().unwrap_or(Value::Null),
            delivery: normalize_inbox_delivery(delivery),
            time_created,
        })
    }
}

/// `Session.Inbox.*` variant kinds accepted by [`Engine::enqueue`].
pub const INBOX_KINDS: &[&str] = &["user", "synthetic", "compaction", "move"];

/// `Session.Inbox.Delivery` values accepted by [`Engine::enqueue`] /
/// [`Engine::patch_inbox`].
#[allow(dead_code)]
pub const INBOX_DELIVERIES: &[&str] = &["steer", "queue"];

/// Normalize an inbox kind: known kinds pass through, anything else
/// falls back to `user` (the only kind `run_prompt` delivers).
fn normalize_inbox_kind(kind: &str) -> String {
    if INBOX_KINDS.contains(&kind) {
        kind.to_string()
    } else {
        "user".to_string()
    }
}

/// Normalize a delivery mode: `queue` passes through, anything else
/// (including empty/absent) is the spec default, `steer`.
fn normalize_inbox_delivery(delivery: &str) -> String {
    if delivery == "queue" {
        "queue".to_string()
    } else {
        "steer".to_string()
    }
}

/// Text carried by an inbox payload: a bare string payload, or an
/// object's `text` field (`Session.Inbox.UserPayload` /
/// `SyntheticPayload`); empty when neither shape applies.
fn inbox_payload_text(payload: &Value) -> String {
    match payload {
        Value::String(s) => s.clone(),
        _ => payload.get("text").and_then(|v| v.as_str()).unwrap_or("").to_string(),
    }
}

/// File attachments carried by an inbox payload (`files`, falling
/// back to `attachments`): the raw array entries, unvalidated —
/// [`Engine::externalize_attachments`] decides what is storable.
/// Empty when the payload carries neither key as an array.
fn inbox_payload_files(payload: &Value) -> Vec<Value> {
    payload
        .get("files")
        .filter(|v| v.is_array())
        .or_else(|| payload.get("attachments").filter(|v| v.is_array()))
        .and_then(|v| v.as_array())
        .cloned()
        .unwrap_or_default()
}

/// Upstream `failedMessageDecode` log line (`handlers/session-error.ts`):
/// `failed to decode session message` annotated `{ref, sessionID,
/// messageID}`. `ref_id` must be the same [`error_ref`] value passed to
/// [`message_decode_error_body`] so log and response correlate. The
/// `ref` field name needs a string literal in `tracing` (`ref` is a
/// Rust keyword). Wired at the stored-message decode site in
/// `db_messages_with_rowids`; see there for why that site logs but
/// preserves its existing fallback instead of surfacing the body.
pub fn log_message_decode_failure(ref_id: &str, session_id: &str, message_id: &str) {
    tracing::error!(
        "ref" = %ref_id,
        sessionID = %session_id,
        messageID = %message_id,
        "failed to decode session message"
    );
}

/// Session-scoped failure mirroring the wire errors the HTTP layer maps:
/// `NotFound` to `404 {"_tag": "SessionNotFoundError", "sessionID": ...}`,
/// `MessageNotFound` to `404 {"_tag": "MessageNotFoundError",
/// "sessionID": <path session>, "messageID": ...}` (the session id is the
/// caller's path parameter; only the message id travels in the variant),
/// and the `move_session` destination variants to `400
/// {"_tag": "InvalidRequestError", "message": ...}` with the messages
/// `Directory does not exist: {abs}` / `Not a directory: {abs}` (upstream
/// `handlers/session.ts` `session.move`, verbatim).
#[derive(Debug)]
pub enum SessionError {
    NotFound(String),
    /// Move destination (absolute, resolved) does not exist.
    DirMissing(String),
    /// Move destination (absolute, resolved) exists but is not a directory.
    NotDir(String),
    /// Revert boundary (or commit target) message id, absent from the
    /// session's durable messages.
    MessageNotFound(String),
    /// `commit_revert` was called with no revert staged on the session.
    NoRevertStaged,
    /// A synchronous DB write failed with a *permanent* storage
    /// error (r43 propagation table: `13 FULL`, `8 READONLY`,
    /// `11 CORRUPT`, `26 NOTADB`, `14 CANTOPEN`). Carries the raw
    /// (rusqlite) chain text; the HTTP layer maps it via
    /// `types::db_error_body` to upstream's
    /// `500 {"_tag":"UnknownError","message":"Storage …","ref":…}`
    /// defect shape (r27-defect §5.1-5.2, r28-2 FULL leg, r43
    /// generalization). Transient failures (`5 BUSY`, `6 LOCKED`,
    /// `10 IOERR`) are never carried here — memory-first sites
    /// swallow+log those instead (see `storage_permanent_error`).
    Storage(String),
}

impl std::fmt::Display for SessionError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            SessionError::NotFound(id) => write!(f, "session not found: {id}"),
            SessionError::DirMissing(abs) => write!(f, "Directory does not exist: {abs}"),
            SessionError::NotDir(abs) => write!(f, "Not a directory: {abs}"),
            SessionError::MessageNotFound(id) => write!(f, "message not found: {id}"),
            SessionError::NoRevertStaged => write!(f, "no staged revert"),
            SessionError::Storage(message) => write!(f, "{message}"),
        }
    }
}

impl std::error::Error for SessionError {}

/// Map an anyhow DB error to [`SessionError::Storage`] iff it is a
/// *permanent* storage failure (r43 propagation table, see
/// `storage::is_permanent_storage_error`); `None` otherwise, so
/// callers keep their existing fallback (usually `NotFound` for
/// `update_info` failures, whose only other failure mode is a
/// missing session).
///
/// Propagation table (r43, generalizing r28-2's FULL-only rule):
///
/// | class | codes | synchronous HTTP sites | async/detached sites |
/// |---|---|---|---|
/// | permanent | 13 FULL, 8 READONLY, 11 CORRUPT, 26 NOTADB, 14 CANTOPEN | propagate `Storage` → typed `500 UnknownError` (`types::db_error_body` over the chain text) | log only (`record_event` all codes; unchecked `push_message` keeps its FULL-only RAM annotation) |
/// | transient | 5 BUSY, 6 LOCKED, 10 IOERR | swallow+log, memory-first fallthrough (pre-existing behaviour) | log only |
/// | other | any other DB error | existing per-site fallback (usually `NotFound`) | log only |
///
/// Synchronous call sites using this helper: `create_session_with`,
/// `delete`, `patch_session` (both writes), `move_session` (top
/// level; moved children log+skip as before), checked inbox
/// enqueue/cancel/patch, `push_message_checked` (via
/// `push_message_inner`), `set_revert_state` (both writes) and
/// `truncate_messages_after`. The carried text is the full anyhow
/// chain (`{err:#}`), so context-wrapped failures (`update_info`'s
/// `"persist session"`) still carry the rusqlite text that
/// `types::db_error_message` maps to the upstream storage message.
fn storage_permanent_error(err: &anyhow::Error) -> Option<SessionError> {
    crate::storage::is_permanent_storage_error(err).then(|| SessionError::Storage(format!("{err:#}")))
}

/// `record_event` failure line (r43): event type, session id,
/// primary storage `code`, its class (`permanent`/`transient`/
/// `other`) and the static upstream message for the code. Pure
/// formatter (like `main::format_defect_log_line`) so the pin test
/// is deterministic without capturing `tracing` emits — and by
/// construction it cannot leak the event payload, which never
/// reaches this function.
fn format_record_event_failure(ty: &str, session_id: &str, code: Option<i32>) -> String {
    let class = crate::types::storage_code_class(code);
    let message = code.and_then(crate::types::storage_failure_message_for_code).unwrap_or("other");
    format!("failed to persist event {ty} for session {session_id} storage_code={code:?} class={class} storage_message={message}")
}

/// Detached-`run_prompt` panic line (r43): session id only — the
/// panic payload is deliberately dropped unlogged (it can embed
/// request/prompt data), mirroring `main::catch_defect`.
fn format_run_prompt_panic_log_line(session_id: &str) -> String {
    format!("run_prompt panicked session={session_id}")
}

/// Lock `m`, recovering the inner value if a previous holder
/// panicked while holding it (poisoned mutex) instead of cascading
/// that panic to every later caller. Same pattern `routes_misc`
/// already uses tree-wide (`unwrap_or_else(|e| e.into_inner())`,
/// r33 §1.2). The recovered state may be mid-mutation if the
/// panicking holder was interrupted mid-write; that is accepted
/// here because these maps/sets/connection mirror durable DB
/// state (re-derivable on reload) and the alternative — panic on
/// every subsequent request until restart (dev/test profile) — is
/// strictly worse. Under `panic = "abort"` the first panic aborts
/// the process regardless, so this is inert there; under
/// `panic = "unwind"` it recovers as described.
pub(crate) fn lock_unpoisoned<T>(m: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

/// Message types accepted by the `type` filter of
/// [`Engine::list_messages_page_ordered`]: upstream `SessionMessagesQuery.type`
/// (`packages/protocol/src/groups/message.ts`), keyed by
/// `SessionMessage.Type`. Matching is exact and case-sensitive; anything else
/// (including `"tool"`, `"User"` and `""`) is
/// [`MessageListError::InvalidType`].
pub const VALID_MESSAGE_TYPES: &[&str] = &[
    "agent-switched",
    "model-switched",
    "location-switched",
    "user",
    "synthetic",
    "system",
    "skill",
    "shell",
    "assistant",
    "compaction",
    "idle",
];

/// Page order for [`Engine::list_messages_page_ordered`]: `asc` walks durable
/// (insertion) sequence order, `desc` its reverse. Upstream default: `desc`.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum MessageOrder {
    Asc,
    #[default]
    Desc,
}

impl MessageOrder {
    pub fn as_str(self) -> &'static str {
        match self {
            MessageOrder::Asc => "asc",
            MessageOrder::Desc => "desc",
        }
    }

    /// Parse an `order` query value; anything but exactly `asc`/`desc` is
    /// [`MessageListError::InvalidOrder`].
    pub fn from_query(value: &str) -> Result<Self, MessageListError> {
        match value {
            "asc" => Ok(MessageOrder::Asc),
            "desc" => Ok(MessageOrder::Desc),
            other => Err(MessageListError::InvalidOrder(other.to_string())),
        }
    }

    fn flipped(self) -> Self {
        match self {
            MessageOrder::Asc => MessageOrder::Desc,
            MessageOrder::Desc => MessageOrder::Asc,
        }
    }
}

/// Why a message page could not be listed. The HTTP layer maps
/// `InvalidType`/`InvalidOrder` to `400 {"_tag": "InvalidRequestError", ...}`
/// and `InvalidCursor` to `400 {"_tag": "InvalidCursorError", ...}`.
#[derive(Debug, PartialEq, Eq)]
pub enum MessageListError {
    InvalidType(String),
    InvalidOrder(String),
    InvalidCursor(String),
}

impl std::fmt::Display for MessageListError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            MessageListError::InvalidType(t) => write!(f, "unknown message type: {t:?}"),
            MessageListError::InvalidOrder(o) => write!(f, "unknown message order: {o:?}"),
            MessageListError::InvalidCursor(m) => write!(f, "invalid cursor: {m}"),
        }
    }
}

impl std::error::Error for MessageListError {}

/// Why a session turn diff could not be served (upstream
/// `Session.diff` in `core/src/session/diff.ts`, mapped by
/// `handlers/session.ts` `session.diff`). The HTTP layer maps
/// `SessionNotFound` to `404 SessionNotFoundError`,
/// `MessageNotFound` to `404 MessageNotFoundError`, and `TurnRange`
/// to `400 InvalidRequestError{message, field}` — see
/// [`SessionDiffError::to_wire`] for the exact bodies (the server
/// test asserts `{_tag: "InvalidRequestError", field: "from"}` for a
/// non-user `from`, and `{_tag: "MessageNotFoundError"}` for an
/// unknown `from`).
#[derive(Debug, PartialEq, Eq)]
pub enum SessionDiffError {
    /// Session id absent (memory and DB); checked before any
    /// message resolution, matching upstream `Session.diff`
    /// (`result.get(sessionID)` first).
    SessionNotFound(String),
    /// `from`/`to` message id absent from this session's durable
    /// messages (ids are session-scoped upstream).
    MessageNotFound { session_id: String, message_id: String },
    /// Range rejected (`Session.TurnRangeError`): `field` is the
    /// offending query parameter (`"from"`/`"to"`), `message` the
    /// upstream text (`Message {id} is not a user message`,
    /// `Message {last} precedes {anchor}`, or
    /// `Turn range spans a location change`).
    TurnRange { field: &'static str, message: String },
}

impl std::fmt::Display for SessionDiffError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            SessionDiffError::SessionNotFound(id) => write!(f, "Session not found: {id}"),
            SessionDiffError::MessageNotFound { message_id, .. } => write!(f, "Message not found: {message_id}"),
            SessionDiffError::TurnRange { message, .. } => write!(f, "{message}"),
        }
    }
}

impl std::error::Error for SessionDiffError {}

impl SessionDiffError {
    /// HTTP status the route should answer with (upstream
    /// `httpApiStatus` on the mapped wire errors).
    pub fn http_status(&self) -> u16 {
        match self {
            SessionDiffError::SessionNotFound(_) | SessionDiffError::MessageNotFound { .. } => 404,
            SessionDiffError::TurnRange { .. } => 400,
        }
    }

    /// Exact wire body (`handlers/session.ts` + `session-error.ts`):
    /// `SessionNotFoundError{sessionID, message}`, where the
    /// `message` strings are upstream's verbatim
    /// (`Session not found: {id}` / `Message not found: {id}` /
    /// the `TurnRangeError` message).
    pub fn to_wire(&self) -> Value {
        match self {
            SessionDiffError::SessionNotFound(id) => serde_json::json!({
                "_tag": "SessionNotFoundError",
                "sessionID": id,
                "message": format!("Session not found: {id}"),
            }),
            SessionDiffError::MessageNotFound { session_id, message_id } => serde_json::json!({
                "_tag": "MessageNotFoundError",
                "sessionID": session_id,
                "messageID": message_id,
                "message": format!("Message not found: {message_id}"),
            }),
            SessionDiffError::TurnRange { field, message } => serde_json::json!({
                "_tag": "InvalidRequestError",
                "message": message,
                "field": field,
            }),
        }
    }
}

/// Creation inputs (wire-shaped values, as accepted by POST /api/session).
#[derive(Default, Clone)]
pub struct CreateSessionInput {
    pub parent_id: Option<String>,
    pub location: Option<Value>,
    pub agent: Option<String>,
    pub model: Option<Value>,
    pub title: Option<String>,
    pub metadata: Option<Value>,
    pub permissions: Option<Value>,
}

/// `parentID` list filter: `Any` includes every session, `Root` only
/// sessions without a parent, `ChildrenOf(id)` only that parent's children.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ParentFilter<'a> {
    Any,
    Root,
    ChildrenOf(&'a str),
}

pub struct Engine {
    pub registry: Arc<Registry>,
    pub bus: EventBus,
    pub db: Arc<Db>,
    pub directory: String,
    pub sessions: Mutex<HashMap<String, SessionState>>,
    pub cancelled: Mutex<HashSet<String>>,
    /// Sessions with a `run_prompt` call currently in flight in this
    /// process (see [`Engine::is_running`]). In-memory only.
    pub running: Mutex<HashSet<String>>,
    /// Pending inbox items per session id, oldest first (insertion
    /// order). In-memory only; see [`InboxItem`].
    pub inbox: Mutex<HashMap<String, Vec<InboxItem>>>,
}

/// Per-file diff reconstructed from recorded `write`/`edit` tool
/// inputs over one message range (see
/// `Engine::reconstruct_diffs`). `before`/`after` are the file
/// contents reconstructed from those inputs at the range
/// boundaries: a `write` sets the known content outright, an `edit`
/// replaces its `oldString` in the known content (all occurrences
/// with `replaceAll`, else the first — the `edit` tool requires a
/// unique match). When no prior recorded `write`/`edit` establishes
/// the content, an `edit`'s fragments are all that is known, so
/// `before` is its `oldString` and `after` its `newString`; an edit
/// whose `oldString` is absent from the known content leaves that
/// content unchanged (the `+`/`-` patch and line counts still record
/// the attempt). There are no stored file snapshots in this engine,
/// so this is honest reconstruction from tool inputs only.
struct ReconstructedDiff {
    file: String,
    before: String,
    after: String,
    patch: String,
    additions: u64,
    deletions: u64,
    modified: bool,
}

impl ReconstructedDiff {
    /// `{file, before, after, patch, additions, deletions}` — the
    /// shape returned by `diff_for_turn` / `diff_since`.
    fn to_value(&self) -> Value {
        serde_json::json!({
            "file": self.file,
            "before": self.before,
            "after": self.after,
            "patch": self.patch,
            "additions": self.additions,
            "deletions": self.deletions,
        })
    }

    /// Spec `FileDiff.Info` projection (`file`, `patch`,
    /// `additions`, `deletions`, `status`) returned by `diff_turns`:
    /// `before`/`after` dropped, `status` derived from whether the
    /// file was re-written or edited within the range.
    fn to_spec_value(&self) -> Value {
        serde_json::json!({
            "file": self.file,
            "patch": self.patch,
            "additions": self.additions,
            "deletions": self.deletions,
            "status": if self.modified { "modified" } else { "added" },
        })
    }
}

/// The recorded `write`/`edit` tool calls in one assistant message,
/// as `(name, file, input)` triples in content order. The file is
/// the input's `filePath` (falling back to `path`, then `file`);
/// calls without a non-empty file are skipped.
fn recorded_file_ops(m: &Value) -> Vec<(&str, String, &Value)> {
    if message_role(m) != "assistant" {
        return Vec::new();
    }
    let Some(parts) = m.get("content").and_then(|v| v.as_array()) else {
        return Vec::new();
    };
    let mut ops = Vec::new();
    for part in parts {
        if part.get("type").and_then(|v| v.as_str()) != Some("tool") {
            continue;
        }
        let name = part.get("name").and_then(|v| v.as_str()).unwrap_or("");
        if !matches!(name, "write" | "edit") {
            continue;
        }
        let Some(input) = part.pointer("/state/input").filter(|v| v.is_object()).or_else(|| part.get("input")) else {
            continue;
        };
        let Some(file) = input
            .get("filePath")
            .or_else(|| input.get("path"))
            .or_else(|| input.get("file"))
            .and_then(|v| v.as_str())
            .filter(|s| !s.is_empty())
            .map(|s| s.to_string())
        else {
            continue;
        };
        ops.push((name, file, input));
    }
    ops
}

/// Apply one recorded `write`/`edit` call to the reconstructed
/// known-content map (see [`ReconstructedDiff`] for the rules).
fn apply_recorded_op_to_known(known: &mut HashMap<String, String>, file: &str, name: &str, input: &Value) {
    match name {
        "write" => {
            let content = input.get("content").and_then(|v| v.as_str()).unwrap_or("");
            known.insert(file.to_string(), content.to_string());
        }
        _ => {
            let old = input.get("oldString").and_then(|v| v.as_str()).unwrap_or("");
            let new = input.get("newString").and_then(|v| v.as_str()).unwrap_or("");
            match known.get_mut(file) {
                Some(current) if !old.is_empty() && current.contains(old) => {
                    if input.get("replaceAll").and_then(|v| v.as_bool()).unwrap_or(false) {
                        *current = current.replace(old, new);
                    } else {
                        *current = current.replacen(old, new, 1);
                    }
                }
                Some(_) => {}
                None => {
                    known.insert(file.to_string(), new.to_string());
                }
            }
        }
    }
}

/// Run `git -C <directory> <args>` best-effort: the trimmed first stdout
/// line when the command succeeds, else `None` (git absent, not a repo,
/// missing remote, ... — every failure falls through to the next key).
fn git_stdout_line(directory: &str, args: &[&str]) -> Option<String> {
    let output = std::process::Command::new("git")
        .arg("-C")
        .arg(directory)
        .args(args)
        .output()
        .ok()?;
    if !output.status.success() {
        return None;
    }
    String::from_utf8_lossy(&output.stdout)
        .lines()
        .next()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(|s| s.to_string())
}

/// `path` canonicalized when it exists, unchanged otherwise.
fn canonical_or_self(path: &Path) -> PathBuf {
    std::fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf())
}

/// Normalize a git origin URL to `https://<lowercase-host>/<path>`:
/// scp-like (`git@host:path`) and scheme/user/port URL forms collapse to
/// https, trailing slashes and a trailing `.git` are stripped, and path
/// case is preserved. Host-less values (local paths, `file:` URLs)
/// yield `None` so callers fall through to the checkout path.
fn normalize_git_origin(origin: &str) -> Option<String> {
    let value = origin.trim();
    if value.is_empty() || value.starts_with("file:") {
        return None;
    }
    let (host, path) = if let Some(rest) = value.split_once("://").map(|(_, rest)| rest) {
        let (authority, path) = match rest.find('/') {
            Some(i) => (&rest[..i], &rest[i + 1..]),
            None => (rest, ""),
        };
        let host_port = authority.rsplit('@').next().unwrap_or(authority);
        let host = if host_port.starts_with('[') {
            match host_port.find(']') {
                Some(end) => &host_port[..=end],
                None => host_port,
            }
        } else {
            host_port.split(':').next().unwrap_or("")
        };
        (host, path)
    } else {
        // scp-like form: [user@]host:path (the host part carries no '/').
        let (host_part, path) = value.split_once(':')?;
        if host_part.contains('/') {
            return None;
        }
        (host_part.rsplit('@').next().unwrap_or(host_part), path)
    };
    let mut pathname = path.trim_start_matches('/').trim_end_matches('/').to_string();
    if let Some(stripped) = pathname.strip_suffix(".git") {
        pathname = stripped.trim_end_matches('/').to_string();
    }
    if host.is_empty() || pathname.is_empty() {
        return None;
    }
    Some(format!("https://{}/{pathname}", host.to_ascii_lowercase()))
}

/// Normalized `origin` URL of the repository containing `directory`,
/// when the repo has a remote origin with a host.
fn git_origin_project_key(directory: &str) -> Option<String> {
    git_stdout_line(directory, &["remote", "get-url", "origin"]).and_then(|url| normalize_git_origin(&url))
}

/// Canonical path of the main checkout owning `directory`: the parent of
/// `git rev-parse --git-common-dir` when that differs from this
/// checkout's `--show-toplevel` (a linked worktree), else the toplevel.
/// A bare repository (no toplevel) keys on its common dir itself.
fn git_main_checkout(directory: &str) -> Option<PathBuf> {
    let common_dir = git_stdout_line(directory, &["rev-parse", "--git-common-dir"]).map(|s| {
        let path = PathBuf::from(s);
        let resolved = if path.is_absolute() {
            path
        } else {
            PathBuf::from(directory).join(path)
        };
        canonical_or_self(&resolved)
    });
    let toplevel = git_stdout_line(directory, &["rev-parse", "--show-toplevel"]).map(|s| canonical_or_self(&PathBuf::from(s)));
    match (common_dir, toplevel) {
        (Some(common), Some(toplevel)) => match common.parent() {
            Some(parent) if canonical_or_self(parent) != toplevel => Some(canonical_or_self(parent)),
            _ => Some(toplevel),
        },
        (None, Some(toplevel)) => Some(toplevel),
        (Some(common), None) => Some(common),
        (None, None) => None,
    }
}

/// Identity key hashed into a `proj_…` project id: the normalized git
/// origin URL when present, else the main checkout's canonical path,
/// else the canonical directory itself.
fn project_key_for_directory(directory: &str) -> String {
    if let Some(key) = git_origin_project_key(directory) {
        return key;
    }
    if let Some(main) = git_main_checkout(directory) {
        return main.display().to_string();
    }
    canonical_or_self(Path::new(directory)).display().to_string()
}

fn same_directory(a: &str, b: &str) -> bool {
    a == b
        || matches!(
            (std::fs::canonicalize(a), std::fs::canonicalize(b)),
            (Ok(x), Ok(y)) if x == y
        )
}

/// Project id for a root session at `directory` on a server rooted at
/// `server_directory`: `"global"` only for the server directory itself,
/// else `proj_<first 16 hex of sha256(project key)>` so equal origins
/// (and linked worktrees of one checkout) share an id across clones.
fn project_id_for_directory(directory: &str, server_directory: &str) -> String {
    if same_directory(directory, server_directory) {
        return "global".to_string();
    }
    let key = project_key_for_directory(directory);
    let digest = crate::storage::sha256_hex(key.as_bytes());
    format!("proj_{}", &digest[..16])
}

impl Engine {
    pub fn new(registry: Arc<Registry>, bus: EventBus, db: Arc<Db>, directory: String) -> Self {
        Self {
            registry,
            bus,
            db,
            directory,
            sessions: Mutex::new(HashMap::new()),
            cancelled: Mutex::new(HashSet::new()),
            running: Mutex::new(HashSet::new()),
            inbox: Mutex::new(HashMap::new()),
        }
    }

    pub fn default_model(&self) -> (String, String) {
        if let Some(m) = crate::config::load(&self.directory).model {
            if let Some((p, id)) = m.split_once('/') {
                return (p.into(), id.into());
            }
        }
        match self.registry.models_snapshot().first() {
            Some(m) => (m.provider_id.clone(), m.model_id.clone()),
            None => ("openrouter".into(), String::new()),
        }
    }

    /// Create a session. With `parent_id`, the parent must exist (otherwise
    /// [`SessionError::NotFound`]) and the child inherits the parent's
    /// location (and `directory`), agent, model, metadata and permissions
    /// for any of those the caller did not supply explicitly. A supplied
    /// `location` is ignored when a parent is given, matching upstream.
    /// `projectID` is inherited from the parent; without one it is
    /// `"global"` for the server directory, else `proj_…` derived from
    /// the directory's project key (see `project_id_for_directory`).
    pub fn create_session_with(&self, input: CreateSessionInput) -> Result<Value, SessionError> {
        let parent = match input.parent_id.as_deref() {
            Some(parent_id) => Some(
                self.find_info(parent_id)
                    .ok_or_else(|| SessionError::NotFound(parent_id.to_string()))?,
            ),
            None => None,
        };
        let location = parent
            .as_ref()
            .and_then(|p| p.get("location").cloned())
            .filter(|v| v.is_object())
            .or_else(|| input.location.clone().filter(|v| v.is_object()))
            .unwrap_or_else(|| serde_json::json!({"directory": self.directory}));
        let directory = location
            .get("directory")
            .and_then(|v| v.as_str())
            .map(|s| s.to_string())
            .unwrap_or_else(|| self.directory.clone());
        let agent = input
            .agent
            .clone()
            .or_else(|| {
                parent
                    .as_ref()
                    .and_then(|p| p.get("agent").and_then(|v| v.as_str()).map(|s| s.to_string()))
            })
            .unwrap_or_else(|| "build".into());
        let model = input
            .model
            .clone()
            .or_else(|| parent.as_ref().and_then(|p| p.get("model").cloned()));
        let metadata = input
            .metadata
            .clone()
            .or_else(|| parent.as_ref().and_then(|p| p.get("metadata").cloned()));
        let permissions = input
            .permissions
            .clone()
            .or_else(|| parent.as_ref().and_then(|p| p.get("permissions").cloned()));
        let project_id = parent
            .as_ref()
            .and_then(|p| p.get("projectID").and_then(|v| v.as_str()).map(|s| s.to_string()))
            .unwrap_or_else(|| project_id_for_directory(&directory, &self.directory));
        let id = gen_id("ses");
        let (pid, mid) = model
            .as_ref()
            .and_then(|m| Some((m.get("providerID")?.as_str()?.to_string(), m.get("id")?.as_str()?.to_string())))
            .unwrap_or_else(|| self.default_model());
        let now = now_ms();
        let mut info = serde_json::json!({
            "id": id, "projectID": project_id, "directory": directory,
            "location": location,
            "agent": agent,
            "model": {"id": mid, "providerID": pid},
            "title": input.title.clone().unwrap_or_default(), "cost": 0,
            "tokens": {"input":0,"output":0,"reasoning":0,"cache":{"read":0,"write":0}},
            "time": {"created": now, "updated": now}
        });
        if let Some(parent_id) = input.parent_id.as_deref() {
            info["parentID"] = serde_json::json!(parent_id);
        }
        if let Some(metadata) = metadata {
            info["metadata"] = metadata;
        }
        if let Some(permissions) = permissions {
            info["permissions"] = permissions;
        }
        if let Err(e) = self.db.upsert_session(&info) {
            tracing::error!("failed to persist session {id}: {e}");
            // HTTP-synchronous create: a permanent storage failure
            // (r43 table) surfaces as a
            // defect (500 UnknownError at the handler) instead of a
            // memory-only session. No memory insert/event happens.
            if let Some(storage_err) = storage_permanent_error(&e) {
                return Err(storage_err);
            }
        }
        lock_unpoisoned(&self.sessions).insert(
            id.clone(),
            SessionState {
                info: info.clone(),
                messages: Vec::new(),
            },
        );
        self.bus.session_event("session.created", &id, info.clone());
        self.record_event(&id, "session.created", &info);
        Ok(info)
    }

    /// Memory first, then the DB row (`storage::Db::get_session`).
    fn find_info(&self, id: &str) -> Option<Value> {
        if let Some(info) = self.get(id) {
            return Some(info);
        }
        self.db.get_session(id).ok().flatten()
    }

    /// Populate memory from `info` (already resolved via `find_info`) when
    /// absent, so `load_or_get`-based writers (`update_info`) also work for
    /// DB-only sessions `load_or_get` cannot see (archived rows are hidden
    /// from `Db::list_sessions`). No-op when the session is in memory.
    fn ensure_loaded(&self, id: &str, info: &Value) {
        if lock_unpoisoned(&self.sessions).contains_key(id) {
            return;
        }
        let messages = self.db.list_messages(id).unwrap_or_default();
        lock_unpoisoned(&self.sessions).entry(id.to_string()).or_insert(SessionState {
            info: info.clone(),
            messages,
        });
        self.ensure_inbox_loaded(id);
    }

    pub fn get(&self, id: &str) -> Option<Value> {
        lock_unpoisoned(&self.sessions).get(id).map(|s| s.info.clone())
    }

    /// Whether the session exists in memory or in the DB (`find_info`).
    /// Unlike `get`, DB-only sessions count as existing.
    pub fn exists(&self, id: &str) -> bool {
        self.find_info(id).is_some()
    }

    pub fn list(&self) -> Vec<Value> {
        self.list_filtered(ParentFilter::Any, None)
    }

    /// List sessions filtered by parent and archive state. `archived: None`
    /// includes both archived and live sessions (upstream semantics);
    /// `Some(true)`/`Some(false)` keep only matching sessions. A session is
    /// archived when `time.archived` is present and non-null.
    pub fn list_filtered(&self, parent: ParentFilter<'_>, archived: Option<bool>) -> Vec<Value> {
        // memory first, then db-only sessions
        let mut out: Vec<Value> = lock_unpoisoned(&self.sessions).values().map(|s| s.info.clone()).collect();
        let have: std::collections::HashSet<String> = out
            .iter()
            .filter_map(|s| s.get("id").and_then(|v| v.as_str()).map(|x| x.to_string()))
            .collect();
        for s in self.db.list_sessions_including_archived().unwrap_or_default() {
            let id = s.get("id").and_then(|v| v.as_str()).unwrap_or("");
            if !have.contains(id) {
                out.push(s);
            }
        }
        out.sort_by_key(|s| -(s.pointer("/time/created").and_then(|v| v.as_i64()).unwrap_or(0)));
        out.retain(|s| {
            let is_archived = s.pointer("/time/archived").is_some_and(|v| !v.is_null());
            match archived {
                Some(true) => is_archived,
                Some(false) => !is_archived,
                None => true,
            }
        });
        out.retain(|s| match parent {
            ParentFilter::Any => true,
            ParentFilter::Root => !matches!(s.get("parentID"), Some(v) if !v.is_null()),
            ParentFilter::ChildrenOf(id) => s.get("parentID").and_then(|v| v.as_str()) == Some(id),
        });
        out
    }

    /// Delete a session and, recursively, its children. The parent row is
    /// removed before its children, matching upstream `Session.remove`.
    /// Returns whether the session existed (memory or DB). A
    /// permanent storage failure (r43) of the DB delete is propagated as
    /// [`SessionError::Storage`] before any memory removal (the HTTP
    /// delete handler maps it to the 500 defect shape); other DB
    /// errors keep the legacy log-and-continue. A child delete that
    /// propagates `Storage` aborts the recursion after the parent was
    /// already removed (partial delete, surfaced as the 500).
    pub fn delete(&self, id: &str) -> Result<bool, SessionError> {
        let children: Vec<String> = {
            let guard = lock_unpoisoned(&self.sessions);
            guard
                .values()
                .filter(|s| s.info.get("parentID").and_then(|v| v.as_str()) == Some(id))
                .filter_map(|s| s.info.get("id").and_then(|v| v.as_str()).map(|x| x.to_string()))
                .collect()
        };
        let existed = lock_unpoisoned(&self.sessions).contains_key(id) || self.db.get_session(id).ok().flatten().is_some();
        if !existed {
            return Ok(false);
        }
        if let Err(e) = self.db.delete_session(id) {
            tracing::error!("failed to delete session {id} from db: {e}");
            if let Some(storage_err) = storage_permanent_error(&e) {
                return Err(storage_err);
            }
        }
        lock_unpoisoned(&self.sessions).remove(id);
        lock_unpoisoned(&self.cancelled).remove(id);
        lock_unpoisoned(&self.running).remove(id);
        lock_unpoisoned(&self.inbox).remove(id);
        for child in &children {
            self.delete(child)?;
        }
        Ok(true)
    }

    pub fn messages(&self, id: &str) -> Vec<Value> {
        let ram = { lock_unpoisoned(&self.sessions).get(id).map(|s| s.messages.clone()) };
        let db_msgs = self.db.list_messages(id).unwrap_or_default();
        match ram {
            None => db_msgs,
            Some(mut m) => {
                let known: std::collections::HashSet<String> = m
                    .iter()
                    .filter_map(|x| x.get("id").and_then(|v| v.as_str()).map(|x| x.to_string()))
                    .collect();
                m.extend(
                    db_msgs
                        .into_iter()
                        .filter(|x| x.get("id").and_then(|v| v.as_str()).map(|xid| !known.contains(xid)).unwrap_or(true)),
                );
                m
            }
        }
    }

    /// One page of a session's messages, newest first (upstream default
    /// `desc` order): the `type` filter (see [`VALID_MESSAGE_TYPES`]) is
    /// applied before pagination, and `limit` caps the page. Returns
    /// `(data, previous_cursor, next_cursor)`; cursors are the opaque
    /// upstream tokens (base64url JSON of `id`/`order`/`direction`) and are
    /// `None` on an empty page (upstream then omits them; the wire renders
    /// them `null`). Follow `next_cursor`/`previous_cursor` with the same
    /// `type_filter`/`limit` to walk either direction; no session-existence
    /// check is made (an unknown session simply yields an empty page).
    pub fn list_messages_page(
        &self,
        session_id: &str,
        type_filter: Option<String>,
        limit: usize,
        cursor: Option<String>,
    ) -> Result<(Vec<Value>, Option<String>, Option<String>), MessageListError> {
        self.list_messages_page_ordered(session_id, type_filter, limit, None, cursor)
    }

    /// [`Engine::list_messages_page`] with an explicit first-page `order`
    /// (`asc`/`desc`, defaulting to `desc`). A cursor token carries its own
    /// order and direction (upstream `handlers/message.ts`); combining a
    /// cursor with an explicit `order` is
    /// [`MessageListError::InvalidCursor`], matching upstream. A cursor
    /// naming a message that is not in this session yields an empty page.
    pub fn list_messages_page_ordered(
        &self,
        session_id: &str,
        type_filter: Option<String>,
        limit: usize,
        order: Option<MessageOrder>,
        cursor: Option<String>,
    ) -> Result<(Vec<Value>, Option<String>, Option<String>), MessageListError> {
        if let Some(t) = &type_filter {
            if !VALID_MESSAGE_TYPES.contains(&t.as_str()) {
                return Err(MessageListError::InvalidType(t.clone()));
            }
        }
        if cursor.is_some() && order.is_some() {
            return Err(MessageListError::InvalidCursor("Cursor cannot be combined with order".to_string()));
        }
        let decoded = match &cursor {
            Some(c) => Some(decode_message_cursor(c)?),
            None => None,
        };
        let requested = decoded.as_ref().map(|d| d.order).unwrap_or(order.unwrap_or_default());
        let direction = decoded.as_ref().map_or(CursorDirection::Next, |d| d.direction);
        // Upstream SessionStore.messageRows: `previous` flips the query order
        // and the fetched rows are reversed back for presentation.
        let effective = match direction {
            CursorDirection::Next => requested,
            CursorDirection::Previous => requested.flipped(),
        };

        let all = self.durable_messages(session_id);
        // The anchor is located in the full, unfiltered durable sequence
        // (upstream looks its `seq` up without the type condition).
        let anchor = match &decoded {
            None => None,
            Some(d) => match all.iter().position(|m| m.get("id").and_then(|v| v.as_str()) == Some(d.id.as_str())) {
                Some(pos) => Some(pos),
                None => return Ok((Vec::new(), None, None)),
            },
        };
        let indexed: Vec<(usize, &Value)> = all
            .iter()
            .enumerate()
            .filter(|(_, m)| match &type_filter {
                None => true,
                Some(t) => m.get("type").and_then(|v| v.as_str()) == Some(t.as_str()),
            })
            .filter(|(seq, _)| match anchor {
                None => true,
                Some(a) => match effective {
                    MessageOrder::Asc => *seq > a,
                    MessageOrder::Desc => *seq < a,
                },
            })
            .collect();
        let mut page: Vec<Value> = match effective {
            MessageOrder::Asc => indexed.iter().take(limit).map(|(_, v)| (*v).clone()).collect(),
            MessageOrder::Desc => indexed.iter().rev().take(limit).map(|(_, v)| (*v).clone()).collect(),
        };
        if direction == CursorDirection::Previous {
            page.reverse();
        }
        let previous = page
            .first()
            .and_then(|m| m.get("id").and_then(|v| v.as_str()))
            .map(|id| encode_message_cursor(id, requested, CursorDirection::Previous));
        let next = page
            .last()
            .and_then(|m| m.get("id").and_then(|v| v.as_str()))
            .map(|id| encode_message_cursor(id, requested, CursorDirection::Next));
        Ok((page, previous, next))
    }

    /// Messages in durable (insertion) sequence — the order upstream
    /// paginates by (`SessionMessageTable.seq`), NOT `(time.created, id)`:
    /// `Db::list_messages` sorts by time/id, which scrambles imported
    /// transcripts whose timestamps/ids are non-monotonic vs insertion.
    /// The `messages` table is rowid-backed and `rowid` increases with
    /// insertion, so it serves as the sequence. Messages only in memory
    /// (their DB insert failed and was logged in `push_message`) are
    /// appended in memory order.
    fn durable_messages(&self, session_id: &str) -> Vec<Value> {
        self.durable_messages_with_rowids(session_id).into_iter().map(|(_, m)| m).collect()
    }

    /// [`Engine::durable_messages`] with each message's durable
    /// `rowid` (see `db_messages_with_rowids`): the sequence
    /// `diff_since` cuts on. Memory-only messages (no DB row) are
    /// appended after the greatest DB `rowid`, in memory order, with
    /// synthetic rowids continuing from there; when there are no DB
    /// rows at all, `messages()` is enumerated from 1.
    fn durable_messages_with_rowids(&self, session_id: &str) -> Vec<(i64, Value)> {
        let mut out = self.db_messages_with_rowids(session_id);
        if out.is_empty() {
            return self
                .messages(session_id)
                .into_iter()
                .enumerate()
                .map(|(i, m)| (i as i64 + 1, m))
                .collect();
        }
        let mut seen: HashSet<String> = out
            .iter()
            .filter_map(|(_, m)| m.get("id").and_then(|v| v.as_str()).map(|s| s.to_string()))
            .collect();
        let mut next_rowid = out.last().map(|(r, _)| *r).unwrap_or(0);
        if let Some(state) = lock_unpoisoned(&self.sessions).get(session_id) {
            for m in &state.messages {
                match m.get("id").and_then(|v| v.as_str()) {
                    Some(id) if !seen.insert(id.to_string()) => {}
                    _ => {
                        next_rowid += 1;
                        out.push((next_rowid, m.clone()));
                    }
                }
            }
        }
        out
    }

    fn db_messages_with_rowids(&self, session_id: &str) -> Vec<(i64, Value)> {
        let result = (|| -> rusqlite::Result<Vec<(i64, Value)>> {
            let conn = lock_unpoisoned(&self.db.conn);
            let mut stmt = conn.prepare("SELECT rowid, id, data_json FROM messages WHERE session_id = ?1 ORDER BY rowid ASC")?;
            let rows = stmt.query_map([session_id], |r| {
                Ok((r.get::<_, i64>(0)?, r.get::<_, String>(1)?, r.get::<_, String>(2)?))
            })?;
            Ok(rows
                .map(|r| {
                    r.map(|(rowid, message_id, s)| {
                        // Stored-message decode failure: upstream
                        // `failedMessageDecode` logs + surfaces
                        // `UnknownError{ref}` via
                        // `message_decode_error_body`. This closure is
                        // infallible (`Vec<(rowid, Value)>`; callers
                        // `durable_messages`/`diff_since` likewise) and
                        // the HTTP mapping lives outside this module, so
                        // surfacing the body here is not behavior-
                        // preserving. Log with a fresh ref (correlates
                        // 1:1 with the body once a caller surfaces it)
                        // and keep the existing `Value::Null` fallback.
                        let v = match serde_json::from_str::<Value>(&s) {
                            Ok(v) => v,
                            Err(_) => {
                                log_message_decode_failure(&error_ref(), session_id, &message_id);
                                Value::Null
                            }
                        };
                        (rowid, v)
                    })
                })
                .collect::<rusqlite::Result<Vec<_>>>()?)
        })();
        match result {
            Ok(v) => v,
            Err(_) => self
                .db
                .list_messages(session_id)
                .unwrap_or_default()
                .into_iter()
                .enumerate()
                .map(|(i, m)| (i as i64 + 1, m))
                .collect(),
        }
    }

    /// Load `(info, messages)` from memory, falling back to the DB and
    /// populating memory so DB-only sessions are visible to `get`/`messages`.
    fn load_or_get(&self, id: &str) -> anyhow::Result<(Value, Vec<Value>)> {
        if let Some(s) = lock_unpoisoned(&self.sessions).get(id) {
            return Ok((s.info.clone(), s.messages.clone()));
        }
        let info = self
            .db
            .list_sessions()
            .unwrap_or_default()
            .into_iter()
            .find(|v| v.get("id").and_then(|x| x.as_str()) == Some(id))
            .context("session not found")?;
        let messages = self.db.list_messages(id).unwrap_or_default();
        lock_unpoisoned(&self.sessions).insert(
            id.to_string(),
            SessionState {
                info: info.clone(),
                messages: messages.clone(),
            },
        );
        self.ensure_inbox_loaded(id);
        Ok((info, messages))
    }

    /// Copy info + messages under a new id; title gains a ` (fork)` suffix.
    pub fn fork_session(&self, id: &str) -> anyhow::Result<Value> {
        let (mut info, messages) = self.load_or_get(id)?;
        let new_id = gen_id("ses");
        let title = info.get("title").and_then(|v| v.as_str()).unwrap_or("").to_string();
        let now = now_ms();
        info["id"] = serde_json::json!(new_id);
        info["title"] = serde_json::json!(format!("{title} (fork)"));
        info["time"] = serde_json::json!({"created": now, "updated": now});
        // Preserve V2 location; backfill it for pre-location sessions.
        if !info.get("location").is_some_and(|v| v.is_object()) {
            let dir = info
                .get("directory")
                .and_then(|v| v.as_str())
                .map(|s| s.to_string())
                .unwrap_or_else(|| self.directory.clone());
            info["location"] = serde_json::json!({"directory": dir});
        }
        // Message ids are the DB primary key: remint so fork rows do not
        // overwrite the source session's rows.
        let copied: Vec<Value> = messages
            .into_iter()
            .map(|mut m| {
                if m.is_object() {
                    m["id"] = serde_json::json!(gen_id("msg"));
                    m["sessionID"] = serde_json::json!(new_id);
                }
                m
            })
            .collect();
        self.db.upsert_session(&info).context("persist forked session")?;
        for m in &copied {
            self.db.insert_message(&new_id, m).context("persist forked message")?;
        }
        lock_unpoisoned(&self.sessions).insert(
            new_id.clone(),
            SessionState {
                info: info.clone(),
                messages: copied,
            },
        );
        self.bus.session_event("session.created", &new_id, info.clone());
        self.record_event(&new_id, "session.created", &info);
        Ok(info)
    }

    /// Estimated context usage for a session, in the exact wire shape of
    /// spec `SessionContextUsage.Info` (required fields only; no extras,
    /// as that schema is `additionalProperties: false`).
    ///
    /// This is an estimate, not a provider measurement: per-message
    /// tokens are `ceil(chars / 4)` where `chars` counts the message's
    /// text parts (plus a compaction `summary`, plus the serialized
    /// length of any tool `input`s), computed over the active epoch —
    /// the durable messages from the last completed compaction message
    /// onward (all messages when there is none). `prompt.system` holds
    /// the `AGENTS.md` chain for the session directory (when non-empty)
    /// and `prompt.tools` one entry per built-in tool definition, both
    /// estimated the same way and both without verbatim `text`;
    /// `estimatedTotal`/`window.measured` are the sum of those prompt
    /// estimates and the epoch message estimates. `steps` covers the
    /// epoch's assistant messages, taking `input`/`output`/`reasoning`/
    /// cache counts from the stored provider `tokens` when present
    /// (else 0, the estimate is in `prompt`); `window.limit` is the
    /// registered model's `limit.context` when known, else 0 (unknown,
    /// never invented). An unknown session yields the same shape with
    /// zeroed message-derived fields — callers that must 404 check
    /// [`Engine::exists`] first.
    pub fn context_usage(&self, id: &str) -> Value {
        let all = self.durable_messages(id);
        let through_seq = all.len() as u64;
        let compaction_count = all.iter().filter(|m| is_completed_compaction(m)).count() as u64;
        let epoch_start = all.iter().rposition(is_completed_compaction).unwrap_or(0);
        let epoch: Vec<(usize, &Value)> = all.iter().enumerate().skip(epoch_start).collect();

        // Prompt estimate: AGENTS.md chain + built-in tool definitions.
        let info = self.find_info(id);
        let session_dir = info
            .as_ref()
            .and_then(session_location_directory)
            .unwrap_or_else(|| self.directory.clone());
        let mut prompt_tokens: u64 = 0;
        let mut system_parts: Vec<Value> = Vec::new();
        let system_text = system_prompt(&session_dir);
        if !system_text.is_empty() {
            let chars = system_text.chars().count() as u64;
            let tokens = estimate_tokens(chars);
            prompt_tokens += tokens;
            system_parts.push(serde_json::json!({
                "label": "system", "source": "AGENTS.md", "chars": chars, "tokens": tokens
            }));
        }
        let mut tool_parts: Vec<Value> = Vec::new();
        for tool in tools::tool_defs() {
            let body = serde_json::json!({
                "name": tool.name, "description": tool.description, "parameters": tool.parameters
            })
            .to_string();
            let chars = body.len() as u64;
            let tokens = estimate_tokens(chars);
            prompt_tokens += tokens;
            tool_parts.push(serde_json::json!({
                "label": tool.name, "source": "tools", "chars": chars, "tokens": tokens
            }));
        }

        // Buckets + steps over the active epoch.
        let mut bucket_order: Vec<&'static str> = Vec::new();
        let mut buckets: Vec<Value> = Vec::new();
        let mut epoch_tokens: u64 = 0;
        let mut steps: Vec<Value> = Vec::new();
        let mut cumulative: u64 = 0;
        let mut session_input: u64 = 0;
        let mut session_cache_read: u64 = 0;
        let mut session_cache_write: u64 = 0;
        let mut cache_misses: u64 = 0;
        let mut last_cache: (u64, u64, u64) = (0, 0, 0);
        let mut media_count: u64 = 0;
        let mut media_bytes: u64 = 0;
        for (seq, m) in &epoch {
            let chars = message_char_estimate(m);
            let tokens = estimate_tokens(chars);
            epoch_tokens += tokens;
            cumulative += tokens;
            let category = usage_bucket(m);
            if !bucket_order.contains(&category) {
                bucket_order.push(category);
                buckets.push(serde_json::json!({
                    "id": category, "tokens": 0, "count": 0, "items": []
                }));
            }
            let bucket = buckets
                .iter_mut()
                .find(|b| b.get("id").and_then(|v| v.as_str()) == Some(category))
                .unwrap();
            bucket["tokens"] = serde_json::json!(bucket.get("tokens").and_then(|v| v.as_u64()).unwrap_or(0) + tokens);
            bucket["count"] = serde_json::json!(bucket.get("count").and_then(|v| v.as_u64()).unwrap_or(0) + 1);
            let message_id = m.get("id").and_then(|v| v.as_str()).unwrap_or("");
            let mut item_ref = serde_json::json!({"kind": "message"});
            if !message_id.is_empty() && message_id.starts_with("msg_") {
                item_ref["messageID"] = serde_json::json!(message_id);
            }
            bucket["items"].as_array_mut().unwrap().push(serde_json::json!({
                "id": message_id,
                "label": message_role(m),
                "tokens": tokens,
                "chars": chars,
                "ref": item_ref,
            }));
            if let Some(parts) = m.get("content").and_then(|v| v.as_array()) {
                for part in parts {
                    let ty = part.get("type").and_then(|v| v.as_str()).unwrap_or("");
                    if matches!(ty, "file" | "image" | "media") || part.get("mime").is_some() {
                        media_count += 1;
                        media_bytes += part
                            .get("bytes")
                            .and_then(|v| v.as_u64())
                            .or_else(|| part.get("size").and_then(|v| v.as_u64()))
                            .unwrap_or(0);
                    }
                }
            }
            if message_role(m) == "assistant" {
                let input = token_field(m, "input");
                let output = token_field(m, "output");
                let reasoning = token_field(m, "reasoning");
                let cache_read = token_field(m, "cache.read");
                let cache_write = token_field(m, "cache.write");
                session_input += input;
                session_cache_read += cache_read;
                session_cache_write += cache_write;
                if input > 0 && cache_read == 0 {
                    cache_misses += 1;
                }
                last_cache = (input, cache_read, cache_write);
                let previous = steps.last().and_then(|s| s.get("prompt")).and_then(|v| v.as_u64()).unwrap_or(0);
                steps.push(serde_json::json!({
                    "seq": *seq as u64,
                    "messageID": message_id,
                    "prompt": cumulative,
                    "input": input,
                    "output": output,
                    "reasoning": reasoning,
                    "cacheRead": cache_read,
                    "cacheWrite": cache_write,
                    "delta": cumulative as i64 - previous as i64,
                    "label": message_role(m),
                }));
            }
        }

        let estimated_total = prompt_tokens + epoch_tokens;
        let (last_output, last_reasoning) = epoch
            .iter()
            .rev()
            .find(|(_, m)| message_role(m) == "assistant")
            .map(|(_, m)| (token_field(m, "output"), token_field(m, "reasoning")))
            .unwrap_or((0, 0));
        let model_ref = info.as_ref().and_then(|i| i.get("model")).filter(|v| v.is_object());
        let window_limit = model_ref
            .and_then(|model| {
                let pid = model.get("providerID").and_then(|v| v.as_str())?;
                let mid = model.get("id").and_then(|v| v.as_str())?;
                let found = self.registry.model(pid, mid)?;
                let limit = found.limit.as_ref()?;
                limit.get("context").and_then(|v| v.as_u64()).or_else(|| limit.as_u64())
            })
            .unwrap_or(0);
        let mut window = serde_json::json!({
            "measured": estimated_total,
            "limit": window_limit,
            "lastOutput": last_output,
            "lastReasoning": last_reasoning,
        });
        if let Some(model) = model_ref {
            if model.get("id").and_then(|v| v.as_str()).is_some() && model.get("providerID").and_then(|v| v.as_str()).is_some() {
                window["model"] = model.clone();
            }
        }

        serde_json::json!({
            "sessionID": id,
            "throughSeq": through_seq,
            "compacted": compaction_count > 0,
            "compactionCount": compaction_count,
            "estimatedTotal": estimated_total,
            "window": window,
            "cache": {
                "last": {"input": last_cache.0, "cacheRead": last_cache.1, "cacheWrite": last_cache.2},
                "session": {"input": session_input, "cacheRead": session_cache_read, "cacheWrite": session_cache_write},
                "misses": cache_misses,
            },
            "media": {"count": media_count, "bytes": media_bytes},
            "prompt": {"source": "estimated", "system": system_parts, "tools": tool_parts},
            "buckets": buckets,
            "steps": steps,
        })
    }

    /// The messages forming the session's active context: durable
    /// messages from the last completed compaction message onward
    /// (inclusive — the compaction summary replaces the earlier
    /// history), or every message when there is none. Backs
    /// `GET /api/session/{sessionID}/context`.
    pub fn context_messages(&self, id: &str) -> Vec<Value> {
        let all = self.durable_messages(id);
        match all.iter().rposition(is_completed_compaction) {
            Some(start) => all[start..].to_vec(),
            None => all,
        }
    }

    /// Shared core of `diff_turns`, `diff_for_turn` and
    /// `diff_since`: reconstruct one `ReconstructedDiff` per file
    /// touched by a recorded `write`/`edit` tool call in `window`,
    /// in first-touched order. `history` (the messages before the
    /// window, in durable order) is replayed only to seed the
    /// known-content map, so a file's `before` is its reconstructed
    /// content at the window boundary; the `patch` lines and
    /// `additions`/`deletions` counts accumulate `window` calls
    /// only, keeping each range's stats isolated. `patch` is honest
    /// reconstruction from the tool inputs only: `+` lines for
    /// written/added text, `-` lines for an edit's `oldString` (and
    /// for a `write` overwriting an earlier recorded `write` in the
    /// same window, whose line count is subtracted). No `@@` hunks
    /// are emitted (line numbers of the pre-edit file are not
    /// recorded).
    fn reconstruct_diffs(history: &[Value], window: &[Value]) -> Vec<ReconstructedDiff> {
        #[derive(Default)]
        struct Acc {
            before: String,
            additions: u64,
            deletions: u64,
            modified: bool,
            patch_lines: Vec<String>,
        }
        fn line_count(s: &str) -> u64 {
            if s.is_empty() { 0 } else { s.lines().count() as u64 }
        }
        let mut known: HashMap<String, String> = HashMap::new();
        for m in history {
            for (name, file, input) in recorded_file_ops(m) {
                apply_recorded_op_to_known(&mut known, &file, name, input);
            }
        }
        let mut order: Vec<String> = Vec::new();
        let mut accs: HashMap<String, Acc> = HashMap::new();
        let mut seen: HashSet<String> = HashSet::new();
        let mut prior_write_lines: HashMap<String, u64> = HashMap::new();
        for m in window {
            for (name, file, input) in recorded_file_ops(m) {
                let already_seen = seen.contains(&file);
                if !accs.contains_key(&file) {
                    order.push(file.clone());
                    let before = match known.get(&file) {
                        Some(content) => content.clone(),
                        None if name == "edit" => input.get("oldString").and_then(|v| v.as_str()).unwrap_or("").to_string(),
                        None => String::new(),
                    };
                    // A file already known from `history` existed
                    // before the window, so even a first-touch
                    // `write` in the window modifies (not adds) it.
                    let existed_before = known.contains_key(&file);
                    accs.insert(
                        file.clone(),
                        Acc {
                            before,
                            modified: existed_before,
                            ..Default::default()
                        },
                    );
                }
                seen.insert(file.clone());
                let acc = accs.get_mut(&file).unwrap();
                match name {
                    "write" => {
                        let content = input.get("content").and_then(|v| v.as_str()).unwrap_or("");
                        acc.additions += line_count(content);
                        if let Some(prev) = prior_write_lines.get(&file) {
                            acc.deletions += *prev;
                        }
                        if already_seen {
                            acc.modified = true;
                        }
                        for line in content.lines() {
                            acc.patch_lines.push(format!("+{line}"));
                        }
                        prior_write_lines.insert(file.clone(), line_count(content));
                    }
                    _ => {
                        let old = input.get("oldString").and_then(|v| v.as_str()).unwrap_or("");
                        let new = input.get("newString").and_then(|v| v.as_str()).unwrap_or("");
                        acc.additions += line_count(new);
                        acc.deletions += line_count(old);
                        acc.modified = true;
                        for line in old.lines() {
                            acc.patch_lines.push(format!("-{line}"));
                        }
                        for line in new.lines() {
                            acc.patch_lines.push(format!("+{line}"));
                        }
                        prior_write_lines.remove(&file);
                    }
                }
                apply_recorded_op_to_known(&mut known, &file, name, input);
            }
        }
        order
            .iter()
            .map(|file| {
                let acc = &accs[file];
                let mut patch = format!("--- {file}\n+++ {file}\n");
                for line in &acc.patch_lines {
                    patch.push_str(line);
                    patch.push('\n');
                }
                ReconstructedDiff {
                    file: file.clone(),
                    before: acc.before.clone(),
                    after: known.get(file).cloned().unwrap_or_default(),
                    patch,
                    additions: acc.additions,
                    deletions: acc.deletions,
                    modified: acc.modified,
                }
            })
            .collect()
    }

    /// Per-file diffs reconstructed from the recorded `write`/`edit`
    /// tool calls in this session's assistant messages, in spec
    /// `FileDiff.Info` shape (`file`, `patch`, `additions`,
    /// `deletions`, `status`) — see `reconstruct_diffs` for the
    /// reconstruction rules (`status` is `added` for a file only
    /// ever written, else `modified`; `deleted` is never produced,
    /// as no recorded tool deletes files). One entry per file, in
    /// first-touched order; `[]` when no file-changing tool call was
    /// recorded. Whole-session aggregation only — the
    /// `GET /api/session/{sessionID}/diff` route uses
    /// `session_turn_diff` for its `from`/`to`/`context` range
    /// validation and slicing (see there); `diff_for_turn` /
    /// `diff_since` remain the `{before, after}`-shaped helpers.
    pub fn diff_turns(&self, id: &str) -> Vec<Value> {
        let messages = self.durable_messages(id);
        Self::reconstruct_diffs(&[], &messages).iter().map(|d| d.to_spec_value()).collect()
    }

    /// Per-file diffs for the single turn opened by the user
    /// message `user_message_id`: the recorded `write`/`edit` tool
    /// calls in the messages after that user message, in durable
    /// (rowid/insertion) order, up to (excluding) the next user
    /// message. Each entry is `{file, before, after, patch,
    /// additions, deletions}` reconstructed from those tool inputs
    /// (see `reconstruct_diffs`): `patch` and the line counts cover
    /// this turn's calls only, while `before` is seeded from the
    /// reconstructed file content at the turn boundary. One entry
    /// per file, in first-touched order. `[]` when
    /// `user_message_id` is not a user message in this session, or
    /// the turn recorded no file-changing tool call.
    pub fn diff_for_turn(&self, id: &str, user_message_id: &str) -> Vec<Value> {
        let messages = self.durable_messages(id);
        let Some(start) = messages
            .iter()
            .position(|m| m.get("id").and_then(|v| v.as_str()) == Some(user_message_id) && message_role(m) == "user")
        else {
            return Vec::new();
        };
        let end = messages[start + 1..]
            .iter()
            .position(|m| message_role(m) == "user")
            .map(|p| start + 1 + p)
            .unwrap_or(messages.len());
        Self::reconstruct_diffs(&messages[..start], &messages[start + 1..end])
            .iter()
            .map(|d| d.to_value())
            .collect()
    }

    /// Per-file diffs for the recorded `write`/`edit` tool calls
    /// after durable row `from_rowid` (exclusive, the storage
    /// cursor convention: messages with `rowid > from_rowid`, in
    /// durable order; `from_rowid <= 0` therefore covers the whole
    /// session and a rowid past the last message yields `[]`).
    /// Same entry shape and reconstruction rules as
    /// `diff_for_turn`, with the known-content seed replayed from
    /// the messages at or before `from_rowid`.
    pub fn diff_since(&self, id: &str, from_rowid: i64) -> Vec<Value> {
        let rows = self.durable_messages_with_rowids(id);
        let split = rows.iter().position(|(r, _)| *r > from_rowid).unwrap_or(rows.len());
        let history: Vec<Value> = rows[..split].iter().map(|(_, m)| m.clone()).collect();
        let window: Vec<Value> = rows[split..].iter().map(|(_, m)| m.clone()).collect();
        Self::reconstruct_diffs(&history, &window).iter().map(|d| d.to_value()).collect()
    }

    /// Turn diff for `GET /api/session/{sessionID}/diff`, mirroring
    /// upstream `SessionDiff.turn` (`core/src/session/diff.ts`)
    /// range resolution over this engine's durable messages, with
    /// per-file entries reconstructed from recorded `write`/`edit`
    /// tool inputs (this engine stores no snapshot trees; see
    /// `reconstruct_diffs`) in spec `FileDiff.Info` shape
    /// (`file`, `patch`, `additions`, `deletions`, `status` — no
    /// `before`/`after`, unlike `diff_for_turn`):
    ///
    /// * Unknown session: [`SessionDiffError::SessionNotFound`]
    ///   (checked first, before resolving either message id).
    /// * `from`/`to` resolve against this session's durable
    ///   messages only: absent id =>
    ///   [`SessionDiffError::MessageNotFound`]; present but not a
    ///   user message (role via `role` or V2 `type`, see
    ///   `message_role`) => `TurnRange{field, "Message {id} is not
    ///   a user message"}` with `field` the offending parameter —
    ///   so `?from=<assistantID>` yields `400
    ///   {"_tag": "InvalidRequestError", "message": ..., "field":
    ///   "from"}` and an unknown `from` yields `404
    ///   {"_tag": "MessageNotFoundError", ...}`. Empty parameter
    ///   values count as absent. `to` is resolved (and can fail)
    ///   even when `from` is absent; with neither `from` nor any
    ///   user message the result is `Ok([])` before `to` resolves,
    ///   as upstream.
    /// * Defaults/range: absent `from` anchors on the newest user
    ///   message; absent `to` ends at `from`'s turn. `to` before
    ///   the anchor => `TurnRange{field: "to", "Message {to}
    ///   precedes {from}"}` (so a backward range is a 400, never
    ///   an empty diff). A turn is the busy period containing the
    ///   anchor: from the first user message after the previous
    ///   `idle` marker, through the next `idle` marker after `to`
    ///   (steered prompts in between belong to the same turn);
    ///   with no `idle` markers at all the session predates them
    ///   and a turn runs from its user message to just before the
    ///   next user message. `to` extends the range through the
    ///   turn containing it.
    /// * A `location-switched` message strictly between the
    ///   range's first and last assistant steps =>
    ///   `TurnRange{field: "to", "Turn range spans a location
    ///   change"}`, as upstream.
    /// * No user message, no assistant step in range, or no
    ///   recorded file-changing tool call in range => `Ok([])`
    ///   (the HTTP layer answers `200 {"data": []}`).
    ///
    /// `context` (upstream: unchanged lines around each hunk,
    /// omitted = full-file patches) is accepted for signature
    /// parity but does not change the output: reconstruction emits
    /// only changed lines and no `@@` hunks, so there are no
    /// unchanged lines to trim or include. Syntax validation of
    /// the query value (a non-negative integer) is the route's
    /// job; pass the parsed value here.
    pub fn session_turn_diff(
        &self,
        id: &str,
        from: Option<&str>,
        to: Option<&str>,
        context: Option<u64>,
    ) -> Result<Vec<Value>, SessionDiffError> {
        let _ = context;
        if self.find_info(id).is_none() {
            return Err(SessionDiffError::SessionNotFound(id.to_string()));
        }
        let messages = self.durable_messages(id);
        let resolve = |field: &'static str, message_id: &str| -> Result<usize, SessionDiffError> {
            match messages
                .iter()
                .position(|m| m.get("id").and_then(|v| v.as_str()) == Some(message_id))
            {
                Some(pos) if message_role(&messages[pos]) == "user" => Ok(pos),
                Some(_) => Err(SessionDiffError::TurnRange {
                    field,
                    message: format!("Message {message_id} is not a user message"),
                }),
                None => Err(SessionDiffError::MessageNotFound {
                    session_id: id.to_string(),
                    message_id: message_id.to_string(),
                }),
            }
        };
        let anchor = match from.filter(|s| !s.is_empty()) {
            Some(message_id) => resolve("from", message_id)?,
            None => match messages.iter().rposition(|m| message_role(m) == "user") {
                Some(pos) => pos,
                None => return Ok(Vec::new()),
            },
        };
        let last = match to.filter(|s| !s.is_empty()) {
            Some(message_id) => resolve("to", message_id)?,
            None => anchor,
        };
        if last < anchor {
            let message_of = |pos: usize| messages[pos].get("id").and_then(|v| v.as_str()).unwrap_or("").to_string();
            return Err(SessionDiffError::TurnRange {
                field: "to",
                message: format!("Message {} precedes {}", message_of(last), message_of(anchor)),
            });
        }
        let users: Vec<usize> = messages
            .iter()
            .enumerate()
            .filter(|(_, m)| message_role(m) == "user")
            .map(|(pos, _)| pos)
            .collect();
        let markers: Vec<usize> = messages
            .iter()
            .enumerate()
            .filter(|(_, m)| message_role(m) == "idle")
            .map(|(pos, _)| pos)
            .collect();
        let legacy = markers.is_empty();
        let opened = markers.iter().copied().filter(|pos| *pos < anchor).last();
        let start = if legacy {
            anchor
        } else {
            users
                .iter()
                .copied()
                .find(|pos| match opened {
                    Some(opened) => *pos > opened,
                    None => true,
                })
                .unwrap_or(anchor)
        };
        let end = if legacy {
            users.iter().copied().find(|pos| *pos > last).unwrap_or(messages.len())
        } else {
            markers.iter().copied().find(|pos| *pos > last).unwrap_or(messages.len())
        };
        let steps: Vec<usize> = (start + 1..end)
            .filter(|pos| message_role(&messages[*pos]) == "assistant")
            .collect();
        if steps.is_empty() {
            return Ok(Vec::new());
        }
        if let (Some(first), Some(final_step)) = (steps.first(), steps.last()) {
            let spans_location = messages
                .iter()
                .enumerate()
                .any(|(pos, m)| pos > *first && pos < *final_step && message_role(m) == "location-switched");
            if spans_location {
                return Err(SessionDiffError::TurnRange {
                    field: "to",
                    message: "Turn range spans a location change".to_string(),
                });
            }
        }
        Ok(Self::reconstruct_diffs(&messages[..start], &messages[start + 1..end])
            .iter()
            .map(|d| d.to_spec_value())
            .collect())
    }

    /// Compact a session: append a completed compaction message whose
    /// `summary` is the first user message's text truncated to 500
    /// chars (empty when the session has no user text) and store it
    /// (DB + memory, via `push_message`). This is a deterministic
    /// local summary, not a model-generated one — no provider is
    /// called. The returned value is the stored message
    /// (spec `Session.Message.Compaction.Completed` shape, plus the
    /// internal `sessionID`/`role` fields the other stored messages
    /// carry); the HTTP layer maps it onto `Session.Inbox.Compaction`
    /// for `POST /api/session/{sessionID}/compact`. Earlier messages
    /// are kept; consumers reading the active context start at this
    /// message (see [`Engine::context_messages`]). On success this
    /// also enqueues a pending `compaction` inbox item (upstream
    /// `SessionInbox.admitCompaction`: payload `{}`, delivery
    /// `steer`, at most one pending compaction per session), so
    /// `GET /api/session/{id}/inbox` lists it alongside synthetic
    /// admissions (upstream `session-admit-location.test.ts`).
    pub fn compact(&self, id: &str) -> Result<Value, SessionError> {
        let info = self.find_info(id).ok_or_else(|| SessionError::NotFound(id.to_string()))?;
        self.ensure_loaded(id, &info);
        let messages = self.durable_messages(id);
        let first_user_text = messages
            .iter()
            .find(|m| message_role(m) == "user")
            .map(|m| content_text(m))
            .unwrap_or_default();
        let summary: String = first_user_text.chars().take(500).collect();
        let now = now_ms();
        let mut msg = serde_json::json!({
            "id": gen_id("msg"),
            "sessionID": id,
            "role": "compaction",
            "type": "compaction",
            "status": "completed",
            "reason": "manual",
            "summary": summary,
            "cost": 0,
            "tokens": {"input": 0, "output": 0, "reasoning": 0, "cache": {"read": 0, "write": 0}},
            "time": {"created": now},
        });
        if let Some(model) = info.get("model") {
            if model.get("id").and_then(|v| v.as_str()).is_some() && model.get("providerID").and_then(|v| v.as_str()).is_some() {
                msg["model"] = model.clone();
            }
        }
        self.push_message_checked(id, msg.clone())?;
        self.bus.session_event("session.compaction", id, msg.clone());
        self.record_event(id, "session.compaction", &msg);
        // Admit the pending compaction barrier upstream's runner would
        // settle (payload `{}`, delivery `steer`); a second compact
        // while one is still pending does not enqueue another.
        let pending_compaction = self
            .list_inbox(id)
            .iter()
            .any(|item| item.get("type").and_then(|v| v.as_str()) == Some("compaction"));
        if !pending_compaction {
            self.enqueue(id, "compaction", serde_json::json!({}), "steer");
        }
        Ok(msg)
    }

    fn update_info(&self, id: &str, mutate: impl FnOnce(&mut Value)) -> anyhow::Result<Value> {
        let (mut info, messages) = self.load_or_get(id)?;
        mutate(&mut info);
        if !info.get("location").is_some_and(|v| v.is_object()) {
            let dir = info
                .get("directory")
                .and_then(|v| v.as_str())
                .map(|s| s.to_string())
                .unwrap_or_else(|| self.directory.clone());
            info["location"] = serde_json::json!({"directory": dir});
        }
        touch_updated(&mut info);
        self.db.upsert_session(&info).context("persist session")?;
        {
            let mut guard = lock_unpoisoned(&self.sessions);
            match guard.get_mut(id) {
                Some(s) => s.info = info.clone(),
                None => {
                    guard.insert(
                        id.to_string(),
                        SessionState {
                            info: info.clone(),
                            messages,
                        },
                    );
                }
            }
        }
        self.bus.session_event("session.updated", id, info.clone());
        self.record_event(id, "session.updated", &info);
        Ok(info)
    }

    /// `agent` is wire-shaped (a string `Value`, as in `create_session`);
    /// stored verbatim in `info["agent"]` and upserted.
    pub fn switch_agent(&self, id: &str, agent: Value) -> anyhow::Result<Value> {
        self.update_info(id, |info| info["agent"] = agent)
    }

    /// `model` is wire-shaped (a `{"id","providerID"}` object `Value`);
    /// stored verbatim in `info["model"]` and upserted.
    pub fn switch_model(&self, id: &str, model: Value) -> anyhow::Result<Value> {
        self.update_info(id, |info| info["model"] = model)
    }

    /// Apply a PATCH /api/session/{id} body: `title`, `metadata`,
    /// `permissions` and `archived` (plus `agent`/`model` for compatibility).
    /// `metadata` and `permissions` replace the stored value wholesale.
    /// `archived: true` stamps `time.archived` (repeating it is a no-op);
    /// `archived: false` removes it. Prompt, shell and synthetic paths never
    /// touch the archived state, so an archived session stays archived.
    pub fn patch_session(&self, id: &str, patch: &Value) -> Result<Value, SessionError> {
        self.load_or_get(id).map_err(|_| SessionError::NotFound(id.to_string()))?;
        let patch = patch.clone();
        let info = self
            .update_info(id, |info| {
                if let Some(t) = patch.get("title").and_then(|v| v.as_str()) {
                    info["title"] = serde_json::json!(t);
                }
                if let Some(m) = patch.get("metadata") {
                    info["metadata"] = m.clone();
                }
                if let Some(p) = patch.get("permissions") {
                    info["permissions"] = p.clone();
                }
                if let Some(a) = patch.get("agent") {
                    info["agent"] = a.clone();
                }
                if let Some(m) = patch.get("model") {
                    info["model"] = m.clone();
                }
                if let Some(want) = patch.get("archived").and_then(|v| v.as_bool()) {
                    let already = info.pointer("/time/archived").is_some_and(|v| !v.is_null());
                    if want {
                        if !already {
                            let now = now_ms();
                            if info.get("time").is_some_and(|t| t.is_object()) {
                                info["time"]["archived"] = serde_json::json!(now);
                            } else {
                                info["time"] = serde_json::json!({"created": now, "updated": now, "archived": now});
                            }
                        }
                    } else if let Some(obj) = info.get_mut("time").and_then(|t| t.as_object_mut()) {
                        obj.remove("archived");
                    }
                }
            })
            .map_err(|e| storage_permanent_error(&e).unwrap_or_else(|| SessionError::NotFound(id.to_string())))?;
        if let Some(want) = patch.get("archived").and_then(|v| v.as_bool()) {
            if let Err(e) = self.db.set_archived(id, want) {
                tracing::error!("failed to persist archived={want} for session {id}: {e}");
                // `update_info` above already persisted the info blob
                // (incl. the archived stamp); a permanent failure here still
                // surfaces as the 500 defect rather than a silent 204.
                if let Some(storage_err) = storage_permanent_error(&e) {
                    return Err(storage_err);
                }
            }
        }
        Ok(info)
    }

    pub fn archive(&self, id: &str) -> Result<Value, SessionError> {
        self.set_archived(id, true)
    }

    pub fn unarchive(&self, id: &str) -> Result<Value, SessionError> {
        self.set_archived(id, false)
    }

    /// Archive (`true`) or restore (`false`) a session; see `patch_session`.
    pub fn set_archived(&self, id: &str, archived: bool) -> Result<Value, SessionError> {
        self.patch_session(id, &serde_json::json!({"archived": archived}))
    }

    /// Move a session to another directory, applying immediately (upstream
    /// `SessionMove.move`, `core/src/session/move.ts`): the destination is
    /// resolved against the session's current location directory (trimmed,
    /// leading `~`/`~/` expanded to `$HOME`, relative paths joined to the
    /// session directory and lexically normalized — no symlink resolution),
    /// then stat-ed. Check order is upstream's: session existence first
    /// ([`SessionError::NotFound`]), then the destination
    /// ([`SessionError::DirMissing`] when stat fails,
    /// [`SessionError::NotDir`] when it is not a directory); the HTTP layer
    /// maps the latter two to `400 InvalidRequestError` with messages
    /// `Directory does not exist: {abs}` / `Not a directory: {abs}`.
    /// On success `location` becomes `{"directory": dest}` and the legacy
    /// top-level `directory` mirrors it, persisted (with a
    /// `session.updated` event) via `update_info`; `projectID` is preserved
    /// (Rust has no per-directory project resolver). Children whose
    /// location directory equals this session's old directory are then
    /// moved recursively to the same destination; child failures are
    /// logged and skipped. Returns the moved session info. Each moved
    /// session's source-location interactions are cleared: its pending
    /// inbox items are dropped and the route-layer form/permission
    /// stores are purged for its id (see `move_session_inner`).
    pub fn move_session(&self, id: &str, directory: String) -> Result<Value, SessionError> {
        self.move_session_inner(id, directory, &mut HashSet::new())
    }

    fn move_session_inner(&self, id: &str, directory: String, visited: &mut HashSet<String>) -> Result<Value, SessionError> {
        if !visited.insert(id.to_string()) {
            // Parent-cycle in corrupt data: already moved by this call.
            return self.find_info(id).ok_or_else(|| SessionError::NotFound(id.to_string()));
        }
        let info = self.find_info(id).ok_or_else(|| SessionError::NotFound(id.to_string()))?;
        let old_dir = session_location_directory(&info).unwrap_or_else(|| self.directory.clone());
        let home = std::env::var("HOME").unwrap_or_default();
        let dest = resolve_move_destination(&old_dir, &directory, &home);
        let dest_str = dest.to_string_lossy().into_owned();
        match std::fs::metadata(&dest) {
            Ok(meta) if meta.is_dir() => {}
            Ok(_) => return Err(SessionError::NotDir(dest_str)),
            Err(_) => return Err(SessionError::DirMissing(dest_str)),
        }
        self.ensure_loaded(id, &info);
        let children: Vec<String> = self
            .list_filtered(ParentFilter::ChildrenOf(id), None)
            .into_iter()
            .filter(|c| session_location_directory(c).as_deref() == Some(old_dir.as_str()))
            .filter_map(|c| c.get("id").and_then(|v| v.as_str()).map(|s| s.to_string()))
            .collect();
        let dest_in = dest_str.clone();
        let moved = self
            .update_info(id, move |info| {
                info["location"] = serde_json::json!({"directory": dest_in});
                info["directory"] = serde_json::json!(dest_in);
            })
            .map_err(|e| storage_permanent_error(&e).unwrap_or_else(|| SessionError::NotFound(id.to_string())))?;
        // Source-location interactions do not follow the session: drop
        // pending inbox items admitted against the old location and
        // purge the route-layer form/permission stores for this id.
        // `purge_session_interactions` is idempotent with the HTTP
        // layer's own purge, and recursive children reach this same
        // path, so their stores drain too. A failed move never reaches
        // here, so its pending items survive.
        lock_unpoisoned(&self.inbox).remove(id);
        // Auxiliary cleanup after the move itself persisted: logged
        // only (incl. SQLITE_FULL), like the other post-commit blob /
        // ref releases — the move has already taken effect in DB+RAM.
        if let Err(e) = self.db.delete_inbox_for_session(id) {
            tracing::error!("failed to clear persisted inbox for moved session {id}: {e}");
        }
        crate::routes_misc::purge_session_interactions(id);
        for child in children {
            if let Err(e) = self.move_session_inner(&child, dest_str.clone(), visited) {
                tracing::warn!("session move did not reach child {child}: {e}");
            }
        }
        Ok(moved)
    }

    /// Append a synthetic (model-injected) message to the session.
    pub fn add_synthetic(&self, id: &str, text: String) -> anyhow::Result<Value> {
        self.load_or_get(id)?;
        let msg = serde_json::json!({
            "id": gen_id("msg"), "sessionID": id, "role": "synthetic",
            "type": "synthetic", "text": text,
            "content": [{"type": "text", "text": text}],
            "synthetic": true,
            "time": {"created": now_ms()}
        });
        // Synchronous path (HTTP synthetic/shell): a permanent
        // storage failure (r43) propagates as an anyhow carrying
        // the raw rusqlite text, so
        // the handler can surface the 500 defect shape; the message
        // is not kept in RAM in that case.
        self.push_message_checked(id, msg.clone()).map_err(|e| anyhow::anyhow!("{e}"))?;
        self.bus.session_event("session.synthetic", id, msg.clone());
        self.record_event(id, "session.synthetic", &msg);
        Ok(msg)
    }

    /// Merge this session's persisted pending inbox items
    /// (`Db::list_inbox`) into memory: rows not yet in memory are
    /// appended, rows already present refresh their stored fields, and
    /// the queue is restored to oldest-first order. Rows deleted or
    /// consumed in the DB (cancel/delivered/move) simply do not come
    /// back; items only in memory (their write-through failed and was
    /// logged) stay queued. Called on session load and at the entry of
    /// every inbox operation, so a fresh engine over an existing DB
    /// sees the pending items without any other load first.
    fn ensure_inbox_loaded(&self, id: &str) {
        let rows = match self.db.list_inbox(id) {
            Ok(rows) => rows,
            Err(e) => {
                tracing::error!("failed to load persisted inbox for session {id}: {e}");
                return;
            }
        };
        if rows.is_empty() {
            return;
        }
        let mut guard = lock_unpoisoned(&self.inbox);
        let items = guard.entry(id.to_string()).or_default();
        for row in &rows {
            let Some(item) = InboxItem::from_wire(row) else { continue };
            match items.iter_mut().find(|i| i.id == item.id) {
                Some(existing) => *existing = item,
                None => items.push(item),
            }
        }
        items.sort_by_key(|i| i.time_created);
    }

    /// Enqueue a pending inbox item for session `id` and return it.
    /// `kind` is normalized via [`INBOX_KINDS`] (unknown → `user`),
    /// `delivery` via [`INBOX_DELIVERIES`] (anything but `queue` →
    /// `steer`, the spec default). The id is minted here with the
    /// `msg_` prefix, so a delivered `user` item's id is already the
    /// future user message id ([`Engine::run_prompt`]). No session
    /// existence check is made — callers that must 404 check
    /// [`Engine::exists`] first (the HTTP layer does). Emits
    /// `session.inbox.enqueued` (`{inboxID, item}`).
    pub fn enqueue(&self, id: &str, kind: &str, payload: Value, delivery: &str) -> InboxItem {
        self.enqueue_with_id(id, &gen_id("msg"), kind, payload, delivery)
    }

    pub fn enqueue_with_id(&self, id: &str, item_id: &str, kind: &str, payload: Value, delivery: &str) -> InboxItem {
        // Legacy unchecked form: DB failures (incl. SQLITE_FULL) are
        // logged and the item stays queued in RAM. HTTP prompt uses
        // `enqueue_with_id_checked` so a full disk surfaces as the
        // 500 defect instead (r27-defect leg 1).
        self.enqueue_with_id_inner(id, item_id, kind, payload, delivery, false)
            .unwrap_or_else(|_| unreachable!("unchecked enqueue never errs"))
    }

    /// Checked form of [`Engine::enqueue_with_id`]: on a permanent
    /// storage failure (r43) the item is neither queued in RAM nor emitted, and
    /// [`SessionError::Storage`] is returned. Other DB errors keep
    /// the legacy log-and-continue.
    pub fn enqueue_with_id_checked(
        &self,
        id: &str,
        item_id: &str,
        kind: &str,
        payload: Value,
        delivery: &str,
    ) -> Result<InboxItem, SessionError> {
        self.enqueue_with_id_inner(id, item_id, kind, payload, delivery, true)
    }

    fn enqueue_with_id_inner(
        &self,
        id: &str,
        item_id: &str,
        kind: &str,
        payload: Value,
        delivery: &str,
        checked: bool,
    ) -> Result<InboxItem, SessionError> {
        self.ensure_inbox_loaded(id);
        let item = InboxItem {
            id: item_id.to_string(),
            session_id: id.to_string(),
            kind: normalize_inbox_kind(kind),
            payload,
            delivery: normalize_inbox_delivery(delivery),
            time_created: now_ms(),
        };
        if checked {
            // Persist first so a permanent-failure abort leaves no RAM item.
            if let Err(e) = self.db.insert_inbox(&item.to_wire()) {
                tracing::error!("failed to persist inbox item {} for session {id}: {e}", item.id);
                if let Some(storage_err) = storage_permanent_error(&e) {
                    return Err(storage_err);
                }
            }
            lock_unpoisoned(&self.inbox).entry(id.to_string()).or_default().push(item.clone());
        } else {
            lock_unpoisoned(&self.inbox).entry(id.to_string()).or_default().push(item.clone());
            if let Err(e) = self.db.insert_inbox(&item.to_wire()) {
                tracing::error!("failed to persist inbox item {} for session {id}: {e}", item.id);
            }
        }
        let data = serde_json::json!({"inboxID": item.id, "item": item.to_wire()});
        self.bus.session_event("session.inbox.enqueued", id, data.clone());
        self.record_event(id, "session.inbox.enqueued", &data);
        Ok(item)
    }

    /// Pending inbox items for session `id`, oldest first, in wire
    /// shape ([`InboxItem::to_wire`]). Empty for unknown sessions or
    /// an empty queue. Backs `GET /api/session/{sessionID}/inbox`.
    pub fn list_inbox(&self, id: &str) -> Vec<Value> {
        self.ensure_inbox_loaded(id);
        lock_unpoisoned(&self.inbox)
            .get(id)
            .map(|items| items.iter().map(InboxItem::to_wire).collect())
            .unwrap_or_default()
    }

    /// One pending inbox item by id, if it is still queued for
    /// session `id` (delivered/cancelled items are gone).
    pub fn get_inbox(&self, id: &str, inbox_id: &str) -> Option<InboxItem> {
        self.ensure_inbox_loaded(id);
        lock_unpoisoned(&self.inbox)
            .get(id)
            .and_then(|items| items.iter().find(|i| i.id == inbox_id).cloned())
    }

    /// Cancel a pending inbox item: removes it from session `id`'s
    /// queue and returns `true`; `false` when no such pending item
    /// exists (already delivered/cancelled, or unknown session/item —
    /// the HTTP layer still answers 204). Emits
    /// `session.inbox.cancelled` (`{inboxID}`) on success. On a
    /// successful removal the item's blob refs are released (upstream
    /// `SessionInbox.projectCancelled` → `SessionBlob.releaseMessage`,
    /// `session/inbox.ts:420`): pending input is externalized under
    /// the inbox id (`main.rs` prompt path), so cancelling must drop
    /// those `(session, inbox_id)` refs and any blob they alone kept
    /// alive. The consumed path (`take_next_user_inbox`) is not a
    /// cancel — there the id becomes the delivered message id and the
    /// refs transfer to it, so it releases nothing.
    pub fn cancel_inbox(&self, id: &str, inbox_id: &str) -> bool {
        self.cancel_inbox_inner(id, inbox_id, false)
            .unwrap_or_else(|_| unreachable!("unchecked cancel never errs"))
    }

    /// Checked form of [`Engine::cancel_inbox`] for the HTTP handler:
    /// a permanent storage failure (r43) of the persisted delete is returned as
    /// [`SessionError::Storage`] (500 defect shape) instead of a
    /// silent `true`. The RAM removal has already happened by then
    /// (partial effect, surfaced as the 500); blob-ref release stays
    /// logged-only auxiliary cleanup.
    pub fn cancel_inbox_checked(&self, id: &str, inbox_id: &str) -> Result<bool, SessionError> {
        self.cancel_inbox_inner(id, inbox_id, true)
    }

    fn cancel_inbox_inner(&self, id: &str, inbox_id: &str, checked: bool) -> Result<bool, SessionError> {
        self.ensure_inbox_loaded(id);
        let removed = {
            let mut guard = lock_unpoisoned(&self.inbox);
            match guard.get_mut(id) {
                Some(items) => match items.iter().position(|i| i.id == inbox_id) {
                    Some(pos) => Some(items.remove(pos)),
                    None => None,
                },
                None => None,
            }
        };
        let removed = removed.is_some();
        if removed {
            if let Err(e) = self.db.delete_inbox(inbox_id) {
                tracing::error!("failed to delete persisted inbox item {inbox_id} for session {id}: {e}");
                if checked {
                    if let Some(storage_err) = storage_permanent_error(&e) {
                        return Err(storage_err);
                    }
                }
            }
            if let Err(e) = self.db.release_refs_for_message(id, inbox_id) {
                tracing::error!("failed to release blob refs for cancelled inbox item {inbox_id} in session {id}: {e}");
            }
            let data = serde_json::json!({"inboxID": inbox_id});
            self.bus.session_event("session.inbox.cancelled", id, data.clone());
            self.record_event(id, "session.inbox.cancelled", &data);
        }
        Ok(removed)
    }

    /// Minimal inbox patch: change a pending item's `delivery`
    /// (normalized like [`Engine::enqueue`]). Returns `true` when the
    /// item was found still pending. Emits
    /// `session.inbox.delivery.changed` (`{inboxID, delivery}`) on
    /// success. Waking execution on a switch to `steer` is the
    /// caller's job (the HTTP layer spawns `run_prompt`); this engine
    /// method only mutates the queued item.
    pub fn patch_inbox(&self, id: &str, inbox_id: &str, delivery: &str) -> bool {
        self.patch_inbox_inner(id, inbox_id, delivery, false)
            .unwrap_or_else(|_| unreachable!("unchecked patch never errs"))
    }

    /// Checked form of [`Engine::patch_inbox`] for the HTTP handler:
    /// a permanent storage failure (r43) of the persisted delivery update is
    /// returned as [`SessionError::Storage`] (500 defect shape). The
    /// RAM delivery has already changed by then (partial effect,
    /// surfaced as the 500).
    pub fn patch_inbox_checked(&self, id: &str, inbox_id: &str, delivery: &str) -> Result<bool, SessionError> {
        self.patch_inbox_inner(id, inbox_id, delivery, true)
    }

    fn patch_inbox_inner(&self, id: &str, inbox_id: &str, delivery: &str, checked: bool) -> Result<bool, SessionError> {
        self.ensure_inbox_loaded(id);
        let delivery = normalize_inbox_delivery(delivery);
        let found = {
            let mut guard = lock_unpoisoned(&self.inbox);
            guard
                .get_mut(id)
                .and_then(|items| items.iter_mut().find(|i| i.id == inbox_id))
                .map(|item| {
                    item.delivery = delivery.clone();
                })
                .is_some()
        };
        if found {
            if let Err(e) = self.db.set_inbox_delivery(inbox_id, &delivery) {
                tracing::error!("failed to persist delivery={delivery} for inbox item {inbox_id} in session {id}: {e}");
                if checked {
                    if let Some(storage_err) = storage_permanent_error(&e) {
                        return Err(storage_err);
                    }
                }
            }
            let data = serde_json::json!({"inboxID": inbox_id, "delivery": delivery});
            self.bus.session_event("session.inbox.delivery.changed", id, data.clone());
            self.record_event(id, "session.inbox.delivery.changed", &data);
        }
        Ok(found)
    }

    /// Pop the oldest pending `user` inbox item for session `id`
    /// (other kinds stay queued, in order). `None` when no user item
    /// is pending.
    fn take_next_user_inbox(&self, id: &str) -> Option<InboxItem> {
        self.ensure_inbox_loaded(id);
        let popped = {
            let mut guard = lock_unpoisoned(&self.inbox);
            let items = guard.get_mut(id)?;
            let pos = items.iter().position(|i| i.kind == "user")?;
            Some(items.remove(pos))
        };
        if let Some(item) = &popped {
            if let Err(e) = self.db.mark_inbox_consumed(&item.id) {
                tracing::error!("failed to mark inbox item {} consumed for session {id}: {e}", item.id);
            }
        }
        popped
    }

    /// Resolve the `(message id, text, files)` for the user message
    /// `run_prompt` is about to store: when a `user` inbox item is
    /// pending it is popped and its id becomes the message id, its
    /// payload text (when non-empty) becomes the message text, and
    /// its payload `files` (see [`inbox_payload_files`]) become the
    /// message's attachments; otherwise a fresh `msg_` id is minted
    /// and the caller's `text` is used verbatim with no files (the
    /// pre-inbox direct-prompt path).
    fn next_user_message(&self, session_id: &str, text: String) -> (String, String, Vec<Value>, bool) {
        let (id, text, files, _skills, from_inbox) = self.next_user_message_with_skills_and_source(session_id, text);
        (id, text, files, from_inbox)
    }

    fn next_user_message_with_skills(&self, session_id: &str, text: String) -> (String, String, Vec<Value>, Vec<Value>) {
        let (id, text, files, skills, _from_inbox) = self.next_user_message_with_skills_and_source(session_id, text);
        (id, text, files, skills)
    }

    fn next_user_message_with_skills_and_source(&self, session_id: &str, text: String) -> (String, String, Vec<Value>, Vec<Value>, bool) {
        match self.take_next_user_inbox(session_id) {
            Some(item) => {
                let queued_text = inbox_payload_text(&item.payload);
                let text = if queued_text.is_empty() { text } else { queued_text };
                let files = inbox_payload_files(&item.payload);
                let skills = item.payload.get("skills").and_then(Value::as_array).cloned().unwrap_or_default();
                (item.id, text, files, skills, true)
            }
            None => (gen_id("msg"), text, Vec::new(), Vec::new(), false),
        }
    }

    /// Externalize inline file attachments into content-addressed
    /// blobs and return media-ref content parts for them.
    ///
    /// Each entry of `files` is an attachment object (upstream
    /// prompt-input file shape; `packages/server/test/media.test.ts`):
    /// `{data?, mime?, name?, source?, url?|uri?}`. Bytes come from
    /// `data` (base64, optionally a `data:<mime>;base64,<payload>`
    /// URI) or from a `data:` URI in `url`/`uri`; an already-external
    /// `media:<sha256-hex>` ref (in `url`/`uri`, or a `media` field
    /// holding the bare hash) passes through as a ref without
    /// re-storing. Entries with no decodable bytes — missing/invalid
    /// `data`, or a non-`data:` remote/file URL this synchronous
    /// engine cannot fetch — are skipped. Decoded bytes are stored
    /// via `Db::put_blob` under their `storage::sha256_hex` digest
    /// (`mime` falling back to the data-URI mime, then
    /// `application/octet-stream`); there is no `Db::add_ref` in the
    /// storage API to record the reference in, so the linkage is the
    /// returned parts themselves, stored on the message
    /// (`session_id`/`message_id` are carried for that future ref
    /// record and for call-site symmetry).
    ///
    /// Each returned part is
    /// `{type: "file", media: <hash>, uri: "media:<hash>", mime, bytes, name?, source?}`:
    /// `media` is the bare content hash, `uri` the upstream ref form
    /// (media.test.ts storage refs are `media:${sha256hex}`, in user
    /// `files[]` entries and in tool `{type: "file", uri, mime, name}`
    /// content parts alike), `bytes` the decoded length (upstream
    /// user-file refs carry it), `name`/`source` only when the input
    /// carried them. A failed blob store (`Db::put_blob`) is logged
    /// with session/message context and propagated as an error —
    /// never skipped silently and never kept inline, and no ref to
    /// a missing blob is emitted. This mirrors upstream
    /// `session/blob.ts`: `save()` inserts with `Effect.orDie`
    /// (`blob.ts:322`) and `externalizePayload`/`externalize`
    /// `yield* save(...)` with no catch (`blob.ts:333,345-352`), so
    /// a storage failure defects the caller (HTTP prompt → the
    /// defect layer's 500) instead of storing the message without
    /// its file. Callers map the error through their existing
    /// handling (prompt HTTP → `db_error_body` 500, whose
    /// `SQLITE_FULL` message is `"Storage is full"`; async
    /// `run_prompt` → `session.execution.failed`).
    pub fn externalize_attachments(&self, session_id: &str, message_id: &str, files: &[Value]) -> anyhow::Result<Vec<Value>> {
        /// `media:<64 lowercase hex>` (bare hash in `media`) is an
        /// already-external ref; anything else is not a ref.
        fn media_ref_hash(value: &str) -> Option<&str> {
            let hash = value.strip_prefix("media:").unwrap_or(value);
            (hash.len() == 64 && hash.bytes().all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))).then_some(hash)
        }
        /// Split a `data:` URI into (mime, payload); `None` for
        /// non-`data:` values. The payload is still base64-validated
        /// by the caller, so percent-encoded payloads are skipped
        /// there rather than mis-decoded.
        fn split_data_uri(value: &str) -> Option<(Option<String>, &str)> {
            let rest = value.strip_prefix("data:")?;
            let (header, payload) = rest.split_once(',')?;
            let mime = header.split(';').next().unwrap_or("");
            Some(((!mime.is_empty()).then(|| mime.to_string()), payload))
        }

        let mut out: Vec<Value> = Vec::new();
        for file in files {
            let Some(file) = file.as_object() else { continue };
            let get_str = |key: &str| file.get(key).and_then(|v| v.as_str()).filter(|s| !s.is_empty());
            let mime_in = get_str("mime").map(|s| s.to_string());
            let name = get_str("name").or_else(|| get_str("filename")).map(|s| s.to_string());
            let source = file.get("source").filter(|v| v.is_object()).cloned();

            // Resolve to (bytes, mime) from inline data, or to an
            // existing media hash for pass-through refs.
            enum Resolved {
                Bytes(Vec<u8>, Option<String>),
                Ref(String),
            }
            let resolved = match get_str("data").or_else(|| get_str("url")).or_else(|| get_str("uri")) {
                Some(raw) if raw.starts_with("data:") => match split_data_uri(raw) {
                    Some((uri_mime, payload)) => base64_decode(payload).map(|b| Resolved::Bytes(b, uri_mime)),
                    None => None,
                },
                Some(raw) => match raw.strip_prefix("media:").and_then(media_ref_hash) {
                    Some(hash) => Some(Resolved::Ref(hash.to_string())),
                    None => base64_decode(raw).map(|b| Resolved::Bytes(b, None)),
                },
                None => match file.get("media").and_then(|v| v.as_str()).and_then(media_ref_hash) {
                    Some(hash) => Some(Resolved::Ref(hash.to_string())),
                    None => None,
                },
            };
            let Some(resolved) = resolved else { continue };

            let mut stored_here = false;
            let (hash, bytes_len, mime) = match resolved {
                Resolved::Bytes(bytes, uri_mime) => {
                    let mime = mime_in.or(uri_mime).unwrap_or_else(|| "application/octet-stream".to_string());
                    let hash = crate::storage::sha256_hex(&bytes);
                    if let Err(e) = self.db.put_blob(&hash, &bytes, &mime) {
                        tracing::error!("failed to store blob {hash} (mime {mime}) for session {session_id} message {message_id}: {e}");
                        return Err(e).context(format!("store blob {hash} for session {session_id} message {message_id}"));
                    }
                    stored_here = true;
                    (hash, Some(bytes.len() as u64), mime)
                }
                Resolved::Ref(hash) => {
                    let stored = self.db.get_blob(&hash).ok().flatten();
                    let mime = mime_in
                        .or_else(|| stored.as_ref().map(|(_, m)| m.clone()).filter(|m| !m.is_empty()))
                        .unwrap_or_else(|| "application/octet-stream".to_string());
                    let bytes_len = file
                        .get("bytes")
                        .and_then(|v| v.as_u64())
                        .or_else(|| stored.map(|(b, _)| b.len() as u64));
                    (hash, bytes_len, mime)
                }
            };

            // Ref bookkeeping must not fail the externalize (upstream
            // `save` writes blob+ref in one tx; here a split failure
            // leaves the blob stored but unreferenced). Log it, and
            // best-effort delete a blob this call just stored when
            // nothing references or catalogues it (`delete_blob` needs
            // no schema change). Pre-existing/shared/catalogued blobs
            // are kept; a failed check (e.g. list_catalog under
            // SQLITE_FULL) assumes catalogued and also keeps it.
            if let Err(e) = self.db.add_ref(&hash, session_id, message_id) {
                tracing::error!("failed to record blob {hash} reference for session {session_id} message {message_id}: {e}");
                let catalogued = self
                    .db
                    .list_catalog()
                    .map(|rows| {
                        rows.iter()
                            .any(|row| row.get("hash").and_then(|v| v.as_str()) == Some(hash.as_str()))
                    })
                    .unwrap_or(true);
                if stored_here && !catalogued && !self.db.blob_referenced(&hash) {
                    if let Err(de) = self.db.delete_blob(&hash) {
                        tracing::error!("failed to remove unreferenced blob {hash} for session {session_id} message {message_id}: {de}");
                    }
                }
            }
            let mut part = serde_json::json!({
                "type": "file",
                "media": hash,
                "uri": format!("media:{hash}"),
                "mime": mime,
            });
            if let Some(bytes_len) = bytes_len {
                part["bytes"] = serde_json::json!(bytes_len);
            }
            if let Some(name) = name {
                part["name"] = serde_json::json!(name);
            }
            if let Some(source) = source {
                part["source"] = source;
            }
            out.push(part);
        }
        Ok(out)
    }

    /// Whether any catalog row names content `hash`. A failed
    /// `list_catalog` (e.g. under `SQLITE_FULL`) assumes catalogued
    /// (`true`) so cleanup keeps the blob — mirrors the r30
    /// `add_ref`-failure guard in `externalize_attachments`.
    fn blob_is_catalogued(&self, hash: &str) -> bool {
        self.db
            .list_catalog()
            .map(|rows| rows.iter().any(|row| row.get("hash").and_then(|v| v.as_str()) == Some(hash)))
            .unwrap_or(true)
    }

    /// r32-4: `add_ref` leg for a blob an import just stored via
    /// `put_blob` (callers in `main::externalize_import_messages`).
    /// Mirrors the r30 handling in `externalize_attachments`: a ref
    /// failure is logged with hash/session/message context and never
    /// aborts the import. Documented divergence from upstream `save`
    /// (blob+ref in one tx): our put+ref are two steps and cannot be
    /// atomic without a tx spanning both (r20-G7), so on ref failure
    /// a blob this call just stored is deleted iff nothing references
    /// or catalogues it (`delete_blob` needs no schema change);
    /// pre-existing/shared/catalogued blobs are kept. `stored_here` is
    /// true only when the caller's `put_blob` created the row (not when
    /// an identical blob already existed), so an `add_ref` failure never
    /// deletes a pre-existing blob. Returns `true` iff this call inserted
    /// a new ref — a pre-existing identical `(hash, session, message)`
    /// triple is not owned by this call (so a later import-failure sweep
    /// must not roll it back).
    pub(crate) fn record_import_blob_ref(&self, hash: &str, session_id: &str, message_id: &str, stored_here: bool) -> bool {
        let pre_existing = self
            .db
            .refs_for_blob(hash)
            .map(|rows| {
                rows.iter().any(|row| {
                    row.get("sessionID").and_then(|v| v.as_str()) == Some(session_id)
                        && row.get("messageID").and_then(|v| v.as_str()) == Some(message_id)
                })
            })
            .unwrap_or(false);
        match self.db.add_ref(hash, session_id, message_id) {
            Ok(()) => !pre_existing,
            Err(e) => {
                tracing::error!("failed to record blob {hash} reference for session {session_id} message {message_id}: {e}");
                if stored_here && !self.blob_is_catalogued(hash) && !self.db.blob_referenced(hash) {
                    if let Err(de) = self.db.delete_blob(hash) {
                        tracing::error!("failed to remove unreferenced blob {hash} for session {session_id} message {message_id}: {de}");
                    }
                }
                false
            }
        }
    }

    /// r32-4: rollback sweep for a failed import externalize
    /// (r20-G7 atomicity debt, bounded mitigation): drop only the refs
    /// this call added (under either blob keying), then delete a blob
    /// row iff this call newly stored it (`stored`) and no other ref
    /// (either keying) and no catalog row names it. Pre-existing blobs
    /// are never deleted even when they become unreferenced after the
    /// rollback; shared or catalogued blobs keep their bytes (this
    /// call's refs are still rolled back, leaving pre-existing
    /// refs/catalog intact). Unlike `release_refs_for_messages`, which
    /// would also release pre-existing refs of the same messages, only
    /// tracked `(hash, message)` triples are removed. Callers invoke
    /// this both on externalize's own partial-failure paths and from
    /// `session_import` when `import_session_at` rejects the payload.
    pub(crate) fn sweep_import_blobs(&self, session_id: &str, stored: &[String], added_refs: &[(String, String)]) {
        let mut hashes: Vec<&str> = Vec::new();
        for hash in stored.iter().map(String::as_str).chain(added_refs.iter().map(|(h, _)| h.as_str())) {
            if !hashes.contains(&hash) {
                hashes.push(hash);
            }
        }
        for hash in hashes {
            let stored_here = stored.iter().any(|h| h == hash);
            let owned_mids: Vec<&str> = added_refs.iter().filter(|(h, _)| h == hash).map(|(_, m)| m.as_str()).collect();
            let referenced_elsewhere = self.db.refs_for_hash(hash).iter().any(|row| {
                let owned = row.get("blobID").and_then(|v| v.as_str()) == Some(hash)
                    && row.get("sessionID").and_then(|v| v.as_str()) == Some(session_id)
                    && row
                        .get("messageID")
                        .and_then(|v| v.as_str())
                        .map(|mid| owned_mids.contains(&mid))
                        .unwrap_or(false);
                !owned
            });
            let catalogued = self.blob_is_catalogued(hash);
            // Roll back only this call's ref triples. Scoped lock:
            // `delete_blob` locks `conn` itself.
            let mut refs_removed = true;
            if !owned_mids.is_empty() {
                let result = {
                    let conn = lock_unpoisoned(&self.db.conn);
                    let mut res = Ok(());
                    for mid in &owned_mids {
                        if let Err(e) = conn.execute(
                            "DELETE FROM blob_refs WHERE blob_id = ?1 AND session_id = ?2 AND message_id = ?3",
                            rusqlite::params![hash, session_id, mid],
                        ) {
                            res = Err(e);
                            break;
                        }
                    }
                    res
                };
                if let Err(e) = result {
                    refs_removed = false;
                    tracing::error!("failed to remove import blob {hash} references for session {session_id}: {e}");
                }
            }
            if stored_here && refs_removed && !catalogued && !referenced_elsewhere {
                if let Err(de) = self.db.delete_blob(hash) {
                    tracing::error!("failed to remove unreferenced blob {hash} for session {session_id}: {de}");
                }
            }
        }
    }

    fn push_provider_error(&self, session_id: &str, agent: &str, pid: &str, mid: &str, err: &anyhow::Error) -> Value {
        let text = format!("{err:#}");
        let msg = serde_json::json!({
            "id": gen_id("msg"), "sessionID": session_id, "role": "assistant",
            "type": "assistant", "finish": "error",
            "agent": agent, "model": {"id": mid, "providerID": pid},
            "content": [{"type": "error", "text": text.clone()}],
            "error": {"type": "error", "message": text},
            "time": {"created": now_ms(), "completed": now_ms()}
        });
        self.push_message(session_id, msg.clone());
        self.bus.session_event("session.execution.failed", session_id, msg.clone());
        self.record_event(session_id, "session.execution.failed", &msg);
        msg
    }

    /// Persist an event row. Log-and-continue for every failure,
    /// including `SQLITE_FULL` (r28-2 disposition, reaffirmed r33,
    /// pinned r43 by `record_event_failure_never_propagates`): the
    /// bus event has already been emitted in-RAM by every caller, so
    /// the event row is an auxiliary projection, and several
    /// synchronous callers (`update_info`, create) have already
    /// committed their primary write before this point — propagating
    /// here would 500 a request whose session/message already
    /// persisted. Documented divergence from upstream's defect layer,
    /// which would fail the whole request; the failure remains
    /// visible in the log (r20 G2). The log line carries only the
    /// event type, session id, storage code/class and the static
    /// upstream message class — never the event payload or raw
    /// error text (`format_record_event_failure`).
    fn record_event(&self, session_id: &str, ty: &str, data: &Value) {
        if let Err(e) = self.db.insert_event(Some(session_id), ty, data) {
            let code = crate::storage::primary_storage_code(&e);
            tracing::error!("{}", format_record_event_failure(ty, session_id, code));
        }
    }

    /// Async prompt-loop message store: DB failures are logged and
    /// execution continues memory-only (no HTTP response exists to
    /// fail). On `SQLITE_FULL` the stored RAM copy is annotated with
    /// `error: {type: "error", message: "Storage is full"}` — unless
    /// the message already carries an `error` (provider-error
    /// messages keep theirs) — so a client polling messages sees the
    /// storage failure on the message instead of a silent success.
    /// This is the clean seam available without restructuring the
    /// prompt loop; the caller's own copy (used for the bus event)
    /// is not annotated.
    fn push_message(&self, session_id: &str, msg: Value) {
        let _ = self.push_message_inner(session_id, msg, false);
    }

    /// Synchronous-path message store (`compact`, `add_synthetic`):
    /// on a permanent storage failure (r43: 13/8/11/26/14) the
    /// message is not kept in RAM and [`SessionError::Storage`] is
    /// returned for the handler's 500. Transient and other DB errors
    /// keep the legacy log-and-continue.
    fn push_message_checked(&self, session_id: &str, msg: Value) -> Result<(), SessionError> {
        self.push_message_inner(session_id, msg, true)
    }

    fn push_message_inner(&self, session_id: &str, mut msg: Value, checked: bool) -> Result<(), SessionError> {
        if let Err(e) = self.db.insert_message(session_id, &msg) {
            let msg_id = msg.get("id").and_then(|v| v.as_str()).unwrap_or("").to_string();
            let code = crate::storage::primary_storage_code(&e);
            tracing::error!(
                "failed to persist message {msg_id} for session {session_id} storage_code={code:?} class={}: {e}",
                crate::types::storage_code_class(code)
            );
            if crate::storage::is_permanent_storage_error(&e) {
                if checked {
                    return Err(SessionError::Storage(format!("{e:#}")));
                }
            }
            // Async (unchecked) path: behaviour unchanged in r43 —
            // only the FULL leg annotates the RAM copy (see
            // `push_message`); other permanent codes log only here.
            if crate::storage::is_storage_full(&e) {
                if msg.get("error").is_none() {
                    if let Some(obj) = msg.as_object_mut() {
                        obj.insert(
                            "error".to_string(),
                            serde_json::json!({"type": "error", "message": crate::types::db_error_message_for_anyhow(&e)}),
                        );
                    }
                }
            }
        }
        if let Some(s) = lock_unpoisoned(&self.sessions).get_mut(session_id) {
            s.messages.push(msg);
        }
        Ok(())
    }

    fn to_chat(&self, session_id: &str) -> Vec<ChatMessage> {
        let mut out = Vec::new();
        for m in self.messages(session_id) {
            // Internal messages carry `role`; V2-shaped ones may only carry `type`.
            let role = m
                .get("role")
                .and_then(|v| v.as_str())
                .or_else(|| m.get("type").and_then(|v| v.as_str()))
                .unwrap_or("user")
                .to_string();
            match role.as_str() {
                "user" => {
                    let text = m
                        .pointer("/content/0/text")
                        .and_then(|v| v.as_str())
                        .or_else(|| m.get("text").and_then(|v| v.as_str()))
                        .unwrap_or("")
                        .to_string();
                    // parts may hold multiple texts
                    let mut user_text = if let Some(parts) = m.get("content").and_then(|v| v.as_array()) {
                        let joined = parts
                            .iter()
                            .filter_map(|p| p.get("text").and_then(|t| t.as_str()))
                            .collect::<Vec<_>>()
                            .join("\n");
                        if joined.is_empty() { text } else { joined }
                    } else {
                        text
                    };
                    if let Some(skills) = m.get("skills").and_then(Value::as_array) {
                        for skill in skills {
                            if let Some(skill_text) = skill.get("text").and_then(Value::as_str).filter(|text| !text.is_empty()) {
                                user_text.push_str("\n\n");
                                user_text.push_str(skill_text);
                            }
                        }
                    }
                    out.push(ChatMessage::text("user", user_text));
                }
                "assistant" => {
                    let mut texts: Vec<String> = Vec::new();
                    let mut calls: Vec<Value> = Vec::new();
                    let mut results: Vec<(String, String, String, bool)> = Vec::new();
                    if let Some(parts) = m.get("content").and_then(|v| v.as_array()) {
                        for part in parts {
                            match part.get("type").and_then(|t| t.as_str()) {
                                Some("text") => {
                                    if let Some(text) = part.get("text").and_then(|v| v.as_str()) {
                                        if !text.is_empty() {
                                            texts.push(text.to_string());
                                        }
                                    }
                                }
                                Some("tool") => {
                                    let id = part.get("id").and_then(|v| v.as_str()).unwrap_or("").to_string();
                                    let name = part.get("name").and_then(|v| v.as_str()).unwrap_or("").to_string();
                                    let input = part
                                        .pointer("/state/input")
                                        .filter(|v| v.is_object())
                                        .or_else(|| part.get("input"))
                                        .cloned()
                                        .unwrap_or_else(|| serde_json::json!({}));
                                    let arguments = match &input {
                                        Value::String(raw) => raw.clone(),
                                        other => other.to_string(),
                                    };
                                    calls.push(serde_json::json!({
                                        "id": id,
                                        "type": "function",
                                        "function": {"name": name, "arguments": arguments},
                                    }));
                                    let status = part
                                        .pointer("/state/status")
                                        .or_else(|| part.get("status"))
                                        .and_then(|v| v.as_str())
                                        .unwrap_or("");
                                    let result = match status {
                                        "completed" | "succeeded" | "success" | "done" | "finished" => {
                                            let content = part
                                                .pointer("/state/content")
                                                .and_then(|v| v.as_array())
                                                .map(|items| {
                                                    items
                                                        .iter()
                                                        .filter_map(|item| {
                                                            item.get("text")
                                                                .and_then(|v| v.as_str())
                                                                .or_else(|| item.get("uri").and_then(|v| v.as_str()))
                                                        })
                                                        .collect::<Vec<_>>()
                                                        .join("\n")
                                                })
                                                .unwrap_or_default();
                                            Some((content, false))
                                        }
                                        "error" | "failed" | "errored" => Some((
                                            part.pointer("/state/error/message")
                                                .and_then(|v| v.as_str())
                                                .unwrap_or("Tool execution failed")
                                                .to_string(),
                                            true,
                                        )),
                                        _ => None,
                                    };
                                    if let Some((result, is_error)) = result {
                                        results.push((id, name, result, is_error));
                                    }
                                }
                                _ => {}
                            }
                        }
                    }
                    let mut cm = ChatMessage::text("assistant", texts.join("\n"));
                    if !calls.is_empty() {
                        cm.tool_calls = Some(Value::Array(calls));
                    }
                    if !texts.is_empty() || cm.tool_calls.is_some() {
                        out.push(cm);
                    }
                    for (id, name, text, is_error) in results {
                        let mut tm = if is_error {
                            let mut message = ChatMessage::text("tool", "");
                            message.content = Some(serde_json::json!({"text": text, "is_error": true}));
                            message
                        } else {
                            ChatMessage::text("tool", text)
                        };
                        tm.tool_call_id = Some(id);
                        tm.name = Some(name);
                        out.push(tm);
                    }
                }
                "tool" => {
                    let is_error = m.pointer("/content/0/is_error").and_then(Value::as_bool) == Some(true)
                        || m.pointer("/content/0/isError").and_then(Value::as_bool) == Some(true)
                        || m.get("is_error").and_then(Value::as_bool) == Some(true)
                        || m.pointer("/state/status")
                            .and_then(Value::as_str)
                            .is_some_and(|status| matches!(status, "error" | "failed" | "errored"))
                        || m.pointer("/content/0/status")
                            .and_then(Value::as_str)
                            .is_some_and(|status| matches!(status, "error" | "failed" | "errored"));
                    let text = if m.pointer("/content/0/text").and_then(Value::as_str).is_some() {
                        m.pointer("/content/0/text").and_then(Value::as_str).unwrap_or("").to_string()
                    } else {
                        content_text(&m)
                    };
                    let mut cm = if is_error {
                        let mut message = ChatMessage::text("tool", "");
                        message.content = Some(serde_json::json!({"text": text, "is_error": true}));
                        message
                    } else {
                        ChatMessage::text("tool", text)
                    };
                    cm.tool_call_id = m.pointer("/content/0/id").and_then(|v| v.as_str()).map(|s| s.to_string());
                    cm.name = m.pointer("/content/0/name").and_then(|v| v.as_str()).map(|s| s.to_string());
                    out.push(cm);
                }
                "system" => {
                    out.push(ChatMessage::text("system", content_text(&m)));
                }
                "skill" => {
                    let text = content_text(&m);
                    if !text.is_empty() {
                        let name = m.get("name").and_then(Value::as_str).unwrap_or("");
                        let rendered = if name.is_empty() { text } else { format!("{name}\n\n{text}") };
                        out.push(ChatMessage::text("user", rendered));
                    }
                }
                "synthetic" => {
                    // Providers only accept user/assistant/tool/system roles.
                    out.push(ChatMessage::text("user", content_text(&m)));
                }
                _ => {}
            }
        }
        out
    }

    /// Run prompt: executes tool loop server-side until model stops calling tools.
    pub async fn run_prompt(&self, session_id: &str, text: String) -> anyhow::Result<Value> {
        self.run_prompt_with_files(session_id, text, Vec::new()).await
    }

    /// [`Engine::run_prompt`] with direct file attachments: `files`
    /// entries (see [`Engine::externalize_attachments`]) are
    /// externalized into blobs and appended to the stored user
    /// message as media-ref content parts (and as top-level `files`
    /// in the upstream user-message shape). Files carried by a
    /// popped `user` inbox item's payload are included first, then
    /// these direct files.
    pub async fn run_prompt_with_files(&self, session_id: &str, text: String, files: Vec<Value>) -> anyhow::Result<Value> {
        self.run_prompt_with_trace(session_id, text, files, Vec::new()).await
    }

    /// [`Engine::run_prompt_with_files`] with inbound trace-context
    /// pairs (from `providers::traceparent_headers` on the HTTP
    /// handler's `HeaderMap`) echoed on every provider `stream_chat`
    /// call in the tool loop. Empty (the default for internal
    /// callers) sends no trace headers.
    pub async fn run_prompt_with_trace(
        &self,
        session_id: &str,
        text: String,
        files: Vec<Value>,
        trace_headers: Vec<(String, String)>,
    ) -> anyhow::Result<Value> {
        lock_unpoisoned(&self.running).insert(session_id.to_string());
        let result = self.run_prompt_inner(session_id, text, files, &trace_headers).await;
        lock_unpoisoned(&self.running).remove(session_id);
        result
    }

    /// Supervised [`Engine::run_prompt_with_trace`] for detached
    /// (spawned) callers (r43): polls the prompt loop under
    /// `catch_unwind` so a panic neither vanishes silently nor
    /// strands the session in `running` (its cleanup is skipped by
    /// the unwind). On panic: logs [`format_run_prompt_panic_log_line`]
    /// (session id only, payload dropped), removes the `running`
    /// marker, and returns a generic `Err` the caller's existing
    /// failure handling surfaces (e.g. the HTTP prompt spawn emits
    /// `session.execution.failed`). Non-panic results pass through
    /// unchanged. Compiles under `panic = "abort"` too (the catch
    /// simply never fires there; the process aborts on panic).
    pub async fn run_prompt_supervised(
        &self,
        session_id: &str,
        text: String,
        files: Vec<Value>,
        trace_headers: Vec<(String, String)>,
    ) -> anyhow::Result<Value> {
        use futures_util::FutureExt as _;
        let fut = self.run_prompt_with_trace(session_id, text, files, trace_headers);
        match std::panic::AssertUnwindSafe(fut).catch_unwind().await {
            Ok(result) => result,
            Err(_) => {
                tracing::error!("{}", format_run_prompt_panic_log_line(session_id));
                lock_unpoisoned(&self.running).remove(session_id);
                Err(anyhow::anyhow!("run_prompt panicked for session {session_id}"))
            }
        }
    }

    async fn run_prompt_inner(
        &self,
        session_id: &str,
        text: String,
        direct_files: Vec<Value>,
        trace_headers: &[(String, String)],
    ) -> anyhow::Result<Value> {
        lock_unpoisoned(&self.cancelled).remove(session_id);
        let info = self.get(session_id).context("session not found")?;
        let agent = info.get("agent").and_then(|v| v.as_str()).unwrap_or("build").to_string();
        let (pid, mid) = {
            let m = info.get("model").cloned().unwrap_or(Value::Null);
            // Model.Ref wire shape is `{id, providerID}`; some clients
            // send the catalog field name `modelID` instead of `id`.
            // Accept both so an explicit ref is never silently read as
            // "no model" (empty id).
            let pid = m.get("providerID").and_then(|v| v.as_str()).unwrap_or("").to_string();
            let mid = m
                .get("id")
                .and_then(|v| v.as_str())
                .or_else(|| m.get("modelID").and_then(|v| v.as_str()))
                .or_else(|| m.get("modelId").and_then(|v| v.as_str()))
                .unwrap_or("")
                .to_string();
            if pid.is_empty() && mid.is_empty() {
                // No model specified on the session: default-model
                // fallback (config model, else first catalog model),
                // same as session creation.
                self.default_model()
            } else {
                (if pid.is_empty() { "openrouter".to_string() } else { pid }, mid)
            }
        };
        let cwd = PathBuf::from(&self.directory);
        let sess_dir = session_location_directory(&info).unwrap_or_else(|| self.directory.clone());

        // Delivery: pop the next pending `user` inbox item when one
        // is queued — its id becomes this user message's id, its
        // payload text (when present) its text and its payload
        // `files` its attachments; otherwise mint a fresh id and
        // use the direct `text` argument. Popped (and the user
        // message stored) before model/provider resolution below:
        // an unknown explicit model settles as a provider-error
        // assistant after this, never as an invisible abort that
        // leaves the queued item unconsumed forever.
        let (user_id, mut text, inbox_files, inbox_skills, from_inbox) = self.next_user_message_with_skills_and_source(session_id, text);
        // Direct `run_prompt` calls did not pass through the HTTP prompt
        // admission path, so run the `session.prompt` plugin hook here.
        if !from_inbox {
            let prompt_event = serde_json::json!({
                "sessionID": session_id,
                "messageID": user_id,
                "prompt": {"text": text},
                "delivery": "steer",
            });
            match crate::plugin_host::trigger_hook_async(&sess_dir, "session", "prompt", &prompt_event).await {
                Ok(updated) => {
                    if let Some(rewritten) = updated.pointer("/prompt/text").and_then(Value::as_str) {
                        text = rewritten.to_string();
                    }
                }
                Err(error) => tracing::warn!(target: "plugin_host", error = %error, "session.prompt plugin hook failed"),
            }
        }
        // Attachments: inbox payload files first, then any direct
        // files. Externalizing stores each blob content-addressed
        // and yields media-ref parts appended after the text part;
        // the same refs are mirrored into top-level `files` in the
        // upstream user-message shape (`{uri: "media:<hash>", mime,
        // bytes?, name?, source?}` — the wire projection keeps
        // `files` for user messages and drops `content`).
        let mut all_files = inbox_files;
        all_files.extend(direct_files);
        let media_blob_on = crate::config::experimental_media_blob(&sess_dir);
        let file_refs = if media_blob_on {
            // Blob-store failure propagates (upstream `save` orDie):
            // no user message is stored without its files; the
            // spawned caller surfaces `session.execution.failed`.
            self.externalize_attachments(session_id, &user_id, &all_files)?
        } else {
            // Flag off (upstream `blob.ts:329` `externalizePayload`
            // returns input unchanged): keep attachments inline
            // verbatim — no blob row and no new ref; `media:` refs
            // already stored stay refs.
            all_files
        };
        let mut content: Vec<Value> = vec![serde_json::json!({"type":"text","text": text})];
        content.extend(file_refs.clone());
        let mut user_msg = serde_json::json!({
            "id": user_id, "sessionID": session_id, "role": "user",
            "type": "user", "text": text,
            "agent": agent, "model": {"id": mid, "providerID": pid},
            "content": content,
            "time": {"created": now_ms()}
        });
        if !file_refs.is_empty() {
            user_msg["files"] = if media_blob_on {
                Value::Array(
                    file_refs
                        .iter()
                        .map(|r| {
                            let mut entry = serde_json::Map::new();
                            entry.insert("uri".to_string(), r.get("uri").cloned().unwrap_or(Value::Null));
                            entry.insert(
                                "mime".to_string(),
                                r.get("mime")
                                    .cloned()
                                    .unwrap_or_else(|| serde_json::json!("application/octet-stream")),
                            );
                            for key in ["bytes", "name", "source"] {
                                if let Some(v) = r.get(key) {
                                    entry.insert(key.to_string(), v.clone());
                                }
                            }
                            Value::Object(entry)
                        })
                        .collect(),
                )
            } else {
                // Inline-retained entries verbatim (upstream stored
                // file as given): the ref mapping above would drop
                // inline `data`/`url` payloads.
                Value::Array(file_refs.clone())
            };
        }
        if !inbox_skills.is_empty() {
            let skills = Value::Array(
                inbox_skills
                    .into_iter()
                    .filter(|skill| skill.is_object())
                    .map(|skill| {
                        let mut out = serde_json::Map::new();
                        for key in ["id", "name", "text", "mention"] {
                            if let Some(value) = skill.get(key).filter(|value| !value.is_null()) {
                                out.insert(key.to_string(), value.clone());
                            }
                        }
                        Value::Object(out)
                    })
                    .collect(),
            );
            user_msg["skills"] = skills;
        }
        self.push_message(session_id, user_msg);
        let delivered = serde_json::json!({"inboxID": user_id});
        self.bus.session_event("session.inbox.delivered", session_id, delivered.clone());
        self.record_event(session_id, "session.inbox.delivered", &delivered);

        // Resolve the model/provider for this step. An explicitly
        // requested but unknown model/provider settles immediately as
        // a provider-error assistant (the same shape a failing
        // `stream_chat` stores below), so clients polling messages
        // see the user prompt answered with `finish: "error"` instead
        // of an execution that vanished with no stored messages.
        // No default-model substitution here: fallback applies only
        // when no model was specified at all (handled above).
        let model = match self.registry.model(&pid, &mid) {
            Some(model) => model,
            None => {
                let e = anyhow::anyhow!("model not found: {pid}/{mid}");
                self.push_provider_error(session_id, &agent, &pid, &mid, &e);
                return Err(e);
            }
        };
        let provider = match self.registry.get(&pid) {
            Some(provider) => provider,
            None => {
                let e = anyhow::anyhow!("provider not found: {pid}");
                self.push_provider_error(session_id, &agent, &pid, &mid, &e);
                return Err(e);
            }
        };

        // Local stdio MCP servers are started (async process spawn) and given a
        // bounded startup grace before the first step builds tool defs, so a
        // prompt works even if no location/fs request triggered `ensure` first.
        {
            let directory = self.directory.clone();
            if let Err(error) = tokio::task::spawn_blocking(move || {
                crate::mcp_runtime::ensure_mcp_for_location(&directory);
                crate::mcp_runtime::await_local_mcp_startup(&directory, crate::mcp_runtime::DEFAULT_STARTUP_GRACE);
            })
            .await
            {
                tracing::warn!("local MCP startup preparation failed: {error}");
            }
        }

        // Model-visible catalog: tools whole-action denied by `tool.use`
        // policy are hidden before the provider sees them (upstream
        // `isActionDenied`); execution-time enforcement still applies to
        // resource-specific denies and `experimental.tool.auto` asks.
        // Configured local MCP and attached client-MCP defs are rebuilt per
        // step inside the loop, so a child respawn, server list change, or
        // attach/detach mid-loop is picked up like upstream `Mcp.tools()`
        // running every step. Plugin tools are resolved once per prompt run
        // and participate in the same base list/policy filtering.
        let plugin_tool_infos = crate::plugin_host::plugin_tools_async(&sess_dir).await;
        let mut base_tool_defs = tools::visible_tool_defs(&self.directory);
        for info in &plugin_tool_infos {
            let probe = tools::ToolPermissionRequest {
                action: info.permission_action(),
                resources: vec!["*".to_string()],
                save: Vec::new(),
            };
            if matches!(
                tools::decide_tool_policy(&self.directory, &probe),
                tools::ToolPolicyDecision::Deny { .. }
            ) {
                continue;
            }
            let def = ToolDef {
                name: info.id.clone(),
                description: info.description.clone(),
                parameters: info.parameters.clone(),
            };
            base_tool_defs.retain(|existing| existing.name != def.name);
            base_tool_defs.push(def);
        }
        let max_steps = max_steps_from_env();
        let system = system_prompt(&self.directory);
        let mut last_assistant = Value::Null;
        let mut length_streak: usize = 0;

        for step in 0..max_steps {
            if lock_unpoisoned(&self.cancelled).contains(session_id) {
                break;
            }
            let mut msgs = self.to_chat(session_id);
            let mut system_text = system.clone();
            // Local configured + attached client-MCP tools for this step:
            // local runtime tools contribute mapped defs (filtered by
            // `tool.use` deny), attached tools shadow same-named local/base
            // defs (`merge_attached_mcp_tool_defs`). The blocking ensure +
            // snapshot/refresh runs off the async worker. `mcp_tools` also
            // drives permission assertions and execution dispatch below.
            let (mcp_tools, mcp_content_tools) = {
                let directory = self.directory.clone();
                match tokio::task::spawn_blocking(move || {
                    crate::mcp_runtime::ensure_mcp_for_location(&directory);
                    crate::mcp_runtime::await_local_mcp_startup(&directory, crate::mcp_runtime::DEFAULT_STARTUP_GRACE);
                    (mcp_tool_routes_for_step(&directory), mcp_content_tool_defs(&directory))
                })
                .await
                {
                    Ok(tools) => tools,
                    Err(error) => {
                        tracing::warn!("local MCP tool refresh failed: {error}");
                        (Vec::new(), Vec::new())
                    }
                }
            };
            let mut tool_defs = merge_attached_mcp_tool_defs(base_tool_defs.clone(), &mcp_tools);
            for def in &mcp_content_tools {
                if !tool_defs.iter().any(|existing| existing.name == def.name) {
                    tool_defs.push(def.clone());
                }
            }
            if let Err(error) = apply_session_context_hook(
                &sess_dir,
                session_id,
                &agent,
                &pid,
                &mid,
                &mut system_text,
                &mut msgs,
                &mut tool_defs,
            )
            .await
            {
                tracing::warn!(target: "plugin_host", error = %error, "session.context plugin hook failed");
            }
            if !system_text.is_empty() {
                msgs.insert(0, ChatMessage::text("system", system_text));
            }
            let started = now_ms();
            let assistant_id = gen_id("msg");
            let mut stream = match provider.stream_chat(&model, &msgs, &tool_defs, session_id, trace_headers).await {
                Ok(s) => s,
                Err(e) => {
                    let e = e.context(format!("provider stream failed at step {} for session {session_id}", step + 1));
                    self.push_provider_error(session_id, &agent, &pid, &mid, &e);
                    return Err(e);
                }
            };
            let mut text_out = String::new();
            let mut reasoning_out = String::new();
            let mut calls: HashMap<usize, (String, String, String)> = HashMap::new(); // idx -> (id,name,args)
            let mut usage = Value::Null;
            let mut finish_raw: Option<String> = None;
            let mut block_order: Vec<&'static str> = Vec::new();
            let mut first_token_at: Option<i64> = None;
            let mut stream_err: Option<anyhow::Error> = None;
            let mut interrupted = false;
            while let Some(ev) = stream.next().await {
                if lock_unpoisoned(&self.cancelled).contains(session_id) {
                    interrupted = true;
                    break;
                }
                match ev {
                    Ok(StreamEvent::TextDelta(t)) => {
                        if !block_order.contains(&"text") {
                            block_order.push("text");
                        }
                        first_token_at.get_or_insert_with(now_ms);
                        text_out.push_str(&t);
                        let data = serde_json::json!({"assistantMessageID": assistant_id, "ordinal": 0, "delta": t});
                        self.bus.session_event("session.text.delta", session_id, data.clone());
                        self.record_event(session_id, "session.text.delta", &data);
                    }
                    Ok(StreamEvent::ReasoningDelta(t)) => {
                        if !block_order.contains(&"reasoning") {
                            block_order.push("reasoning");
                        }
                        first_token_at.get_or_insert_with(now_ms);
                        reasoning_out.push_str(&t);
                        let data = serde_json::json!({"assistantMessageID": assistant_id, "ordinal": 0, "delta": t});
                        self.bus.session_event("session.reasoning.delta", session_id, data.clone());
                        self.record_event(session_id, "session.reasoning.delta", &data);
                    }
                    Ok(StreamEvent::ToolCallDelta {
                        index,
                        id,
                        name,
                        args_delta,
                    }) => {
                        if !block_order.contains(&"tool") {
                            block_order.push("tool");
                        }
                        first_token_at.get_or_insert_with(now_ms);
                        merge_tool_call_delta(&mut calls, index, id, name, &args_delta);
                    }
                    Ok(StreamEvent::Usage(u)) => usage = u,
                    Ok(StreamEvent::Done { finish_reason }) => {
                        if let Some(reason) = finish_reason {
                            finish_raw = Some(reason);
                        }
                    }
                    Err(e) => {
                        stream_err = Some(e);
                        break;
                    }
                }
            }
            let streamed_at = now_ms();

            if interrupted || lock_unpoisoned(&self.cancelled).contains(session_id) {
                let mut tool_parts = Vec::new();
                for call in ordered_tool_calls(&mut calls) {
                    tool_parts.push(tool_error_part(
                        &call.id,
                        &call.name,
                        serde_json::json!({}),
                        "aborted",
                        "Tool execution interrupted",
                        started,
                        now_ms(),
                        false,
                    ));
                }
                let content = assistant_content(&block_order, &reasoning_out, &text_out, tool_parts);
                let assistant = assistant_message(
                    &assistant_id,
                    session_id,
                    &agent,
                    &pid,
                    &mid,
                    "error",
                    finish_raw.as_deref(),
                    content,
                    &usage,
                    started,
                    first_token_at,
                    Some((streamed_at, now_ms())),
                    Some(serde_json::json!({"type": "aborted", "message": "Step interrupted"})),
                );
                self.push_message(session_id, assistant.clone());
                return Ok(assistant);
            }

            if let Some(e) = stream_err {
                let e = e.context(format!("provider stream failed at step {} for session {session_id}", step + 1));
                let text = format!("{e:#}");
                // A provider-side argument validation error (config
                // providers emit it after `Done` for malformed assembled
                // args, at any finish reason) must settle, not abort: fall
                // through so the per-call branches below route it —
                // `length` first (`tool.input-incomplete`),
                // content-filter/unknown next (`provider_error`), then
                // `tool.input-json` for the parse error on executable
                // finishes (`tool-calls`/`stop`). Transport errors (no
                // marker, or no calls to settle) return Err as before.
                let malformed_args = text.contains(crate::providers::MALFORMED_ARGS_MARKER) && !calls.is_empty();
                if !malformed_args {
                    let mut tool_parts = Vec::new();
                    for call in ordered_tool_calls(&mut calls) {
                        tool_parts.push(tool_error_part(
                            &call.id,
                            &call.name,
                            serde_json::json!({}),
                            "aborted",
                            "Tool execution interrupted",
                            started,
                            now_ms(),
                            false,
                        ));
                    }
                    let content = assistant_content(&block_order, &reasoning_out, &text_out, tool_parts);
                    let assistant = assistant_message(
                        &assistant_id,
                        session_id,
                        &agent,
                        &pid,
                        &mid,
                        "error",
                        finish_raw.as_deref(),
                        content,
                        &usage,
                        started,
                        first_token_at,
                        Some((streamed_at, now_ms())),
                        Some(serde_json::json!({"type": "provider.transport", "message": text})),
                    );
                    self.push_message(session_id, assistant.clone());
                    self.bus.session_event("session.execution.failed", session_id, assistant.clone());
                    self.record_event(session_id, "session.execution.failed", &assistant);
                    return Err(e);
                }
                // Malformed args: fall through without an assistant error.
                // The canonical finish routes each call below (`length` →
                // tool.input-incomplete plus synthetic continuation,
                // content-filter/unknown → provider_error, otherwise the
                // parse error → tool.input-json on the next step).
            }

            // (id, name, input, parse_error) — malformed args are surfaced to the
            // model as a tool error, never executed as empty-object arguments.
            let mut call_list: Vec<ParsedToolCall> = Vec::new();
            for call in ordered_tool_calls(&mut calls) {
                let (input, parse_error) = match serde_json::from_str::<Value>(&call.args) {
                    Ok(Value::Object(map)) => (Value::Object(map), None),
                    Ok(other) => (
                        other,
                        Some(format!(
                            "The tool input must be a JSON object, so the call was not executed: {}",
                            call.args
                        )),
                    ),
                    Err(e) => (
                        serde_json::json!({}),
                        Some(format!(
                            "The tool input could not be parsed as JSON, so the call was not executed. Reissue the call with valid JSON arguments ({e}): {}",
                            call.args
                        )),
                    ),
                };
                call_list.push(ParsedToolCall {
                    id: call.id,
                    name: call.name,
                    input,
                    parse_error,
                });
            }

            let finish = canonical_finish_reason(finish_raw.as_deref(), !call_list.is_empty());
            let provider_error = if finish == "content-filter" {
                Some(serde_json::json!({
                    "type": "provider.content-filter",
                    "message": "Provider blocked the response",
                }))
            } else if finish == "unknown" {
                Some(serde_json::json!({
                    "type": "provider.invalid-output",
                    "message": "The provider response ended with an unknown finish reason.",
                }))
            } else {
                None
            };

            // Only a completed turn may execute local tools. Truncated or filtered
            // responses settle their calls as failures, matching upstream.
            let execute_tools = finish == "stop" || finish == "tool-calls";
            let mut tool_parts: Vec<Value> = Vec::new();
            let mut successful_calls: Vec<(String, String, Value, String)> = Vec::new();
            let mut failed_calls: Vec<(String, String, Value, Value)> = Vec::new();
            let mut cancelled_during_tools = false;
            for call in &call_list {
                let input = if call.input.is_object() {
                    call.input.clone()
                } else {
                    serde_json::json!({})
                };
                // Managed-policy enforcement (upstream
                // `ManagedPolicy.toolPolicy`/`saveDenied` as consumed by
                // `Permission.evaluateInput`): a `tool.use` deny blocks the
                // call with a tool part error and the tool never executes;
                // an `experimental.tool.auto` deny makes the call an `ask`
                // — like upstream `Permission.assert`, the ask registers
                // in the permission request store, publishes
                // `permission.asked`, and blocks until a client replies
                // via the permission reply route (allow -> execute, with
                // "always" persisting the request's save candidates in
                // the reply handler; reject -> `permission.rejected`),
                // the optional `OPENCODE_RUST_PERMISSION_TIMEOUT_MS`
                // elapses (unattended denial, as before), or the session
                // is interrupted (aborted part below). When
                // `experimental.permission.save` denies saving, the asked
                // request carries no save candidates, so no approval can be
                // persisted for it. Only calls that would otherwise execute
                // are checked; length/filter/parse/abort settlements keep
                // their existing precedence.
                let mut permission_block: Option<(String, String)> = None;
                if execute_tools
                    && call.parse_error.is_none()
                    && !call.name.is_empty()
                    && !cancelled_during_tools
                    && !lock_unpoisoned(&self.cancelled).contains(session_id)
                {
                    // MCP tools (configured local and attached client) assert
                    // under their mapped name with `resources: ["*"]`/`save:
                    // ["*"]` (upstream McpTool `permission.assert`,
                    // tool/mcp.ts:105-111); local built-ins keep their
                    // derived request. Machine tools (round46 P3) yield the
                    // upstream assert sequence (external_directory, read,
                    // edit, ...), each evaluated in order below — the closest
                    // Rust shape to upstream's per-assert `Permission.assert`
                    // calls (see the mapping table in tools.rs).
                    let plugin_permission_tool = plugin_tool_infos.iter().find(|tool| tool.id == call.name);
                    let requests: Vec<tools::ToolPermissionRequest> =
                        if let Some((route, _)) = mcp_tools.iter().find(|(route, _)| route.mapped_name == call.name) {
                            vec![tools::ToolPermissionRequest {
                                action: route.mapped_name.clone(),
                                resources: vec!["*".to_string()],
                                save: vec!["*".to_string()],
                            }]
                        } else if let Some(plugin_tool) = plugin_permission_tool {
                            vec![tools::ToolPermissionRequest {
                                action: plugin_tool.permission_action(),
                                resources: vec!["*".to_string()],
                                save: vec!["*".to_string()],
                            }]
                        } else if tools::is_machine_tool(&call.name) && crate::routes_misc::machines_enabled(&self.directory) {
                            tools::machine_tool_permission_requests(&call.name, &call.input, &cwd)
                        } else {
                            vec![tools::tool_permission_request(&call.name, &call.input, &cwd)]
                        };
                    for request in &requests {
                        if permission_block.is_some() || lock_unpoisoned(&self.cancelled).contains(session_id) {
                            break;
                        }
                        let decision = tools::decide_tool_policy(&self.directory, request);
                        let base_effect = match &decision {
                            tools::ToolPolicyDecision::Deny { .. } => "deny",
                            tools::ToolPolicyDecision::Ask { .. } => "ask",
                            tools::ToolPolicyDecision::Allow { .. } => "allow",
                        };
                        let mut effective_effect = base_effect.to_string();
                        let mut hook_message: Option<String> = None;
                        let hook_event = serde_json::json!({
                            "sessionID": session_id,
                            "agent": agent,
                            "action": request.action,
                            "resources": request.resources,
                            "metadata": {},
                            "effect": base_effect,
                            "message": match &decision {
                                tools::ToolPolicyDecision::Deny { message, .. } => Some(message.clone()),
                                _ => None,
                            },
                        });
                        match crate::plugin_host::trigger_hook_async(&sess_dir, "permission", "evaluate", &hook_event).await {
                            Ok(updated) => {
                                if let Some(effect) = updated.get("effect").and_then(Value::as_str) {
                                    if matches!(effect, "allow" | "ask" | "deny") {
                                        effective_effect = effect.to_string();
                                    }
                                }
                                hook_message = updated.get("message").and_then(Value::as_str).map(str::to_string);
                            }
                            Err(error) => {
                                tracing::warn!(target: "plugin_host", error = %error, "permission.evaluate plugin hook failed");
                            }
                        }
                        match effective_effect.as_str() {
                            "deny" => {
                                let message = hook_message
                                    .or_else(|| match &decision {
                                        tools::ToolPolicyDecision::Deny { message, .. } => Some(message.clone()),
                                        _ => None,
                                    })
                                    .unwrap_or_else(|| format!("Permission {} was denied", request.action));
                                permission_block = Some(("permission.rejected".to_string(), message));
                                break;
                            }
                            "ask" => {
                                let save_denied = decision.save_denied();
                                let save = if save_denied { Vec::new() } else { request.save.clone() };
                                let request_id = gen_id("per");
                                let wire = permission_request_wire(
                                    &request_id,
                                    session_id,
                                    &request.action,
                                    serde_json::json!(request.resources),
                                    serde_json::json!(save),
                                    serde_json::json!({}),
                                    Some(serde_json::json!({"type": "tool", "messageID": assistant_id, "id": call.id})),
                                    None,
                                );
                                // Register before publishing so a reply racing
                                // the `permission.asked` event finds the
                                // request (and its waiter) already in place.
                                let mut reply_rx = crate::routes_misc::register_permission_request(wire.clone());
                                self.bus.session_event("permission.asked", session_id, wire.clone());
                                self.record_event(session_id, "permission.asked", &wire);
                                match wait_permission_reply(&self.cancelled, session_id, &mut reply_rx).await {
                                    PermissionWaitOutcome::Allowed => {}
                                    PermissionWaitOutcome::Rejected(feedback) => {
                                        permission_block = Some((
                                            "permission.rejected".to_string(),
                                            feedback.unwrap_or_else(|| format!("Permission {} was rejected", request.action)),
                                        ));
                                        break;
                                    }
                                    PermissionWaitOutcome::TimedOut => {
                                        crate::routes_misc::cancel_permission_request(session_id, &request_id);
                                        permission_block = Some((
                                            "permission.rejected".to_string(),
                                            format!("Permission {} needs approval, and nobody is present to give it", request.action),
                                        ));
                                        break;
                                    }
                                    PermissionWaitOutcome::Interrupted => {
                                        crate::routes_misc::cancel_permission_request(session_id, &request_id);
                                        // The cancelled set holds this session,
                                        // so the part selection below settles
                                        // this call (and the step) as aborted.
                                        break;
                                    }
                                }
                            }
                            _ => {}
                        }
                    }
                }
                let part = if finish == "length" {
                    tool_error_part(
                        &call.id,
                        &call.name,
                        input,
                        "tool.input-incomplete",
                        LENGTH_TOOL_CONTINUATION,
                        started,
                        now_ms(),
                        false,
                    )
                } else if let Some(error) = &provider_error {
                    tool_error_part(
                        &call.id,
                        &call.name,
                        input,
                        error["type"].as_str().unwrap_or("error"),
                        error["message"].as_str().unwrap_or("Provider failed"),
                        started,
                        now_ms(),
                        false,
                    )
                } else if !execute_tools {
                    tool_error_part(
                        &call.id,
                        &call.name,
                        input,
                        "aborted",
                        "Tool execution interrupted",
                        started,
                        now_ms(),
                        false,
                    )
                } else if let Some(parse_error) = &call.parse_error {
                    tool_error_part(
                        &call.id,
                        &call.name,
                        serde_json::json!({}),
                        "tool.input-json",
                        parse_error,
                        started,
                        now_ms(),
                        false,
                    )
                } else if call.name.is_empty() {
                    tool_error_part(
                        &call.id,
                        "",
                        input,
                        "tool.input-json",
                        "The tool call is missing a tool name, so it was not executed.",
                        started,
                        now_ms(),
                        false,
                    )
                } else if cancelled_during_tools || lock_unpoisoned(&self.cancelled).contains(session_id) {
                    cancelled_during_tools = true;
                    tool_error_part(
                        &call.id,
                        &call.name,
                        input,
                        "aborted",
                        "Tool execution interrupted",
                        started,
                        now_ms(),
                        false,
                    )
                } else if let Some((error_type, message)) = &permission_block {
                    tool_error_part(&call.id, &call.name, input, error_type, message, started, now_ms(), false)
                } else if let Some((route, _)) = mcp_tools.iter().find(|(route, _)| route.mapped_name == call.name) {
                    let result = match route.source {
                        McpToolSource::Attached => {
                            // Attached client-MCP dispatch (round26-4): relay to
                            // the attached host instead of local execution. The
                            // relay stamps `_meta["ai.opencode/sessionID"]`,
                            // fails promptly on disconnect (pending calls are
                            // rejected by the socket handler) and otherwise
                            // times out per the attached execution timeout, so
                            // a dead host settles as a tool error here, never a
                            // hung prompt. A cancel that landed mid-relay
                            // settles the call as aborted.
                            crate::pty_ws::client_mcp_call_tool(
                                &self.directory,
                                &route.server,
                                &route.tool,
                                Some(&call.input),
                                Some(session_id),
                            )
                            .await
                        }
                        McpToolSource::Local => {
                            // Configured local stdio MCP dispatch: run the
                            // blocking runtime call off the async worker and
                            // cooperatively cancel its pending JSON-RPC wait
                            // when the session is interrupted.
                            let cancel_token = Arc::new(std::sync::atomic::AtomicBool::new(false));
                            let directory = self.directory.clone();
                            let server = route.server.clone();
                            let tool = route.tool.clone();
                            let arguments = call.input.clone();
                            let sid = session_id.to_string();
                            let token_for_call = Arc::clone(&cancel_token);
                            let mut joined = tokio::task::spawn_blocking(move || {
                                crate::mcp_runtime::call_tool_blocking_cancellable(
                                    &directory,
                                    &server,
                                    &tool,
                                    &arguments,
                                    Some(&sid),
                                    Some(&token_for_call),
                                )
                            });
                            loop {
                                tokio::select! {
                                    result = &mut joined => {
                                        break match result {
                                            Ok(result) => result,
                                            Err(error) => Err(format!("MCP tool call task failed: {error}")),
                                        };
                                    }
                                    () = tokio::time::sleep(Duration::from_millis(25)) => {
                                        if lock_unpoisoned(&self.cancelled).contains(session_id) {
                                            cancel_token.store(true, std::sync::atomic::Ordering::SeqCst);
                                        }
                                    }
                                }
                            }
                        }
                    };
                    if lock_unpoisoned(&self.cancelled).contains(session_id) {
                        cancelled_during_tools = true;
                        tool_error_part(
                            &call.id,
                            &call.name,
                            input,
                            "aborted",
                            "Tool execution interrupted",
                            started,
                            now_ms(),
                            false,
                        )
                    } else {
                        match result {
                            Ok(raw) => {
                                let (is_error, text) = attached_mcp_call_result(&raw);
                                if is_error {
                                    tool_error_part(&call.id, &call.name, input, "tool.execution", &text, started, now_ms(), true)
                                } else {
                                    successful_calls.push((call.id.clone(), call.name.clone(), call.input.clone(), text.clone()));
                                    completed_tool_part(&call.id, &call.name, input, &text, started, now_ms())
                                }
                            }
                            Err(error) => tool_error_part(&call.id, &call.name, input, "tool.execution", &error, started, now_ms(), true),
                        }
                    }
                } else if is_mcp_content_tool(&call.name) && mcp_content_tools.iter().any(|def| def.name == call.name) {
                    match execute_mcp_content_tool(&self.directory, &call.name, &call.input).await {
                        Ok(text) if !lock_unpoisoned(&self.cancelled).contains(session_id) => {
                            successful_calls.push((call.id.clone(), call.name.clone(), call.input.clone(), text.clone()));
                            completed_tool_part(&call.id, &call.name, input, &text, started, now_ms())
                        }
                        Ok(_) => {
                            cancelled_during_tools = true;
                            tool_error_part(
                                &call.id,
                                &call.name,
                                input,
                                "aborted",
                                "Tool execution interrupted",
                                started,
                                now_ms(),
                                false,
                            )
                        }
                        Err(message) if !lock_unpoisoned(&self.cancelled).contains(session_id) => {
                            tool_error_part(&call.id, &call.name, input, "tool.execution", &message, started, now_ms(), true)
                        }
                        Err(_) => {
                            cancelled_during_tools = true;
                            tool_error_part(
                                &call.id,
                                &call.name,
                                input,
                                "aborted",
                                "Tool execution interrupted",
                                started,
                                now_ms(),
                                false,
                            )
                        }
                    }
                } else if let Some(plugin_tool) = plugin_tool_infos.iter().find(|tool| tool.id == call.name) {
                    let plugin_ctx = serde_json::json!({
                        "sessionID": session_id,
                        "agent": agent,
                        "messageID": assistant_id,
                        "id": call.id,
                        "codemode": false,
                    });
                    let outcome =
                        crate::plugin_host::call_plugin_tool_async(&self.directory, &plugin_tool.id, &call.input, &plugin_ctx).await;
                    if lock_unpoisoned(&self.cancelled).contains(session_id) {
                        cancelled_during_tools = true;
                        tool_error_part(
                            &call.id,
                            &call.name,
                            input,
                            "aborted",
                            "Tool execution interrupted",
                            started,
                            now_ms(),
                            false,
                        )
                    } else {
                        match outcome {
                            crate::plugin_host::PluginToolOutcome::Ok { text, .. } => {
                                successful_calls.push((call.id.clone(), call.name.clone(), call.input.clone(), text.clone()));
                                completed_tool_part(&call.id, &call.name, input, &text, started, now_ms())
                            }
                            crate::plugin_host::PluginToolOutcome::Error { message, .. } => {
                                tool_error_part(&call.id, &call.name, input, "tool.execution", &message, started, now_ms(), true)
                            }
                        }
                    }
                } else if tools::is_machine_tool(&call.name) && crate::routes_misc::machines_enabled(&self.directory) {
                    // Machine tools (round46 P3): peer/fs driver RPCs
                    // are async, so await the executor here in the
                    // prompt loop (like attached-MCP relay above)
                    // rather than bridging a blocking call onto a
                    // worker. A cancel that landed mid-call settles
                    // aborted, as with the relay branch.
                    match tools::execute_machine_tool(&call.name, &call.input, &cwd).await {
                        Ok(text) if !lock_unpoisoned(&self.cancelled).contains(session_id) => {
                            successful_calls.push((call.id.clone(), call.name.clone(), call.input.clone(), text.clone()));
                            completed_tool_part(&call.id, &call.name, input, &text, started, now_ms())
                        }
                        Ok(_) => {
                            cancelled_during_tools = true;
                            tool_error_part(
                                &call.id,
                                &call.name,
                                input,
                                "aborted",
                                "Tool execution interrupted",
                                started,
                                now_ms(),
                                false,
                            )
                        }
                        Err(message) if !lock_unpoisoned(&self.cancelled).contains(session_id) => {
                            tool_error_part(&call.id, &call.name, input, "tool.execution", &message, started, now_ms(), true)
                        }
                        Err(_) => {
                            cancelled_during_tools = true;
                            tool_error_part(
                                &call.id,
                                &call.name,
                                input,
                                "aborted",
                                "Tool execution interrupted",
                                started,
                                now_ms(),
                                false,
                            )
                        }
                    }
                } else {
                    let result = tools::execute(&call.name, &call.input, &cwd);
                    successful_calls.push((call.id.clone(), call.name.clone(), call.input.clone(), result.clone()));
                    completed_tool_part(&call.id, &call.name, input, &result, started, now_ms())
                };
                if part["state"]["status"].as_str() == Some("error") {
                    let error = part["state"]["error"].clone();
                    failed_calls.push((call.id.clone(), call.name.clone(), call.input.clone(), error));
                }
                tool_parts.push(part);
            }

            let mut assistant_error = provider_error;
            if cancelled_during_tools {
                assistant_error = Some(serde_json::json!({"type": "aborted", "message": "Step interrupted"}));
            }
            let content = assistant_content(&block_order, &reasoning_out, &text_out, tool_parts);
            let assistant = assistant_message(
                &assistant_id,
                session_id,
                &agent,
                &pid,
                &mid,
                &finish,
                finish_raw.as_deref(),
                content,
                &usage,
                started,
                first_token_at,
                Some((streamed_at, now_ms())),
                assistant_error,
            );
            self.push_message(session_id, assistant.clone());
            last_assistant = assistant.clone();

            for (cid, name, _input, result) in &successful_calls {
                let data = serde_json::json!({
                    "assistantMessageID": assistant_id,
                    "id": cid,
                    "name": name,
                    "content": [{"type": "text", "text": result}],
                    "executed": false,
                });
                self.bus.session_event("session.tool.success", session_id, data.clone());
                self.record_event(session_id, "session.tool.success", &data);
            }
            for (cid, name, _input, error) in &failed_calls {
                let data = serde_json::json!({
                    "assistantMessageID": assistant_id,
                    "id": cid,
                    "name": name,
                    "error": error,
                    "executed": false,
                });
                self.bus.session_event("session.tool.failed", session_id, data.clone());
                self.record_event(session_id, "session.tool.failed", &data);
            }

            if finish == "content-filter" {
                return Err(anyhow::anyhow!("Provider blocked the response"));
            }
            if finish == "unknown" {
                return Err(anyhow::anyhow!("The provider response ended with an unknown finish reason."));
            }
            if cancelled_during_tools {
                return Ok(assistant);
            }
            if finish == "length" {
                length_streak += 1;
                if length_streak >= 3 {
                    return Err(anyhow::anyhow!(
                        "Response still truncated after two output token limit continuations"
                    ));
                }
                if step + 1 < max_steps {
                    self.add_synthetic(session_id, LENGTH_CONTINUATION.to_string())?;
                    continue;
                }
                break;
            }
            length_streak = 0;
            if call_list.is_empty() {
                break;
            }
            if !execute_tools {
                break;
            }
        }
        Ok(last_assistant)
    }
}

/// Origin of an MCP tool route: attached client host or configured local
/// stdio runtime. Attached routes win same-mapped-name conflicts.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum McpToolSource {
    Attached,
    Local,
}

/// One MCP tool as offered to the model: the upstream mapped name plus the
/// `(server, raw tool)` pair execution dispatch uses, and its origin.
#[derive(Clone, Debug, PartialEq, Eq)]
struct McpToolRoute {
    mapped_name: String,
    server: String,
    tool: String,
    source: McpToolSource,
}

/// Upstream `normalizedName` (`tool/runtime.ts:377`): every character
/// outside `[a-zA-Z0-9_-]` becomes `_`.
fn normalize_mcp_tool_component(value: &str) -> String {
    value
        .chars()
        .map(|ch| {
            if ch.is_ascii_alphanumeric() || ch == '_' || ch == '-' {
                ch
            } else {
                '_'
            }
        })
        .collect()
}

/// Model-facing name for an MCP tool, mirroring upstream `McpTool.name`
/// (`tool/mcp.ts:28-30`) over `effectiveName`/`normalizedName`
/// (`tool/runtime.ts:377-382`): the registry namespace is
/// `normalizedName(server)`, and the effective name is
/// `${namespace.replaceAll(".", "_")}_${normalizedName(tool)}` (the
/// dot pass is a no-op after normalization, kept for parity). E.g.
/// server `tui` + tool `open_terminal` -> `tui_open_terminal`.
fn attached_mcp_mapped_name(server: &str, tool: &str) -> String {
    let namespace = normalize_mcp_tool_component(server).replace('.', "_");
    format!("{}_{}", namespace, normalize_mcp_tool_component(tool))
}

/// Run the `session.context` plugin hook against the step's system
/// prompt, chat history and model-visible tool definitions. Supports
/// mutating `system` text parts, `messages`, and (description/input
/// schema of) `tools`; unknown/additive tools are ignored because they
/// have no executable dispatch entry.
async fn apply_session_context_hook(
    directory: &str,
    session_id: &str,
    agent: &str,
    pid: &str,
    mid: &str,
    system: &mut String,
    messages: &mut Vec<ChatMessage>,
    tools: &mut Vec<ToolDef>,
) -> Result<(), String> {
    let mut tools_map = serde_json::Map::new();
    for def in tools.iter() {
        tools_map.insert(
            def.name.clone(),
            serde_json::json!({
                "description": def.description,
                "input": def.parameters,
            }),
        );
    }
    let system_parts: Vec<Value> = if system.is_empty() {
        Vec::new()
    } else {
        vec![serde_json::json!({"type": "text", "text": system})]
    };
    let event = serde_json::json!({
        "sessionID": session_id,
        "agent": agent,
        "model": {"providerID": pid, "id": mid},
        "system": system_parts,
        "messages": serde_json::to_value(&*messages).unwrap_or_else(|_| Value::Array(Vec::new())),
        "options": {},
        "tools": Value::Object(tools_map),
    });
    let updated = crate::plugin_host::trigger_hook_async(directory, "session", "context", &event).await?;
    if let Some(parts) = updated.get("system").and_then(Value::as_array) {
        let mut joined: Vec<String> = Vec::new();
        for part in parts {
            if let Some(text) = part.as_str() {
                if !text.is_empty() {
                    joined.push(text.to_string());
                }
            } else if let Some(text) = part.get("text").and_then(Value::as_str) {
                if !text.is_empty() {
                    joined.push(text.to_string());
                }
            }
        }
        *system = joined.join("\n");
    }
    if let Some(updated_messages) = updated.get("messages").and_then(Value::as_array) {
        let mut parsed = Vec::with_capacity(updated_messages.len());
        let mut valid = true;
        for message in updated_messages {
            match serde_json::from_value::<ChatMessage>(message.clone()) {
                Ok(item) => parsed.push(item),
                Err(_) => {
                    valid = false;
                    break;
                }
            }
        }
        if valid {
            *messages = parsed;
        }
    }
    if let Some(updated_tools) = updated.get("tools").and_then(Value::as_object) {
        let mut next: Vec<ToolDef> = Vec::new();
        for def in tools.iter() {
            let Some(patched) = updated_tools.get(&def.name) else {
                // Removing a tool from the context tools map hides it from
                // the model for this step.
                continue;
            };
            let mut next_def = def.clone();
            if let Some(description) = patched.get("description").and_then(Value::as_str) {
                next_def.description = description.to_string();
            }
            if let Some(input) = patched.get("input").filter(|value| value.is_object()) {
                next_def.parameters = input.clone();
            }
            next.push(next_def);
        }
        *tools = next;
    }
    Ok(())
}

/// Candidate attached-server names for `directory`: registered
/// attaches first (`client_mcp_attaches`, attached precedence over
/// configured), then configured MCP server names from the merged raw
/// config (`mcp.servers` map, else the legacy direct `mcp` map — the
/// same source `mcp_runtime` spawns from) not already attached,
/// deduped. The union surfaces attach-only names (no config entry)
/// alongside attaches shadowing a configured server. False
/// candidates are harmless: the per-name lookup returns `None`.
fn attached_mcp_candidate_servers(directory: &str) -> Vec<String> {
    if directory.is_empty() {
        return Vec::new();
    }
    let mut names = crate::pty_ws::client_mcp_attaches(directory);
    let mut seen: HashSet<String> = names.iter().cloned().collect();
    let cfg = crate::config::base_config_for(directory);
    if let Some(mcp) = cfg.get("mcp").and_then(Value::as_object) {
        let map = mcp.get("servers").and_then(Value::as_object).unwrap_or(mcp);
        let mut config_names: Vec<String> = map.keys().cloned().collect();
        config_names.sort();
        config_names.dedup();
        for name in config_names {
            if seen.insert(name.clone()) {
                names.push(name);
            }
        }
    }
    names
}

/// Build `(route, def)` from a raw MCP tool definition (attached or local):
/// non-empty name and object `inputSchema` required, mapped name follows
/// [`attached_mcp_mapped_name`], description defaults empty, and the schema
/// `type` defaults to `"object"` (upstream client tools list mapping).
fn mcp_tool_from_raw(server: &str, tool: &Value, source: McpToolSource) -> Option<(McpToolRoute, ToolDef)> {
    let raw_name = tool.get("name").and_then(Value::as_str).filter(|name| !name.is_empty())?;
    let schema = tool.get("inputSchema").filter(|schema| schema.is_object())?;
    let mapped_name = attached_mcp_mapped_name(server, raw_name);
    let mut parameters = schema.clone();
    if let Some(object) = parameters.as_object_mut() {
        object
            .entry("type".to_string())
            .or_insert_with(|| Value::String("object".to_string()));
    }
    Some((
        McpToolRoute {
            mapped_name: mapped_name.clone(),
            server: server.to_string(),
            tool: raw_name.to_string(),
            source,
        },
        ToolDef {
            name: mapped_name,
            description: tool.get("description").and_then(Value::as_str).unwrap_or("").to_string(),
            parameters,
        },
    ))
}

/// Whole-action `tool.use` deny probe for an MCP tool's mapped permission
/// action (upstream `isActionDenied`). Shared by configured local and
/// attached MCP defs.
fn mcp_tool_action_denied(directory: &str, mapped_name: &str) -> bool {
    let probe = tools::ToolPermissionRequest {
        action: tools::tool_permission_action(mapped_name).to_string(),
        resources: vec!["*".to_string()],
        save: Vec::new(),
    };
    matches!(tools::decide_tool_policy(directory, &probe), tools::ToolPolicyDecision::Deny { .. })
}

/// Configured local stdio MCP tool defs for `directory`, sourced from the
/// runtime's cached (lazily refreshed) `tools/list` catalogs. Malformed
/// entries and mapped-name duplicates are dropped; schema/description/mapping
/// rules match attached client MCP tools and `tool.use` deny hides tools.
fn configured_mcp_tool_defs(directory: &str) -> Vec<(McpToolRoute, ToolDef)> {
    let mut out: Vec<(McpToolRoute, ToolDef)> = Vec::new();
    let mut seen: HashSet<String> = HashSet::new();
    for (server, tools) in crate::mcp_runtime::local_mcp_tools(directory) {
        for tool in tools {
            let Some((route, def)) = mcp_tool_from_raw(&server, &tool, McpToolSource::Local) else {
                continue;
            };
            if !seen.insert(route.mapped_name.clone()) {
                continue;
            }
            if mcp_tool_action_denied(directory, &route.mapped_name) {
                continue;
            }
            out.push((route, def));
        }
    }
    out.sort_by(|a, b| a.0.mapped_name.cmp(&b.0.mapped_name).then_with(|| a.0.server.cmp(&b.0.server)));
    out
}

/// Attached client-MCP tool defs for `directory` as
/// `(routing, model-visible def)` pairs, sorted by mapped name. Raw
/// defs come from `client_mcp_attach_tools` (already filtered to
/// objects with a non-empty `name` and object `inputSchema` at cache
/// time); malformed survivors and mapped-name duplicates are dropped,
/// and whole-action `tool.use` denies hide the def like
/// `visible_tool_defs` does for built-ins.
fn attached_mcp_tool_defs(directory: &str) -> Vec<(McpToolRoute, ToolDef)> {
    let mut out: Vec<(McpToolRoute, ToolDef)> = Vec::new();
    let mut seen: HashSet<String> = HashSet::new();
    for server in attached_mcp_candidate_servers(directory) {
        let Some(tools) = crate::pty_ws::client_mcp_attach_tools(directory, &server) else {
            continue;
        };
        for tool in tools {
            let Some((route, def)) = mcp_tool_from_raw(&server, &tool, McpToolSource::Attached) else {
                continue;
            };
            if !seen.insert(route.mapped_name.clone()) {
                continue;
            }
            if mcp_tool_action_denied(directory, &route.mapped_name) {
                continue;
            }
            out.push((route, def));
        }
    }
    out.sort_by(|a, b| a.0.mapped_name.cmp(&b.0.mapped_name).then_with(|| a.0.server.cmp(&b.0.server)));
    out
}

/// Combine configured local MCP routes with attached client-MCP routes:
/// attached tools shadow a local tool of the same mapped name (upstream
/// attached precedence, `Mcp.tools()` `index.ts:1394-1398`), both already
/// deduped internally. Sorted by mapped name then server.
fn combine_mcp_tool_routes(local: Vec<(McpToolRoute, ToolDef)>, attached: Vec<(McpToolRoute, ToolDef)>) -> Vec<(McpToolRoute, ToolDef)> {
    let attached_names: HashSet<String> = attached.iter().map(|(route, _)| route.mapped_name.clone()).collect();
    let mut combined: Vec<(McpToolRoute, ToolDef)> = local
        .into_iter()
        .filter(|(route, _)| !attached_names.contains(&route.mapped_name))
        .collect();
    combined.extend(attached);
    combined.sort_by(|a, b| a.0.mapped_name.cmp(&b.0.mapped_name).then_with(|| a.0.server.cmp(&b.0.server)));
    combined
}

/// All MCP tool routes offered this step for `directory` (configured local
/// plus attached, attached precedence).
fn mcp_tool_routes_for_step(directory: &str) -> Vec<(McpToolRoute, ToolDef)> {
    let local = configured_mcp_tool_defs(directory);
    let attached = attached_mcp_tool_defs(directory);
    combine_mcp_tool_routes(local, attached)
}

const MCP_READ_RESOURCE_TOOL: &str = "read_mcp_resource";
const MCP_LIST_RESOURCES_TOOL: &str = "list_mcp_resources";
const MCP_LIST_PROMPTS_TOOL: &str = "list_mcp_prompts";
const MCP_GET_PROMPT_TOOL: &str = "get_mcp_prompt";

fn is_mcp_content_tool(name: &str) -> bool {
    matches!(
        name,
        MCP_READ_RESOURCE_TOOL | MCP_LIST_RESOURCES_TOOL | MCP_LIST_PROMPTS_TOOL | MCP_GET_PROMPT_TOOL
    )
}

/// Built-in model tools exposing connected MCP resources/prompts. Only
/// advertised when a connected server negotiates the corresponding
/// capability, and filtered by `tool.use` policy like other tools.
fn mcp_content_tool_defs(directory: &str) -> Vec<ToolDef> {
    let capabilities = crate::mcp_runtime::local_mcp_capabilities(directory);
    let has_resources = capabilities.iter().any(|(_, caps)| caps.resources);
    let has_prompts = capabilities.iter().any(|(_, caps)| caps.prompts);
    let mut defs = Vec::new();
    if has_resources {
        defs.push(ToolDef {
            name: MCP_READ_RESOURCE_TOOL.to_string(),
            description: "Read a resource (text or blob content) from a connected MCP server.".to_string(),
            parameters: serde_json::json!({
                "type": "object",
                "properties": {
                    "server": {"type": "string", "description": "MCP server name; omit to resolve by URI."},
                    "uri": {"type": "string"}
                },
                "required": ["uri"]
            }),
        });
        defs.push(ToolDef {
            name: MCP_LIST_RESOURCES_TOOL.to_string(),
            description: "List resources and resource templates from connected MCP servers.".to_string(),
            parameters: serde_json::json!({
                "type": "object",
                "properties": {"server": {"type": "string"}}
            }),
        });
    }
    if has_prompts {
        defs.push(ToolDef {
            name: MCP_GET_PROMPT_TOOL.to_string(),
            description: "Fetch a prompt template from a connected MCP server with optional string arguments.".to_string(),
            parameters: serde_json::json!({
                "type": "object",
                "properties": {
                    "server": {"type": "string"},
                    "name": {"type": "string"},
                    "arguments": {"type": "object", "additionalProperties": {"type": "string"}}
                },
                "required": ["server", "name"]
            }),
        });
        defs.push(ToolDef {
            name: MCP_LIST_PROMPTS_TOOL.to_string(),
            description: "List prompts from connected MCP servers.".to_string(),
            parameters: serde_json::json!({
                "type": "object",
                "properties": {"server": {"type": "string"}}
            }),
        });
    }
    defs.retain(|def| !mcp_tool_action_denied(directory, &def.name));
    defs
}

fn mcp_content_tool_blocking(directory: &str, name: &str, args: &Value) -> Result<String, String> {
    let server_arg = args
        .get("server")
        .or_else(|| args.get("serverName"))
        .and_then(Value::as_str)
        .filter(|server| !server.is_empty());
    match name {
        MCP_READ_RESOURCE_TOOL => {
            let uri = args
                .get("uri")
                .and_then(Value::as_str)
                .filter(|uri| !uri.trim().is_empty())
                .ok_or_else(|| "read_mcp_resource requires a uri".to_string())?;
            let server = if let Some(server) = server_arg {
                server.to_string()
            } else {
                let catalog = crate::mcp_runtime::local_mcp_resource_catalog(directory);
                catalog
                    .pointer("/resources")
                    .and_then(Value::as_array)
                    .and_then(|resources| {
                        resources.iter().find_map(|resource| {
                            (resource.get("uri").and_then(Value::as_str) == Some(uri))
                                .then(|| resource.get("server").and_then(Value::as_str).map(str::to_string))
                                .flatten()
                        })
                    })
                    .or_else(|| {
                        let mut servers: Vec<String> = crate::mcp_runtime::local_mcp_capabilities(directory)
                            .into_iter()
                            .filter(|(_, caps)| caps.resources)
                            .map(|(server, _)| server)
                            .collect();
                        if servers.len() == 1 { servers.pop() } else { None }
                    })
                    .ok_or_else(|| format!("No connected MCP server exposes resource {uri}"))?
            };
            let content = crate::mcp_runtime::read_resource_blocking(directory, &server, uri)?;
            let text = crate::mcp_runtime::resource_content_text(&content);
            if text.is_empty() { Ok(content.to_string()) } else { Ok(text) }
        }
        MCP_LIST_RESOURCES_TOOL => {
            let catalog = crate::mcp_runtime::local_mcp_resource_catalog_for(directory, server_arg);
            Ok(catalog.to_string())
        }
        MCP_LIST_PROMPTS_TOOL => {
            let catalog = crate::mcp_runtime::local_mcp_prompt_catalog_for(directory, server_arg);
            Ok(catalog.to_string())
        }
        MCP_GET_PROMPT_TOOL => {
            let server = server_arg.ok_or_else(|| "get_mcp_prompt requires a server".to_string())?;
            let prompt = args
                .get("name")
                .or_else(|| args.get("prompt"))
                .and_then(Value::as_str)
                .filter(|name| !name.is_empty())
                .ok_or_else(|| "get_mcp_prompt requires a name".to_string())?;
            let arguments = args.get("arguments").cloned().unwrap_or(Value::Null);
            let result = crate::mcp_runtime::get_prompt_blocking(directory, server, prompt, &arguments)?;
            let text = crate::mcp_runtime::prompt_result_text(&result);
            if text.is_empty() { Ok(result.to_string()) } else { Ok(text) }
        }
        _ => Err(format!("unknown MCP content tool {name}")),
    }
}

async fn execute_mcp_content_tool(directory: &str, name: &str, args: &Value) -> Result<String, String> {
    let directory = directory.to_string();
    let name = name.to_string();
    let args = args.clone();
    tokio::task::spawn_blocking(move || mcp_content_tool_blocking(&directory, &name, &args))
        .await
        .map_err(|error| format!("MCP content tool task failed: {error}"))?
}

/// Merge MCP defs (local + attached) over the base catalog: any base def
/// whose name an MCP tool claims is dropped (MCP shadows same-named
/// built-ins; attached MCP shadows configured local of the same mapped
/// name via [`combine_mcp_tool_routes`]).
fn merge_attached_mcp_tool_defs(base: Vec<ToolDef>, mcp_tools: &[(McpToolRoute, ToolDef)]) -> Vec<ToolDef> {
    if mcp_tools.is_empty() {
        return base;
    }
    let shadowed: HashSet<&str> = mcp_tools.iter().map(|(route, _)| route.mapped_name.as_str()).collect();
    let mut out: Vec<ToolDef> = base.into_iter().filter(|def| !shadowed.contains(def.name.as_str())).collect();
    out.extend(mcp_tools.iter().map(|(_, def)| def.clone()));
    out
}

/// Map a raw relayed `tools/call` result to `(is_error, text)`,
/// following upstream `toCallToolResult` (`client.ts:1175-1196`) text
/// projection: `text` parts contribute their text, `resource_link` its
/// uri, and a `resource` part its inline text (or uri). Media parts
/// map to media content upstream; the session tool part here is
/// text-only, so they contribute no text. When no text survives, an
/// error result falls back to upstream McpTool's
/// `"MCP tool returned an error"` (tool/mcp.ts:126-133) and a success
/// falls back to its `structuredContent` serialized (the output the
/// model would otherwise receive as the tool result).
fn attached_mcp_call_result(raw: &Value) -> (bool, String) {
    let is_error = raw.get("isError").and_then(Value::as_bool).unwrap_or(false);
    let mut texts: Vec<String> = Vec::new();
    if let Some(content) = raw.get("content").and_then(Value::as_array) {
        for part in content {
            match part.get("type").and_then(Value::as_str) {
                Some("text") => {
                    if let Some(text) = part.get("text").and_then(Value::as_str) {
                        texts.push(text.to_string());
                    }
                }
                Some("resource_link") => {
                    if let Some(uri) = part.get("uri").and_then(Value::as_str) {
                        texts.push(uri.to_string());
                    }
                }
                Some("resource") => {
                    let resource = part.get("resource");
                    if let Some(text) = resource.and_then(|r| r.get("text")).and_then(Value::as_str) {
                        texts.push(text.to_string());
                    } else if let Some(uri) = resource.and_then(|r| r.get("uri")).and_then(Value::as_str) {
                        texts.push(uri.to_string());
                    }
                }
                _ => {}
            }
        }
    }
    let text = texts.join("\n");
    if !text.is_empty() {
        return (is_error, text);
    }
    if is_error {
        return (true, "MCP tool returned an error".to_string());
    }
    match raw.get("structuredContent").filter(|value| !value.is_null()) {
        Some(structured) => (false, structured.to_string()),
        None => (false, String::new()),
    }
}

/// Upstream synthetic prompt for a response cut by the output token limit.
const LENGTH_CONTINUATION: &str = "Your last response hit the output token limit (stop reason: length). Do not apologize, recap, or repeat yourself. Break the remaining work into smaller pieces.";

/// Call-side continuation text persisted on a tool part cut off by `length`.
const LENGTH_TOOL_CONTINUATION: &str = "The tool call was not executed because the output token limit (stop reason: length) was reached before you could complete the arguments. Break large payloads into smaller tool calls and reissue the call with complete arguments.";

struct AccumulatedToolCall {
    id: String,
    name: String,
    args: String,
}

struct ParsedToolCall {
    id: String,
    name: String,
    input: Value,
    parse_error: Option<String>,
}

/// Merge one indexed OpenAI tool-call delta into the accumulator. IDs and
/// names may be repeated by providers; a later cumulative value wins, and a
/// genuine fragment is appended so split names still assemble.
fn merge_tool_call_delta(
    calls: &mut HashMap<usize, (String, String, String)>,
    index: usize,
    id: Option<String>,
    name: Option<String>,
    args_delta: &str,
) {
    let entry = calls.entry(index).or_insert_with(|| (String::new(), String::new(), String::new()));
    if let Some(id) = id.filter(|value| !value.is_empty()) {
        if entry.0.is_empty() || id.starts_with(&entry.0) {
            entry.0 = id;
        } else if !entry.0.ends_with(&id) {
            entry.0.push_str(&id);
        }
    }
    if let Some(name) = name.filter(|value| !value.is_empty()) {
        if entry.1.is_empty() || name.starts_with(&entry.1) {
            entry.1 = name;
        } else if !entry.1.ends_with(&name) {
            entry.1.push_str(&name);
        }
    }
    entry.2.push_str(args_delta);
}

fn ordered_tool_calls(calls: &mut HashMap<usize, (String, String, String)>) -> Vec<AccumulatedToolCall> {
    let mut ordered: Vec<_> = std::mem::take(calls).into_iter().collect();
    ordered.sort_by_key(|(index, _)| *index);
    ordered
        .into_iter()
        .map(|(_, (id, name, args))| AccumulatedToolCall {
            id: if id.is_empty() { gen_id("call") } else { id },
            name,
            args,
        })
        .collect()
}

/// Upstream `FinishReason`: provider spellings collapse to the canonical
/// `stop` / `length` / `tool-calls` / `content-filter` / `error` / `unknown`.
fn canonical_finish_reason(raw: Option<&str>, has_tool_calls: bool) -> String {
    let canonical = match raw.map(str::to_ascii_lowercase).as_deref() {
        Some("stop" | "end") => {
            if has_tool_calls {
                "tool-calls"
            } else {
                "stop"
            }
        }
        Some("length" | "max_tokens" | "model_context_window_exceeded") => "length",
        Some("tool_calls" | "tool-calls" | "function_call") => "tool-calls",
        Some("content_filter" | "content-filter" | "sensitive") => "content-filter",
        Some("error" | "network_error") => "error",
        Some(_) => "unknown",
        None => {
            if has_tool_calls {
                "tool-calls"
            } else {
                "stop"
            }
        }
    };
    canonical.to_string()
}

/// Normalize a provider usage payload to upstream `TokenUsage.Info`.
///
/// OpenAI chat reports inclusive `prompt_tokens` / `completion_tokens` with
/// cached-input and reasoning subsets; Anthropic reports non-cached
/// `input_tokens` plus explicit cache fields. Both end up as non-cached
/// input, visible output, reasoning, and cache read/write counts.
fn token_usage_from_provider(usage: &Value) -> Value {
    let zero = || serde_json::json!(0);
    if !usage.is_object() {
        return serde_json::json!({
            "input": zero(), "output": zero(), "reasoning": zero(),
            "cache": {"read": zero(), "write": zero()}
        });
    }
    let uint = |value: &Value| -> Option<u64> {
        value
            .as_u64()
            .or_else(|| value.as_i64().and_then(|n| u64::try_from(n).ok()))
            .or_else(|| value.as_f64().filter(|n| n.is_finite() && *n >= 0.0).map(|n| n as u64))
    };
    let field = |keys: &[&str]| -> Option<u64> { keys.iter().find_map(|key| usage.get(*key).and_then(uint)) };
    let nested = |path: &[&str]| -> Option<u64> {
        let mut value = usage;
        for key in path {
            value = value.get(*key)?;
        }
        uint(value)
    };
    if usage.get("cache").is_some_and(Value::is_object) {
        return serde_json::json!({
            "input": field(&["input"]).unwrap_or(0),
            "output": field(&["output"]).unwrap_or(0),
            "reasoning": field(&["reasoning"]).unwrap_or(0),
            "cache": {
                "read": usage.pointer("/cache/read").and_then(uint).unwrap_or(0),
                "write": usage.pointer("/cache/write").and_then(uint).unwrap_or(0),
            }
        });
    }
    let prompt = field(&["prompt_tokens", "input_tokens", "inputTokens"]);
    let completion = field(&["completion_tokens", "output_tokens", "outputTokens"]);
    let cache_read = nested(&["prompt_tokens_details", "cached_tokens"])
        .or_else(|| nested(&["input_tokens_details", "cached_tokens"]))
        .or_else(|| {
            field(&[
                "prompt_cache_hit_tokens",
                "cached_tokens",
                "cache_read_input_tokens",
                "cacheReadInputTokens",
            ])
        })
        .unwrap_or(0);
    let cache_write = nested(&["prompt_tokens_details", "cache_write_tokens"])
        .or_else(|| {
            field(&[
                "cache_created_input_tokens",
                "cache_creation_input_tokens",
                "cache_write_input_tokens",
                "cacheWriteInputTokens",
            ])
        })
        .unwrap_or(0);
    let reasoning = nested(&["completion_tokens_details", "reasoning_tokens"])
        .or_else(|| nested(&["output_tokens_details", "thinking_tokens"]))
        .or_else(|| field(&["reasoning_tokens", "reasoningTokens", "thinking_tokens"]))
        .unwrap_or(0);
    let explicit_non_cached = field(&["nonCachedInputTokens", "non_cached_input_tokens"]);
    let inclusive_prompt =
        usage.get("prompt_tokens").is_some() || usage.get("promptTokens").is_some() || usage.get("inputTokens").is_some();
    let input = explicit_non_cached.unwrap_or_else(|| {
        let prompt = prompt.unwrap_or(0);
        if inclusive_prompt {
            prompt.saturating_sub(cache_read).saturating_sub(cache_write)
        } else {
            // Anthropic-style `input_tokens` is already the non-cached count.
            prompt
        }
    });
    let total = field(&["total_tokens", "totalTokens"]);
    let output = match (completion, total) {
        (Some(completion), Some(total))
            if reasoning > 0 && total == prompt.unwrap_or(0).saturating_add(completion).saturating_add(reasoning) =>
        {
            // Reasoning is counted beside `completion_tokens`; visible output is unchanged.
            completion
        }
        (Some(completion), _) => completion.saturating_sub(reasoning),
        (None, _) => 0,
    };
    serde_json::json!({
        "input": input,
        "output": output,
        "reasoning": reasoning,
        "cache": {"read": cache_read, "write": cache_write},
    })
}

fn assistant_content(block_order: &[&str], reasoning: &str, text: &str, mut tool_parts: Vec<Value>) -> Vec<Value> {
    let mut content = Vec::new();
    let mut reasoning_part = (!reasoning.is_empty()).then(|| serde_json::json!({"type": "reasoning", "text": reasoning}));
    let mut text_part = (!text.is_empty()).then(|| serde_json::json!({"type": "text", "text": text}));
    for block in block_order {
        match *block {
            "reasoning" => content.extend(reasoning_part.take()),
            "text" => content.extend(text_part.take()),
            "tool" => content.append(&mut tool_parts),
            _ => {}
        }
    }
    // Deltas always register their block; these guards only cover malformed
    // streams whose first event was dropped by a provider adapter.
    content.extend(reasoning_part);
    content.extend(text_part);
    content.append(&mut tool_parts);
    content
}

#[allow(clippy::too_many_arguments)]
fn assistant_message(
    id: &str,
    session_id: &str,
    agent: &str,
    provider_id: &str,
    model_id: &str,
    finish: &str,
    raw_finish: Option<&str>,
    content: Vec<Value>,
    usage: &Value,
    created: i64,
    first_token: Option<i64>,
    streamed_completed: Option<(i64, i64)>,
    error: Option<Value>,
) -> Value {
    let mut time = serde_json::json!({"created": created});
    if let Some(first_token) = first_token {
        time["firstToken"] = serde_json::json!(first_token);
    }
    if let Some((streamed, completed)) = streamed_completed {
        time["streamed"] = serde_json::json!(streamed);
        time["completed"] = serde_json::json!(completed);
    }
    let mut message = serde_json::json!({
        "id": id, "sessionID": session_id, "role": "assistant",
        "type": "assistant",
        "finish": finish,
        "agent": agent, "model": {"id": model_id, "providerID": provider_id},
        "content": content, "cost": 0,
        "tokens": token_usage_from_provider(usage),
        "time": time,
    });
    if let Some(raw) = raw_finish {
        message["rawFinish"] = serde_json::json!(raw);
    }
    if let Some(error) = error {
        message["error"] = error;
    }
    message
}

fn completed_tool_part(id: &str, name: &str, input: Value, result: &str, created: i64, completed: i64) -> Value {
    serde_json::json!({
        "type": "tool",
        "id": id,
        "name": name,
        "state": {
            "status": "completed",
            "input": input,
            "content": [{"type": "text", "text": result}],
        },
        "time": {"created": created, "ran": completed, "completed": completed},
    })
}

#[allow(clippy::too_many_arguments)]
fn tool_error_part(id: &str, name: &str, input: Value, error_type: &str, message: &str, created: i64, completed: i64, ran: bool) -> Value {
    let input = if input.is_object() { input } else { serde_json::json!({}) };
    let mut time = serde_json::json!({"created": created, "completed": completed});
    if ran {
        time["ran"] = serde_json::json!(completed);
    }
    serde_json::json!({
        "type": "tool",
        "id": id,
        "name": name,
        "state": {
            "status": "error",
            "input": input,
            "error": {"type": error_type, "message": message},
        },
        "time": time,
    })
}

/// Direction baked into a message cursor token.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum CursorDirection {
    Previous,
    Next,
}

impl CursorDirection {
    fn as_str(self) -> &'static str {
        match self {
            CursorDirection::Previous => "previous",
            CursorDirection::Next => "next",
        }
    }
}

struct MessageCursor {
    id: String,
    order: MessageOrder,
    direction: CursorDirection,
}

/// Upstream token: `base64url(JSON {"id":..,"order":..,"direction":..})`
/// with no padding (Node `Buffer.toString("base64url")` in
/// `packages/server/src/handlers/message.ts`). Opaque to clients, but
/// byte-identical tokens keep both implementations interchangeable.
fn encode_message_cursor(id: &str, order: MessageOrder, direction: CursorDirection) -> String {
    let payload = format!(
        "{{\"id\":{},\"order\":{},\"direction\":{}}}",
        serde_json::json!(id),
        serde_json::json!(order.as_str()),
        serde_json::json!(direction.as_str())
    );
    base64url_encode(payload.as_bytes())
}

fn invalid_cursor() -> MessageListError {
    MessageListError::InvalidCursor("Invalid cursor".to_string())
}

fn decode_message_cursor(input: &str) -> Result<MessageCursor, MessageListError> {
    let bytes = base64url_decode(input.trim()).ok_or_else(invalid_cursor)?;
    let text = String::from_utf8(bytes).map_err(|_| invalid_cursor())?;
    let v: Value = serde_json::from_str(&text).map_err(|_| invalid_cursor())?;
    // Upstream validates `id` as SessionMessage.ID: must start with `msg_`.
    let id = v
        .get("id")
        .and_then(|x| x.as_str())
        .filter(|s| s.starts_with("msg_"))
        .ok_or_else(invalid_cursor)?
        .to_string();
    let order = match v.get("order").and_then(|x| x.as_str()) {
        Some("asc") => MessageOrder::Asc,
        Some("desc") => MessageOrder::Desc,
        _ => return Err(invalid_cursor()),
    };
    let direction = match v.get("direction").and_then(|x| x.as_str()) {
        Some("previous") => CursorDirection::Previous,
        Some("next") => CursorDirection::Next,
        _ => return Err(invalid_cursor()),
    };
    Ok(MessageCursor { id, order, direction })
}

const BASE64URL_ALPHABET: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789-_";

fn base64url_encode(data: &[u8]) -> String {
    let mut out = String::with_capacity(data.len().div_ceil(3) * 4);
    for chunk in data.chunks(3) {
        let n = u32::from_be_bytes([0, chunk[0], chunk.get(1).copied().unwrap_or(0), chunk.get(2).copied().unwrap_or(0)]);
        out.push(BASE64URL_ALPHABET[(n >> 18) as usize & 63] as char);
        out.push(BASE64URL_ALPHABET[(n >> 12) as usize & 63] as char);
        if chunk.len() > 1 {
            out.push(BASE64URL_ALPHABET[(n >> 6) as usize & 63] as char);
        }
        if chunk.len() > 2 {
            out.push(BASE64URL_ALPHABET[n as usize & 63] as char);
        }
    }
    out
}

/// Strict-ish base64url decode: optional trailing `=` padding is accepted,
/// any other non-alphabet byte (or a lone trailing char) is rejected.
fn base64url_decode(input: &str) -> Option<Vec<u8>> {
    let trimmed = input.trim_end_matches('=');
    if trimmed.is_empty() || trimmed.len() % 4 == 1 {
        return None;
    }
    let mut vals: Vec<u32> = Vec::with_capacity(trimmed.len());
    for &b in trimmed.as_bytes() {
        let v = match b {
            b'A'..=b'Z' => u32::from(b - b'A'),
            b'a'..=b'z' => u32::from(b - b'a' + 26),
            b'0'..=b'9' => u32::from(b - b'0' + 52),
            b'-' => 62,
            b'_' => 63,
            _ => return None,
        };
        vals.push(v);
    }
    let mut out: Vec<u8> = Vec::with_capacity(vals.len() * 3 / 4);
    for chunk in vals.chunks(4) {
        let mut n: u32 = 0;
        for &v in chunk {
            n = (n << 6) | v;
        }
        n <<= 6 * (4 - chunk.len());
        out.push((n >> 16) as u8);
        if chunk.len() > 2 {
            out.push((n >> 8) as u8);
        }
        if chunk.len() > 3 {
            out.push(n as u8);
        }
    }
    Some(out)
}

/// Standard base64 decode for attachment payloads: both the `+/`
/// and urlsafe `-_` alphabets are accepted, whitespace is ignored,
/// and `=` padding is optional (count is not validated beyond
/// requiring padding, when present, to trail the payload). Empty
/// input decodes to empty bytes; a lone trailing char
/// (`len % 4 == 1`), padding followed by payload, or any
/// non-alphabet byte is rejected (`None`).
pub(crate) fn base64_decode(input: &str) -> Option<Vec<u8>> {
    let mut vals: Vec<u32> = Vec::with_capacity(input.len());
    let mut seen_pad = false;
    for &b in input.as_bytes() {
        match b {
            b'=' => seen_pad = true,
            b if b.is_ascii_whitespace() => {}
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'+' | b'/' | b'-' | b'_' if !seen_pad => {
                let v = match b {
                    b'A'..=b'Z' => u32::from(b - b'A'),
                    b'a'..=b'z' => u32::from(b - b'a' + 26),
                    b'0'..=b'9' => u32::from(b - b'0' + 52),
                    b'+' | b'-' => 62,
                    b'/' | b'_' => 63,
                    _ => unreachable!("guarded by the match arm"),
                };
                vals.push(v);
            }
            _ => return None,
        }
    }
    if vals.len() % 4 == 1 {
        return None;
    }
    let mut out: Vec<u8> = Vec::with_capacity(vals.len() * 3 / 4);
    for chunk in vals.chunks(4) {
        let mut n: u32 = 0;
        for &v in chunk {
            n = (n << 6) | v;
        }
        n <<= 6 * (4 - chunk.len());
        out.push((n >> 16) as u8);
        if chunk.len() > 2 {
            out.push((n >> 8) as u8);
        }
        if chunk.len() > 3 {
            out.push(n as u8);
        }
    }
    Some(out)
}

/// A session's location directory: `location.directory`, falling back to
/// the legacy top-level `directory` field.
fn session_location_directory(info: &Value) -> Option<String> {
    info.pointer("/location/directory")
        .and_then(|v| v.as_str())
        .map(|s| s.to_string())
        .or_else(|| info.get("directory").and_then(|v| v.as_str()).map(|s| s.to_string()))
}

/// Resolve a move destination like upstream `FileAccess.resolvePath`
/// (`core/src/file-access.ts`): trim, expand a leading `~` or `~/` to
/// `home`, join relative paths onto `base`, then lexically normalize to an
/// absolute path (Node `path.resolve` semantics; symlinks untouched).
fn resolve_move_destination(base: &str, raw: &str, home: &str) -> PathBuf {
    let trimmed = raw.trim();
    let expanded: PathBuf = if trimmed == "~" {
        PathBuf::from(home)
    } else if let Some(rest) = trimmed.strip_prefix("~/") {
        PathBuf::from(home).join(rest)
    } else {
        PathBuf::from(trimmed)
    };
    let joined = if expanded.is_absolute() {
        expanded
    } else {
        PathBuf::from(base).join(expanded)
    };
    normalize_absolute_path(joined)
}

/// Lexical absolute normalization: `.` dropped, `..` pops one component
/// (never above the root), relative paths anchored at the CWD.
fn normalize_absolute_path(path: PathBuf) -> PathBuf {
    use std::path::Component;
    let absolute = if path.is_absolute() {
        path
    } else {
        match std::env::current_dir() {
            Ok(cwd) => cwd.join(path),
            Err(_) => path,
        }
    };
    let mut out = PathBuf::new();
    for component in absolute.components() {
        match component {
            Component::RootDir => out.push("/"),
            Component::CurDir => {}
            Component::ParentDir => {
                out.pop();
            }
            Component::Normal(part) => out.push(part),
            Component::Prefix(prefix) => out.push(prefix.as_os_str()),
        }
    }
    if out.as_os_str().is_empty() {
        out.push("/");
    }
    out
}

fn touch_updated(info: &mut Value) {
    if !info.is_object() {
        return;
    }
    let now = now_ms();
    match info.get_mut("time") {
        Some(t) if t.is_object() => {
            t["updated"] = serde_json::json!(now);
        }
        Some(t) => *t = serde_json::json!({"created": now, "updated": now}),
        None => info["time"] = serde_json::json!({"created": now, "updated": now}),
    }
}

/// Text of a stored message: joined `content[].text`, else V2 top-level `text`.
fn content_text(m: &Value) -> String {
    if let Some(parts) = m.get("content").and_then(|v| v.as_array()) {
        let joined = parts
            .iter()
            .filter_map(|p| p.get("text").and_then(|t| t.as_str()))
            .collect::<Vec<_>>()
            .join("\n");
        if !joined.is_empty() {
            return joined;
        }
    }
    m.pointer("/content/0/text")
        .and_then(|v| v.as_str())
        .or_else(|| m.get("text").and_then(|v| v.as_str()))
        .unwrap_or("")
        .to_string()
}

/// A stored message's role: `role` when present, else V2 `type`
/// (mirrors the interop in `to_chat`).
fn message_role(m: &Value) -> String {
    m.get("role")
        .and_then(|v| v.as_str())
        .or_else(|| m.get("type").and_then(|v| v.as_str()))
        .unwrap_or("")
        .to_string()
}

/// Whether a message is a completed compaction marker (an upstream
/// `running` compaction would have been dropped by import, and a
/// `failed` one summarizes nothing, so neither starts an epoch).
fn is_completed_compaction(m: &Value) -> bool {
    m.get("type").and_then(|v| v.as_str()) == Some("compaction") && m.get("status").and_then(|v| v.as_str()) == Some("completed")
}

/// `SessionContextUsage.BucketID` for a message: compactions get
/// their own bucket, system messages `baseline`, everything else
/// (user/assistant/tool/synthetic/shell/skill/idle) `chat`.
fn usage_bucket(m: &Value) -> &'static str {
    match m
        .get("type")
        .and_then(|v| v.as_str())
        .or_else(|| m.get("role").and_then(|v| v.as_str()))
    {
        Some("compaction") => "compaction",
        Some("system") => "baseline",
        _ => "chat",
    }
}

/// Rough token estimate used by [`Engine::context_usage`]:
/// `ceil(chars / 4)`, the usual ~4-chars-per-token heuristic.
/// Documented as an estimate everywhere it is surfaced
/// (`prompt.source: "estimated"`).
fn estimate_tokens(chars: u64) -> u64 {
    chars.div_ceil(4)
}

/// Char count behind [`estimate_tokens`] for one stored message:
/// its text parts, a compaction's `summary`, and each tool part's
/// serialized `input` length.
fn message_char_estimate(m: &Value) -> u64 {
    let mut chars = content_text(m).chars().count() as u64;
    if m.get("type").and_then(|v| v.as_str()) == Some("compaction") {
        chars += m
            .get("summary")
            .and_then(|v| v.as_str())
            .map(|s| s.chars().count() as u64)
            .unwrap_or(0);
    }
    if let Some(parts) = m.get("content").and_then(|v| v.as_array()) {
        for part in parts {
            if let Some(input) = part.pointer("/state/input").or_else(|| part.get("input")) {
                chars += input.to_string().len() as u64;
            }
        }
    }
    chars
}

/// A stored assistant `tokens` count (`input`/`output`/`reasoning`/
/// `cache.read`/`cache.write`); 0 when absent or not a non-negative
/// integer (imported transcripts may carry none).
fn token_field(m: &Value, key: &str) -> u64 {
    let tokens = m.get("tokens");
    let value = if let Some(rest) = key.strip_prefix("cache.") {
        tokens.and_then(|t| t.get("cache")).and_then(|c| c.get(rest))
    } else {
        tokens.and_then(|t| t.get(key))
    };
    value
        .and_then(|v| v.as_u64().or_else(|| v.as_i64().filter(|n| *n >= 0).map(|n| n as u64)))
        .unwrap_or(0)
}

/// `AGENTS.md` contents from filesystem root down to `directory`, joined,
/// plus `<available_references>` guidance when configured references carry
/// descriptions (upstream `ReferenceInstructions` initial generation).
fn system_prompt(directory: &str) -> String {
    let mut chain: Vec<PathBuf> = Vec::new();
    let mut cur = PathBuf::from(directory);
    loop {
        chain.push(cur.clone());
        if !cur.pop() {
            break;
        }
    }
    chain.reverse();
    let mut parts: Vec<String> = Vec::new();
    for dir in &chain {
        if let Ok(text) = std::fs::read_to_string(dir.join("AGENTS.md")) {
            let text = text.trim();
            if !text.is_empty() {
                parts.push(text.to_string());
            }
        }
    }
    if let Some(guidance) = crate::reference::guidance(directory) {
        parts.push(guidance);
    }
    parts.join("\n\n")
}

/// Outcome of a prompt-loop permission ask (`Permission.assert` in
/// upstream): the client replied allow (`once`/`always`), replied
/// reject (with optional feedback), the Rust timeout elapsed, or the
/// session was interrupted while waiting.
enum PermissionWaitOutcome {
    Allowed,
    Rejected(Option<String>),
    TimedOut,
    Interrupted,
}

/// `OPENCODE_RUST_PERMISSION_TIMEOUT_MS`: optional Rust-only cap on how
/// long a prompt-loop permission ask blocks. Upstream
/// (`packages/core/src/permission.ts`) has NO permission timeout —
/// `assert` awaits the reply deferred indefinitely, settled only by a
/// reply, service close, or interruption of the awaiting fiber — so
/// unset/invalid/`0` means no timeout (upstream behavior). A positive
/// value makes a no-reply ask settle as the unattended denial.
fn permission_timeout_from_env() -> Option<Duration> {
    std::env::var("OPENCODE_RUST_PERMISSION_TIMEOUT_MS")
        .ok()
        .and_then(|v| v.trim().parse::<u64>().ok())
        .filter(|ms| *ms > 0)
        .map(Duration::from_millis)
}

/// Block until a permission reply arrives on `rx`, the session is
/// interrupted (set in `cancelled`), or the optional timeout elapses.
/// Polls at 25ms so interrupt/timeout are observed promptly even though
/// the reply itself arrives via the watch channel.
async fn wait_permission_reply(
    cancelled: &Mutex<HashSet<String>>,
    session_id: &str,
    rx: &mut tokio::sync::watch::Receiver<Option<crate::routes_misc::PermissionReply>>,
) -> PermissionWaitOutcome {
    let deadline = permission_timeout_from_env().map(|timeout| Instant::now() + timeout);
    loop {
        if lock_unpoisoned(&cancelled).contains(session_id) {
            return PermissionWaitOutcome::Interrupted;
        }
        if let Some(reply) = rx.borrow().clone() {
            return if reply.decision == "reject" {
                PermissionWaitOutcome::Rejected(reply.message)
            } else {
                PermissionWaitOutcome::Allowed
            };
        }
        if deadline.is_some_and(|deadline| Instant::now() >= deadline) {
            return PermissionWaitOutcome::TimedOut;
        }
        let poll = Duration::from_millis(25);
        let sleep_for = match deadline {
            Some(deadline) => poll.min(deadline.saturating_duration_since(Instant::now())),
            None => poll,
        };
        tokio::select! {
            changed = rx.changed() => {
                if changed.is_err() {
                    // All senders dropped without a decision (request
                    // purged concurrently): treat as interrupted.
                    return PermissionWaitOutcome::Interrupted;
                }
            }
            _ = tokio::time::sleep(sleep_for) => {}
        }
    }
}

fn max_steps_from_env() -> usize {
    std::env::var("OPENCODE_RUST_MAX_STEPS")
        .ok()
        .and_then(|v| v.trim().parse::<usize>().ok())
        .unwrap_or(50)
}

impl Engine {
    /// Stage (or move) a reversible revert boundary at `message_id`, in
    /// spec `Session.Revert` shape (`{"messageID": ...}` — the schema's
    /// only required field; no `partID`/`snapshot`/`files` are invented
    /// here, and there is no `type` discriminator on the value itself).
    /// The message must exist in the session's durable messages in
    /// rowid (insertion) sequence — see `durable_messages` — otherwise
    /// [`SessionError::MessageNotFound`]; an unknown session is
    /// [`SessionError::NotFound`] (checked first). Staging only records
    /// the boundary on `info["revert"]` (memory + DB via `update_info`
    /// and `Db::set_revert`): no message is removed and no file is
    /// touched until [`Engine::commit_revert`]. Re-staging replaces any
    /// previously staged boundary. Emits `session.revert.staged` with
    /// data `{"sessionID", "revert"}` (plus the usual `session.updated`
    /// from `update_info`). Returns the stored revert value.
    pub fn stage_revert(&self, id: &str, message_id: &str) -> Result<Value, SessionError> {
        let info = self.find_info(id).ok_or_else(|| SessionError::NotFound(id.to_string()))?;
        self.ensure_loaded(id, &info);
        let durable = self.durable_messages(id);
        if !durable.iter().any(|m| m.get("id").and_then(|v| v.as_str()) == Some(message_id)) {
            return Err(SessionError::MessageNotFound(message_id.to_string()));
        }
        let revert = serde_json::json!({"messageID": message_id});
        self.set_revert_state(id, Some(&revert))?;
        let data = serde_json::json!({"sessionID": id, "revert": revert.clone()});
        self.bus.session_event("session.revert.staged", id, data.clone());
        self.record_event(id, "session.revert.staged", &data);
        Ok(revert)
    }

    /// Clear any staged revert boundary, leaving messages untouched.
    /// Idempotent: clearing a session with nothing staged is `Ok` and
    /// emits no event. Unknown session is [`SessionError::NotFound`].
    /// Returns the updated session info (no `revert` key).
    pub fn clear_revert(&self, id: &str) -> Result<Value, SessionError> {
        let info = self.find_info(id).ok_or_else(|| SessionError::NotFound(id.to_string()))?;
        self.ensure_loaded(id, &info);
        let had_revert = info.get("revert").is_some_and(|v| !v.is_null());
        let cleared = self.set_revert_state(id, None)?;
        if had_revert {
            let data = serde_json::json!({"sessionID": id});
            self.bus.session_event("session.revert.cleared", id, data.clone());
            self.record_event(id, "session.revert.cleared", &data);
        }
        Ok(cleared)
    }

    /// Commit the staged revert: truncate the session to the staged
    /// boundary message (inclusive — messages up to and including
    /// `revert.messageID` in durable sequence are kept, all later
    /// messages are deleted — their blob refs are released with them,
    /// upstream `releaseFrom` — in memory and in the DB (see
    /// `truncate_messages_after`), then clear the staged state. The
    /// boundary message itself is kept; to end *before* a message,
    /// stage its predecessor. Unknown session is
    /// [`SessionError::NotFound`], no staged revert is
    /// [`SessionError::NoRevertStaged`], and a staged boundary whose
    /// message no longer exists is [`SessionError::MessageNotFound`]
    /// (state left untouched, so the caller can clear and re-stage).
    /// Emits `session.revert.committed` with data
    /// `{"sessionID", "to": <boundary message id>}`. Returns the
    /// updated session info (no `revert` key).
    pub fn commit_revert(&self, id: &str) -> Result<Value, SessionError> {
        let info = self.find_info(id).ok_or_else(|| SessionError::NotFound(id.to_string()))?;
        self.ensure_loaded(id, &info);
        let message_id = info
            .get("revert")
            .and_then(|r| r.get("messageID"))
            .and_then(|v| v.as_str())
            .map(|s| s.to_string())
            .ok_or(SessionError::NoRevertStaged)?;
        let durable = self.durable_messages(id);
        let boundary = durable
            .iter()
            .position(|m| m.get("id").and_then(|v| v.as_str()) == Some(message_id.as_str()))
            .ok_or_else(|| SessionError::MessageNotFound(message_id.clone()))?;
        let kept: Vec<Value> = durable[..=boundary].to_vec();
        self.truncate_messages_after(id, &durable, boundary)?;
        if let Some(state) = lock_unpoisoned(&self.sessions).get_mut(id) {
            state.messages = kept;
        }
        let committed = self.set_revert_state(id, None)?;
        let data = serde_json::json!({"sessionID": id, "to": message_id});
        self.bus.session_event("session.revert.committed", id, data.clone());
        self.record_event(id, "session.revert.committed", &data);
        Ok(committed)
    }

    /// Persist `revert` state (`Some`) or remove it (`None`) on
    /// `info["revert"]` via `update_info`, then mirror to the DB with
    /// `Db::set_revert`. The explicit `set_revert` call matters for
    /// clearing: `upsert_session` coalesces a null `revert_json`, so
    /// the upsert alone would never clear a stored revert. Assumes the
    /// session is already loaded in memory (callers `ensure_loaded`).
    fn set_revert_state(&self, id: &str, revert: Option<&Value>) -> Result<Value, SessionError> {
        let revert_owned = revert.cloned();
        let info = self
            .update_info(id, |info| match &revert_owned {
                Some(v) => info["revert"] = v.clone(),
                None => {
                    if let Some(obj) = info.as_object_mut() {
                        obj.remove("revert");
                    }
                }
            })
            .map_err(|e| storage_permanent_error(&e).unwrap_or_else(|| SessionError::NotFound(id.to_string())))?;
        if let Err(e) = self.db.set_revert(id, revert) {
            tracing::error!("failed to persist revert state for session {id}: {e}");
            // `update_info` above already persisted the info blob
            // (incl. the revert value, coalesced); a permanent failure on the
            // explicit mirror write still surfaces as the 500.
            if let Some(storage_err) = storage_permanent_error(&e) {
                return Err(storage_err);
            }
        }
        Ok(info)
    }

    /// Delete, from the `messages` table, every row after `boundary`
    /// (an index into `durable`) for this session, then release the
    /// dropped messages' blob refs (upstream projector revert →
    /// `SessionBlob.releaseFrom`, `session/projector.ts:1204` with
    /// `session/blob.ts:498-499`; here the dropped set is the messages
    /// after the inclusive boundary this engine keeps). Storage has
    /// no truncate method, so the row deletion goes through the pub
    /// `Db::conn`: prefer the boundary row's `rowid`
    /// (`DELETE ... AND rowid > ?`, which also drops id-less rows
    /// after it); when the boundary message exists only in memory,
    /// fall back to deleting the dropped ids one by one. Delete
    /// failures are logged (the boundary `rowid` lookup itself stays
    /// best-effort: a missing row is the expected memory-only case,
    /// not an error), and ref release likewise logs and continues.
    /// A permanent storage failure (r43) delete failure is propagated as
    /// [`SessionError::Storage`] (first failure wins; blob-ref
    /// release is then skipped, since the rows it counted on are
    /// still present) so `commit_revert` surfaces the 500 before
    /// touching memory.
    fn truncate_messages_after(&self, id: &str, durable: &[Value], boundary: usize) -> Result<(), SessionError> {
        if boundary + 1 >= durable.len() {
            return Ok(());
        }
        let boundary_id = durable[boundary].get("id").and_then(|v| v.as_str()).unwrap_or("").to_string();
        let dropped_ids: Vec<String> = durable[boundary + 1..]
            .iter()
            .filter_map(|m| m.get("id").and_then(|v| v.as_str()).map(|s| s.to_string()))
            .collect();
        let mut permanent: Option<SessionError> = None;
        {
            let conn = lock_unpoisoned(&self.db.conn);
            let seq: Option<i64> = conn
                .query_row(
                    "SELECT rowid FROM messages WHERE session_id = ?1 AND id = ?2",
                    rusqlite::params![id, boundary_id],
                    |r| r.get(0),
                )
                .ok();
            match seq {
                Some(seq) => {
                    if let Err(e) = conn.execute(
                        "DELETE FROM messages WHERE session_id = ?1 AND rowid > ?2",
                        rusqlite::params![id, seq],
                    ) {
                        tracing::error!("failed to truncate messages after rowid {seq} for session {id}: {e}");
                        if permanent.is_none() {
                            permanent = storage_permanent_error(&anyhow::Error::new(e));
                        }
                    }
                }
                None => {
                    for dropped in &dropped_ids {
                        if let Err(e) = conn.execute(
                            "DELETE FROM messages WHERE session_id = ?1 AND id = ?2",
                            rusqlite::params![id, dropped.as_str()],
                        ) {
                            tracing::error!("failed to truncate message {dropped} for session {id}: {e}");
                            if permanent.is_none() {
                                permanent = storage_permanent_error(&anyhow::Error::new(e));
                            }
                        }
                    }
                }
            }
        }
        if let Some(storage_err) = permanent {
            return Err(storage_err);
        }
        // `Db::release_refs_for_messages` takes the connection lock
        // itself, so it runs after the block above releases it.
        let dropped_refs: Vec<&str> = dropped_ids.iter().map(String::as_str).collect();
        if let Err(e) = self.db.release_refs_for_messages(id, &dropped_refs) {
            tracing::error!("failed to release blob refs of truncated messages for session {id}: {e}");
        }
        Ok(())
    }
}

/// Epoch milliseconds from a stored message's `time.created` (integer
/// or float); `None` when absent or non-numeric.
fn message_time_ms(m: &Value) -> Option<i64> {
    let v = m.pointer("/time/created")?;
    v.as_i64().or_else(|| v.as_f64().map(|n| n as i64))
}

/// A usable `Model.Ref` (`id` + `providerID`, plus `variant` when it
/// is a string) from a stored `model` value; `None` otherwise.
fn valid_model_ref(model: Option<&Value>) -> Option<Value> {
    let model = model?.as_object()?;
    // Accept the catalog field name `modelID` as well as the wire
    // `id` (see `run_prompt_inner` model extraction) so a ref stored
    // verbatim from such a client still projects as a usable ref.
    let id = model
        .get("id")
        .and_then(|v| v.as_str())
        .or_else(|| model.get("modelID").and_then(|v| v.as_str()))
        .or_else(|| model.get("modelId").and_then(|v| v.as_str()))?;
    let provider_id = model.get("providerID")?.as_str()?;
    let mut out = serde_json::json!({"id": id, "providerID": provider_id});
    if let Some(variant) = model.get("variant").and_then(|v| v.as_str()) {
        out["variant"] = serde_json::json!(variant);
    }
    Some(out)
}

/// `YYYY-MM-DD` (UTC) for an epoch day number (days since 1970-01-01).
/// Howard Hinnant's `civil_from_days`; no chrono dependency.
fn epoch_day_date(day: i64) -> String {
    let z = day + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let y = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let y = if m <= 2 { y + 1 } else { y };
    format!("{y:04}-{m:02}-{d:02}")
}

/// `SessionContextUsage.RawRole` for a stored message: system /
/// assistant / tool pass through; everything else (user, synthetic,
/// compaction, shell, skill, idle, unknown) is presented to the model
/// as `user` (mirroring `to_chat`) and maps to `user`.
fn raw_context_role(m: &Value) -> &'static str {
    match message_role(m).as_str() {
        "system" => "system",
        "assistant" => "assistant",
        "tool" => "tool",
        _ => "user",
    }
}

impl Engine {
    /// Per-session statistics in spec `SessionStats.Info` shape (exact
    /// required field set, no extras; that schema is
    /// `additionalProperties: false`).
    ///
    /// The upstream route aggregates every session; this helper is the
    /// single-session derivation it (or a per-session report) is built
    /// from. Everything is computed from the session's durable
    /// messages:
    /// * `sessions` is 1 when the session exists (memory or DB), else 0;
    ///   `subagents` counts its direct children (`parentID == id`).
    /// * `prompts` counts user-role messages; `steps` assistant ones.
    /// * `tokens`/`cost` sum the assistant messages' stored `tokens`
    ///   and `cost` fields (absent values count 0).
    /// * `tools` is the spec-default `summary` mode: totals over
    ///   assistant tool parts, classified by part
    ///   `state.status`/`status` (`completed|succeeded|success|done|
    ///   finished` succeeded, `failed|error|errored` failed, anything
    ///   else unfinished).
    /// * `range` is `{from,to}` = first/last message `time.created`,
    ///   falling back to the session's `time.created`/`updated`, then 0.
    /// * `activity` groups assistant steps by UTC day
    ///   (`{date: YYYY-MM-DD, steps}`, ascending; an assistant without
    ///   a numeric timestamp contributes no entry); `activeDays` is its
    ///   length and `streak` the run of consecutive active days ending
    ///   at the most recent active day (0 when none).
    /// * `models` groups assistant steps by stored model ref
    ///   (`id` + `providerID`, plus `variant` when present), first-seen
    ///   order; assistants without a usable ref still count in the
    ///   totals but have no `models` entry.
    ///
    /// An unknown session yields the same shape zeroed — callers that
    /// must 404 check [`Engine::exists`] first.
    pub fn session_stats(&self, id: &str) -> Value {
        struct ModelAcc {
            key: String,
            model: Value,
            steps: u64,
            input: u64,
            output: u64,
            reasoning: u64,
            cache_read: u64,
            cache_write: u64,
            cost: f64,
        }

        let messages = self.durable_messages(id);
        let info = self.find_info(id);
        let sessions: u64 = u64::from(info.is_some());
        let subagents = self.list_filtered(ParentFilter::ChildrenOf(id), None).len() as u64;

        let mut prompts: u64 = 0;
        let mut steps: u64 = 0;
        let mut tok_input: u64 = 0;
        let mut tok_output: u64 = 0;
        let mut tok_reasoning: u64 = 0;
        let mut tok_cache_read: u64 = 0;
        let mut tok_cache_write: u64 = 0;
        let mut cost: f64 = 0.0;
        let mut tool_calls: u64 = 0;
        let mut tool_succeeded: u64 = 0;
        let mut tool_failed: u64 = 0;
        let mut tool_unfinished: u64 = 0;
        let mut first: Option<i64> = None;
        let mut last: Option<i64> = None;
        let mut activity_by_day: HashMap<i64, u64> = HashMap::new();
        let mut model_accs: Vec<ModelAcc> = Vec::new();

        for m in &messages {
            let created = message_time_ms(m);
            if let Some(t) = created {
                first = Some(first.map_or(t, |f: i64| f.min(t)));
                last = Some(last.map_or(t, |l: i64| l.max(t)));
            }
            match message_role(m).as_str() {
                "user" => prompts += 1,
                "assistant" => {
                    steps += 1;
                    let input = token_field(m, "input");
                    let output = token_field(m, "output");
                    let reasoning = token_field(m, "reasoning");
                    let cache_read = token_field(m, "cache.read");
                    let cache_write = token_field(m, "cache.write");
                    tok_input += input;
                    tok_output += output;
                    tok_reasoning += reasoning;
                    tok_cache_read += cache_read;
                    tok_cache_write += cache_write;
                    let msg_cost = m.get("cost").and_then(|v| v.as_f64()).unwrap_or(0.0);
                    cost += msg_cost;
                    if let Some(t) = created {
                        *activity_by_day.entry(t.div_euclid(86_400_000)).or_insert(0) += 1;
                    }
                    if let Some(model) = valid_model_ref(m.get("model")) {
                        let variant = model.get("variant").and_then(|v| v.as_str()).unwrap_or("");
                        let key = format!(
                            "{}\u{0}{}\u{0}{variant}",
                            model.get("providerID").and_then(|v| v.as_str()).unwrap_or(""),
                            model.get("id").and_then(|v| v.as_str()).unwrap_or(""),
                        );
                        let pos = match model_accs.iter().position(|a| a.key == key) {
                            Some(pos) => pos,
                            None => {
                                model_accs.push(ModelAcc {
                                    key,
                                    model,
                                    steps: 0,
                                    input: 0,
                                    output: 0,
                                    reasoning: 0,
                                    cache_read: 0,
                                    cache_write: 0,
                                    cost: 0.0,
                                });
                                model_accs.len() - 1
                            }
                        };
                        let acc = &mut model_accs[pos];
                        acc.steps += 1;
                        acc.input += input;
                        acc.output += output;
                        acc.reasoning += reasoning;
                        acc.cache_read += cache_read;
                        acc.cache_write += cache_write;
                        acc.cost += msg_cost;
                    }
                    if let Some(parts) = m.get("content").and_then(|v| v.as_array()) {
                        for part in parts {
                            if part.get("type").and_then(|v| v.as_str()) != Some("tool") {
                                continue;
                            }
                            tool_calls += 1;
                            let status = part
                                .pointer("/state/status")
                                .or_else(|| part.get("status"))
                                .and_then(|v| v.as_str())
                                .unwrap_or("")
                                .to_lowercase();
                            match status.as_str() {
                                "completed" | "succeeded" | "success" | "done" | "finished" => tool_succeeded += 1,
                                "failed" | "error" | "errored" => tool_failed += 1,
                                _ => tool_unfinished += 1,
                            }
                        }
                    }
                }
                _ => {}
            }
        }

        let (from, to) = match (first, last) {
            (Some(f), Some(l)) => (f, l),
            _ => {
                let stamp = |key: &str| {
                    info.as_ref()
                        .and_then(|i| match key {
                            "created" => i.pointer("/time/created"),
                            _ => i.pointer("/time/updated"),
                        })
                        .and_then(|v| v.as_i64().or_else(|| v.as_f64().map(|n| n as i64)))
                };
                let created = stamp("created").unwrap_or(0);
                (created, stamp("updated").unwrap_or(created))
            }
        };

        let mut days: Vec<i64> = activity_by_day.keys().copied().collect();
        days.sort_unstable();
        let activity: Vec<Value> = days
            .iter()
            .map(|day| serde_json::json!({"date": epoch_day_date(*day), "steps": activity_by_day.get(day).copied().unwrap_or(0)}))
            .collect();
        let active_days = days.len() as u64;
        let mut streak: u64 = 0;
        let mut prev_day: Option<i64> = None;
        for day in &days {
            streak = if prev_day == Some(day - 1) { streak + 1 } else { 1 };
            prev_day = Some(*day);
        }

        let models: Vec<Value> = model_accs
            .iter()
            .map(|acc| {
                serde_json::json!({
                    "model": acc.model.clone(),
                    "steps": acc.steps,
                    "tokens": {
                        "input": acc.input,
                        "output": acc.output,
                        "reasoning": acc.reasoning,
                        "cache": {"read": acc.cache_read, "write": acc.cache_write},
                    },
                    "cost": acc.cost,
                })
            })
            .collect();

        serde_json::json!({
            "range": {"from": from, "to": to},
            "sessions": sessions,
            "subagents": subagents,
            "prompts": prompts,
            "steps": steps,
            "tokens": {
                "input": tok_input,
                "output": tok_output,
                "reasoning": tok_reasoning,
                "cache": {"read": tok_cache_read, "write": tok_cache_write},
            },
            "cost": cost,
            "tools": {
                "mode": "summary",
                "totals": {
                    "calls": tool_calls,
                    "succeeded": tool_succeeded,
                    "failed": tool_failed,
                    "unfinished": tool_unfinished,
                },
            },
            "activeDays": active_days,
            "streak": streak,
            "activity": activity,
            "models": models,
        })
    }

    /// Raw context index in spec `SessionContextUsage.RawInfo` shape
    /// (required fields plus `model` when the session has a usable
    /// model ref; no other extras).
    ///
    /// Wire order: the session directory's `AGENTS.md` system prompt
    /// when non-empty (slot/role `system`, category `baseline`), one
    /// aggregated tools part over the built-in tool definitions
    /// (slot/role `tools`, category `baseline`), then one part per
    /// active-epoch message ([`Engine::context_messages`], slot
    /// `messages`, category from `usage_bucket`). Message roles map
    /// tolerantly via `raw_context_role` (system/assistant/tool pass
    /// through, everything else `user`); `wire` carries that mapped
    /// role (`system`/`tools` on the prompt parts). `chars`/`tokens`
    /// use the same chars/4 estimator as [`Engine::context_usage`],
    /// `offsetTokens` is the cumulative token count before the part,
    /// and `measuredPrompt` is the total over all parts (an estimate,
    /// hence `source: "estimated"`). `ref` is `{kind: "message"|"compaction",
    /// messageID?}` on message parts (`messageID` only for `msg_` ids)
    /// and `{kind: "system"|"tools"}` on the prompt parts. No part
    /// carries verbatim `text` (the upstream `includePrompt` query is
    /// not honored by this helper). `throughSeq` counts every durable
    /// message, as in `context_usage`. An unknown session still yields
    /// the prompt parts with no message parts — callers that must 404
    /// check [`Engine::exists`] first.
    pub fn context_raw(&self, id: &str) -> Value {
        let mut parts: Vec<Value> = Vec::new();
        let mut index: u64 = 0;
        let mut offset: u64 = 0;

        let info = self.find_info(id);
        let session_dir = info
            .as_ref()
            .and_then(session_location_directory)
            .unwrap_or_else(|| self.directory.clone());
        let system_text = system_prompt(&session_dir);
        if !system_text.is_empty() {
            let chars = system_text.chars().count() as u64;
            let tokens = estimate_tokens(chars);
            parts.push(serde_json::json!({
                "index": index,
                "slot": "system",
                "wire": "system",
                "role": "system",
                "category": "baseline",
                "title": "system",
                "chars": chars,
                "tokens": tokens,
                "offsetTokens": offset,
                "ref": {"kind": "system"},
            }));
            index += 1;
            offset += tokens;
        }

        let mut tool_chars: u64 = 0;
        for tool in tools::tool_defs() {
            let body = serde_json::json!({
                "name": tool.name, "description": tool.description, "parameters": tool.parameters
            })
            .to_string();
            tool_chars += body.len() as u64;
        }
        if tool_chars > 0 {
            let tokens = estimate_tokens(tool_chars);
            parts.push(serde_json::json!({
                "index": index,
                "slot": "tools",
                "wire": "tools",
                "role": "tools",
                "category": "baseline",
                "title": "tools",
                "chars": tool_chars,
                "tokens": tokens,
                "offsetTokens": offset,
                "ref": {"kind": "tools"},
            }));
            index += 1;
            offset += tokens;
        }

        for m in &self.context_messages(id) {
            let role = raw_context_role(m);
            let chars = message_char_estimate(m);
            let tokens = estimate_tokens(chars);
            let label = message_role(m);
            let title = if label.is_empty() { role.to_string() } else { label };
            let kind = if usage_bucket(m) == "compaction" { "compaction" } else { "message" };
            let mut item_ref = serde_json::json!({"kind": kind});
            if let Some(message_id) = m.get("id").and_then(|v| v.as_str()) {
                if message_id.starts_with("msg_") {
                    item_ref["messageID"] = serde_json::json!(message_id);
                }
            }
            parts.push(serde_json::json!({
                "index": index,
                "slot": "messages",
                "wire": role,
                "role": role,
                "category": usage_bucket(m),
                "title": title,
                "chars": chars,
                "tokens": tokens,
                "offsetTokens": offset,
                "ref": item_ref,
            }));
            index += 1;
            offset += tokens;
        }

        let through_seq = self.durable_messages(id).len() as u64;
        let mut out = serde_json::json!({
            "sessionID": id,
            "throughSeq": through_seq,
            "source": "estimated",
            "measuredPrompt": offset,
            "parts": parts,
        });
        if let Some(model) = info.as_ref().and_then(|i| valid_model_ref(i.get("model"))) {
            out["model"] = model;
        }
        out
    }

    /// Durable events for one session, oldest first, each projected to
    /// exactly `{seq, type, data, time}` (the `Db::list_events` row
    /// shape minus `sessionID`, which the caller already knows).
    /// `limit` caps the number of *matching* events returned (0 →
    /// empty); the underlying global log is paged through in batches
    /// so the cap applies after filtering, not before. Unknown
    /// sessions simply yield whatever events were recorded under
    /// their id (usually none) — callers that must 404 check
    /// [`Engine::exists`] first.
    pub fn session_log(&self, id: &str, limit: usize) -> Vec<Value> {
        if limit == 0 {
            return Vec::new();
        }
        let mut out: Vec<Value> = Vec::new();
        let mut since: i64 = 0;
        loop {
            let batch = match self.db.list_events(since, 512) {
                Ok(batch) => batch,
                Err(_) => break,
            };
            if batch.is_empty() {
                break;
            }
            let page_len = batch.len();
            let last_seq = batch.last().and_then(|e| e.get("seq").and_then(|v| v.as_i64()));
            for event in &batch {
                if event.get("sessionID").and_then(|v| v.as_str()) == Some(id) {
                    out.push(serde_json::json!({
                        "seq": event.get("seq").cloned().unwrap_or(Value::Null),
                        "type": event.get("type").cloned().unwrap_or(Value::Null),
                        "data": event.get("data").cloned().unwrap_or(Value::Null),
                        "time": event.get("time").cloned().unwrap_or_else(|| serde_json::json!({"created": 0})),
                    }));
                    if out.len() >= limit {
                        break;
                    }
                }
            }
            if out.len() >= limit {
                break;
            }
            match last_seq {
                Some(seq) if seq > since => since = seq,
                _ => break,
            }
            if page_len < 512 {
                break;
            }
        }
        out
    }

    /// Whether a `run_prompt` call for `id` is currently in flight in
    /// this process: present in the `running` set and not flagged in
    /// the `cancelled` set (a run whose cancellation was requested
    /// but which has not exited yet reports not running). Unknown or
    /// idle sessions report `false`.
    pub fn is_running(&self, id: &str) -> bool {
        lock_unpoisoned(&self.running).contains(id) && !lock_unpoisoned(&self.cancelled).contains(id)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Upstream `message.test.ts` fixture, in import (durable) order.
    /// Timestamps and ids are deliberately non-monotonic vs insertion.
    fn fixture_messages() -> Vec<Value> {
        serde_json::json!([
            {"id":"msg_z","type":"user","text":"First request","time":{"created":300}},
            {"id":"msg_assistant","type":"assistant","agent":"build","model":{"providerID":"test","id":"test"},"content":[{"type":"text","text":"First answer"}],"finish":"stop","time":{"created":400,"completed":500}},
            {"id":"msg_b","type":"user","text":"Second request","time":{"created":100}},
            {"id":"msg_synthetic","type":"synthetic","text":"Background completion","time":{"created":200}},
            {"id":"msg_compaction","type":"compaction","status":"completed","reason":"manual","summary":"Conversation summary","time":{"created":700}},
            {"id":"msg_x","type":"user","text":"Third request","time":{"created":600}},
            {"id":"msg_system","type":"system","text":"Updated instructions","time":{"created":800}},
            {"id":"msg_a","type":"user","text":"Fourth request","time":{"created":500}},
            {"id":"msg_idle","type":"idle","outcome":"succeeded","time":{"created":900}}
        ])
        .as_array()
        .unwrap()
        .clone()
    }

    /// Engine whose session `ses_test` exists only in the DB (as after an
    /// import), messages inserted in fixture order.
    fn engine_with_fixture() -> Engine {
        let db = Arc::new(Db::in_memory().unwrap());
        db.upsert_session(&serde_json::json!({"id":"ses_test","time":{"created":1,"updated":1}}))
            .unwrap();
        for m in fixture_messages() {
            db.insert_message("ses_test", &m).unwrap();
        }
        Engine::new(
            Arc::new(Registry {
                providers: Vec::new(),
                infos: Vec::new(),
                models: std::sync::RwLock::new(Vec::new()),
            }),
            EventBus::new(),
            db,
            ".".to_string(),
        )
    }

    fn ids(page: &[Value]) -> Vec<String> {
        page.iter()
            .map(|m| m.get("id").and_then(|v| v.as_str()).unwrap_or("").to_string())
            .collect()
    }

    /// Stored-message decode failure (`db_messages_with_rowids`) keeps
    /// the pre-existing `Value::Null` fallback — now additionally logged
    /// via `log_message_decode_failure` — and valid rows / the success
    /// path are unaffected.
    #[test]
    fn corrupt_stored_message_falls_back_to_null() {
        let engine = engine_with_fixture();
        {
            let conn = engine.db.conn.lock().unwrap();
            conn.execute(
                "INSERT INTO messages (id, session_id, data_json) VALUES (?1, ?2, ?3)",
                rusqlite::params!["msg_corrupt", "ses_test", "{not json"],
            )
            .unwrap();
        }
        let (page, _, _) = engine.list_messages_page("ses_test", None, 50, None).unwrap();
        assert_eq!(page.iter().filter(|m| m.is_null()).count(), 1);
        let present: Vec<&str> = page.iter().filter_map(|m| m.get("id").and_then(|v| v.as_str())).collect();
        assert_eq!(present.len(), fixture_messages().len());
        assert!(present.contains(&"msg_z"));
    }

    /// Upstream: omission retains the full transcript in durable sequence
    /// reversed (default `desc`); type filter applies before pagination in
    /// either direction, with `previous`/`next` round-trips.
    #[test]
    fn filters_types_before_paginating_in_both_directions() {
        let engine = engine_with_fixture();
        let (all, _, _) = engine.list_messages_page("ses_test", None, 50, None).unwrap();
        let expected: Vec<String> = fixture_messages()
            .iter()
            .rev()
            .map(|m| m["id"].as_str().unwrap().to_string())
            .collect();
        assert_eq!(ids(&all), expected);

        for (order, expected_ids) in [
            (MessageOrder::Asc, vec!["msg_z", "msg_b", "msg_x", "msg_a"]),
            (MessageOrder::Desc, vec!["msg_a", "msg_x", "msg_b", "msg_z"]),
        ] {
            let (first, _prev, next) = engine
                .list_messages_page_ordered("ses_test", Some("user".to_string()), 2, Some(order), None)
                .unwrap();
            assert_eq!(ids(&first), expected_ids[..2]);
            let next = next.expect("first page must have a next cursor");
            let (second, prev, next) = engine
                .list_messages_page("ses_test", Some("user".to_string()), 2, Some(next))
                .unwrap();
            assert_eq!(ids(&second), expected_ids[2..]);
            let prev = prev.expect("second page must have a previous cursor");
            let (again, _, _) = engine
                .list_messages_page("ses_test", Some("user".to_string()), 2, Some(prev))
                .unwrap();
            assert_eq!(again, first);
            let end = next.expect("second page must have a next cursor");
            let (empty, prev, next) = engine
                .list_messages_page("ses_test", Some("user".to_string()), 2, Some(end))
                .unwrap();
            assert!(empty.is_empty());
            assert_eq!((prev, next), (None, None));
        }
    }

    #[test]
    fn single_type_filters_match_upstream() {
        let engine = engine_with_fixture();
        // DB-only session (memory untouched by the fixture helper).
        assert!(engine.exists("ses_test"));
        assert!(!engine.exists("ses_nope"));
        for (ty, expected) in [
            ("compaction", vec!["msg_compaction"]),
            ("idle", vec!["msg_idle"]),
            ("synthetic", vec!["msg_synthetic"]),
            ("system", vec!["msg_system"]),
            ("shell", Vec::new()),
        ] {
            let (page, _, _) = engine.list_messages_page("ses_test", Some(ty.to_string()), 50, None).unwrap();
            assert_eq!(ids(&page), expected, "type={ty}");
        }
        let messages = fixture_messages();
        let (page, _, _) = engine
            .list_messages_page("ses_test", Some("assistant".to_string()), 1, None)
            .unwrap();
        assert_eq!(page, vec![messages[1].clone()]);
    }

    #[test]
    fn unknown_types_are_rejected() {
        let engine = engine_with_fixture();
        for ty in ["unknown", "tool", "User", ""] {
            let err = engine.list_messages_page("ses_test", Some(ty.to_string()), 50, None).unwrap_err();
            assert_eq!(err, MessageListError::InvalidType(ty.to_string()));
        }
        for ty in VALID_MESSAGE_TYPES {
            assert!(engine.list_messages_page("ses_test", Some(ty.to_string()), 50, None).is_ok());
        }
    }

    #[test]
    fn bad_cursors_and_cursor_plus_order_are_rejected() {
        let engine = engine_with_fixture();
        for cursor in [
            String::new(),
            "!!!not-base64url!!!".to_string(),
            base64url_encode(br#"{"id":"msg_a","order":"sideways","direction":"next"}"#),
            base64url_encode(br#"{"id":"ses_1","order":"asc","direction":"next"}"#),
            base64url_encode(br#"{"id":"msg_a","order":"asc"}"#),
            base64url_encode(b"not json"),
        ] {
            let err = engine.list_messages_page("ses_test", None, 2, Some(cursor.clone())).unwrap_err();
            assert!(matches!(err, MessageListError::InvalidCursor(_)), "cursor={cursor:?} err={err:?}");
        }
        let token = encode_message_cursor("msg_a", MessageOrder::Asc, CursorDirection::Next);
        let err = engine
            .list_messages_page_ordered("ses_test", None, 2, Some(MessageOrder::Asc), Some(token))
            .unwrap_err();
        assert!(matches!(err, MessageListError::InvalidCursor(_)));
        // Unknown anchor id: empty page, no cursors (upstream `[]`).
        let token = encode_message_cursor("msg_nope", MessageOrder::Desc, CursorDirection::Next);
        let (page, prev, next) = engine.list_messages_page("ses_test", None, 2, Some(token)).unwrap();
        assert!(page.is_empty());
        assert_eq!((prev, next), (None, None));
    }

    #[test]
    fn cursor_token_matches_upstream_bytes() {
        // Node: Buffer.from(JSON.stringify({id:"msg_a",order:"asc",direction:"next"})).toString("base64url")
        let token = encode_message_cursor("msg_a", MessageOrder::Asc, CursorDirection::Next);
        assert_eq!(token, "eyJpZCI6Im1zZ19hIiwib3JkZXIiOiJhc2MiLCJkaXJlY3Rpb24iOiJuZXh0In0");
        let decoded = decode_message_cursor(&token).unwrap();
        assert_eq!(decoded.id, "msg_a");
        assert_eq!(decoded.order, MessageOrder::Asc);
        assert_eq!(decoded.direction, CursorDirection::Next);
    }

    #[test]
    fn order_parsing_is_exact() {
        assert_eq!(MessageOrder::from_query("asc"), Ok(MessageOrder::Asc));
        assert_eq!(MessageOrder::from_query("desc"), Ok(MessageOrder::Desc));
        assert_eq!(
            MessageOrder::from_query("ASC"),
            Err(MessageListError::InvalidOrder("ASC".to_string()))
        );
    }

    /// Upstream locates the cursor anchor in the full sequence (no type
    /// condition): a synthetic anchor pages `user` rows on either side.
    #[test]
    fn cursor_anchor_may_be_filtered_out_by_type() {
        let engine = engine_with_fixture();
        let next = encode_message_cursor("msg_synthetic", MessageOrder::Asc, CursorDirection::Next);
        let (page, _, _) = engine
            .list_messages_page("ses_test", Some("user".to_string()), 2, Some(next))
            .unwrap();
        assert_eq!(ids(&page), vec!["msg_x", "msg_a"]);
        let next = encode_message_cursor("msg_synthetic", MessageOrder::Desc, CursorDirection::Next);
        let (page, _, _) = engine
            .list_messages_page("ses_test", Some("user".to_string()), 2, Some(next))
            .unwrap();
        assert_eq!(ids(&page), vec!["msg_b", "msg_z"]);
    }

    /// A `previous` cursor at the first row in the requested order yields
    /// an empty page with no cursors, in either order.
    #[test]
    fn previous_cursor_at_boundary_is_empty() {
        let engine = engine_with_fixture();
        for (anchor, order) in [("msg_z", MessageOrder::Asc), ("msg_a", MessageOrder::Desc)] {
            let prev = encode_message_cursor(anchor, order, CursorDirection::Previous);
            let (page, previous, next) = engine
                .list_messages_page("ses_test", Some("user".to_string()), 2, Some(prev))
                .unwrap();
            assert!(page.is_empty(), "anchor={anchor} order={order:?}");
            assert_eq!((previous, next), (None, None));
        }
    }

    fn engine_at(directory: &str) -> Engine {
        Engine::new(
            Arc::new(Registry {
                providers: Vec::new(),
                infos: Vec::new(),
                models: std::sync::RwLock::new(Vec::new()),
            }),
            EventBus::new(),
            Arc::new(Db::in_memory().unwrap()),
            directory.to_string(),
        )
    }

    fn move_temp_root(tag: &str) -> PathBuf {
        let root = std::env::temp_dir().join(format!("opencode-rust-session-move-{tag}-{}-{}", std::process::id(), now_ms()));
        std::fs::create_dir_all(&root).unwrap();
        root
    }

    fn location_of(engine: &Engine, id: &str) -> String {
        engine
            .get(id)
            .and_then(|info| session_location_directory(&info))
            .unwrap_or_default()
    }

    /// Upstream `FileAccess.resolvePath`: trim, `~`/`~/` expansion,
    /// relative join onto the session directory, lexical normalization.
    #[test]
    fn move_destination_resolution_matches_upstream() {
        let home = "/home/tester";
        assert_eq!(resolve_move_destination("/tmp/base", "~", home), PathBuf::from("/home/tester"));
        assert_eq!(
            resolve_move_destination("/tmp/base", "~/sub/dir", home),
            PathBuf::from("/home/tester/sub/dir")
        );
        assert_eq!(
            resolve_move_destination("/tmp/base", "  rel/dir  ", home),
            PathBuf::from("/tmp/base/rel/dir")
        );
        assert_eq!(
            resolve_move_destination("/tmp/base", "./a/../b", home),
            PathBuf::from("/tmp/base/b")
        );
        assert_eq!(resolve_move_destination("/tmp/base", "/abs/../x", home), PathBuf::from("/x"));
        assert_eq!(resolve_move_destination("/tmp/base", "", home), PathBuf::from("/tmp/base"));
        assert_eq!(
            resolve_move_destination("/tmp/base", "~other", home),
            PathBuf::from("/tmp/base/~other")
        );
    }

    #[test]
    fn move_session_updates_location_and_persists() {
        let root = move_temp_root("persist");
        let source = root.join("source");
        let dest = root.join("dest");
        std::fs::create_dir_all(&source).unwrap();
        std::fs::create_dir_all(&dest).unwrap();
        let source_str = source.display().to_string();
        let dest_str = dest.display().to_string();
        let engine = engine_at(&source_str);
        let info = engine
            .create_session_with(CreateSessionInput {
                location: Some(serde_json::json!({"directory": source_str})),
                title: Some("Move me".to_string()),
                ..Default::default()
            })
            .unwrap();
        let id = info["id"].as_str().unwrap().to_string();
        let moved = engine.move_session(&id, dest_str.clone()).unwrap();
        assert_eq!(
            moved.pointer("/location/directory").and_then(|v| v.as_str()),
            Some(dest_str.as_str())
        );
        assert_eq!(moved["directory"].as_str(), Some(dest_str.as_str()));
        assert_eq!(location_of(&engine, &id), dest_str);
        let persisted = engine.db.get_session(&id).unwrap().unwrap();
        assert_eq!(session_location_directory(&persisted).as_deref(), Some(dest_str.as_str()));
        std::fs::remove_dir_all(&root).ok();
    }

    #[test]
    fn move_session_rejects_missing_and_file_destinations() {
        let root = move_temp_root("reject");
        let source = root.join("source");
        std::fs::create_dir_all(&source).unwrap();
        let file = root.join("a-file");
        std::fs::write(&file, "x").unwrap();
        let source_str = source.display().to_string();
        let engine = engine_at(&source_str);
        let info = engine
            .create_session_with(CreateSessionInput {
                location: Some(serde_json::json!({"directory": source_str})),
                ..Default::default()
            })
            .unwrap();
        let id = info["id"].as_str().unwrap().to_string();

        let missing = root.join("missing").display().to_string();
        let err = engine.move_session(&id, missing.clone()).unwrap_err();
        assert!(matches!(&err, SessionError::DirMissing(abs) if abs == &missing), "err={err:?}");

        let file_str = file.display().to_string();
        let err = engine.move_session(&id, file_str.clone()).unwrap_err();
        assert!(matches!(&err, SessionError::NotDir(abs) if abs == &file_str), "err={err:?}");
        assert_eq!(location_of(&engine, &id), source_str);
        std::fs::remove_dir_all(&root).ok();
    }

    /// Session existence is checked before the destination (upstream
    /// `SessionMove.get` runs before `resolveDestination`).
    #[test]
    fn move_session_missing_session_wins_over_bad_destination() {
        let root = move_temp_root("order");
        let source = root.join("source");
        std::fs::create_dir_all(&source).unwrap();
        let engine = engine_at(&source.display().to_string());
        let missing_dest = root.join("missing").display().to_string();
        let err = engine.move_session("ses_nope", missing_dest).unwrap_err();
        assert!(matches!(&err, SessionError::NotFound(id) if id == "ses_nope"), "err={err:?}");
        std::fs::remove_dir_all(&root).ok();
    }

    /// Children in the same location directory move recursively
    /// (grandchildren included); a child in another directory stays put.
    #[test]
    fn move_session_recurses_same_dir_children_only() {
        let root = move_temp_root("recurse");
        let source = root.join("source");
        let dest = root.join("dest");
        let other = root.join("other");
        for dir in [&source, &dest, &other] {
            std::fs::create_dir_all(dir).unwrap();
        }
        let source_str = source.display().to_string();
        let dest_str = dest.display().to_string();
        let other_str = other.display().to_string();
        let engine = engine_at(&source_str);
        let parent = engine
            .create_session_with(CreateSessionInput {
                location: Some(serde_json::json!({"directory": source_str})),
                ..Default::default()
            })
            .unwrap();
        let parent_id = parent["id"].as_str().unwrap().to_string();
        let child = engine
            .create_session_with(CreateSessionInput {
                parent_id: Some(parent_id.clone()),
                ..Default::default()
            })
            .unwrap();
        let child_id = child["id"].as_str().unwrap().to_string();
        let grandchild = engine
            .create_session_with(CreateSessionInput {
                parent_id: Some(child_id.clone()),
                ..Default::default()
            })
            .unwrap();
        let grandchild_id = grandchild["id"].as_str().unwrap().to_string();
        let outsider = engine
            .create_session_with(CreateSessionInput {
                parent_id: Some(parent_id.clone()),
                ..Default::default()
            })
            .unwrap();
        let outsider_id = outsider["id"].as_str().unwrap().to_string();
        {
            let mut guard = engine.sessions.lock().unwrap();
            let state = guard.get_mut(&outsider_id).unwrap();
            state.info["location"] = serde_json::json!({"directory": other_str});
            state.info["directory"] = serde_json::json!(other_str);
        }

        engine.move_session(&parent_id, dest_str.clone()).unwrap();
        assert_eq!(location_of(&engine, &parent_id), dest_str);
        assert_eq!(location_of(&engine, &child_id), dest_str);
        assert_eq!(location_of(&engine, &grandchild_id), dest_str);
        assert_eq!(location_of(&engine, &outsider_id), other_str);
        std::fs::remove_dir_all(&root).ok();
    }

    /// Upstream `session-admit-location.test.ts`: synthetic admission and
    /// compaction succeed for a session whose location directory was
    /// deleted after creation — neither path boots or resolves the
    /// location (no stat of `location.directory`) — while a missing
    /// session still fails. The HTTP routes are thin wrappers over
    /// these two methods (`add_synthetic` / `compact`).
    #[test]
    fn synthetic_and_compact_admit_on_deleted_location() {
        let root = move_temp_root("admit-deleted");
        let deleted = root.join("deleted");
        std::fs::create_dir_all(&deleted).unwrap();
        let deleted_str = deleted.display().to_string();
        let engine = engine_at(&deleted_str);
        let info = engine
            .create_session_with(CreateSessionInput {
                location: Some(serde_json::json!({"directory": deleted_str})),
                ..Default::default()
            })
            .unwrap();
        let id = info["id"].as_str().unwrap().to_string();
        std::fs::remove_dir_all(&deleted).unwrap();
        assert!(!deleted.exists());

        let synthetic = engine.add_synthetic(&id, "note on deleted worktree".to_string()).unwrap();
        assert_eq!(synthetic["type"], serde_json::json!("synthetic"));
        assert_eq!(synthetic["sessionID"], serde_json::json!(id));
        assert!(synthetic["id"].as_str().unwrap().starts_with("msg_"));

        let compacted = engine.compact(&id).unwrap();
        assert_eq!(compacted["type"], serde_json::json!("compaction"));
        assert_eq!(compacted["status"], serde_json::json!("completed"));

        let types: Vec<Value> = engine.messages(&id).iter().filter_map(|m| m.get("type").cloned()).collect();
        assert!(types.contains(&serde_json::json!("synthetic")), "types={types:?}");
        assert!(types.contains(&serde_json::json!("compaction")), "types={types:?}");
        for ty in ["synthetic", "compaction"] {
            let (page, _, _) = engine.list_messages_page(&id, Some(ty.to_string()), 50, None).unwrap();
            assert_eq!(page.len(), 1, "type={ty}");
        }

        // `compact` also admits a pending compaction inbox item
        // (upstream payload `{}`, delivery `steer`); a second compact
        // while one is pending does not enqueue a duplicate.
        let inbox = engine.list_inbox(&id);
        assert_eq!(inbox.len(), 1, "inbox={inbox:?}");
        assert_eq!(inbox[0]["type"], serde_json::json!("compaction"));
        assert_eq!(inbox[0]["payload"], serde_json::json!({}));
        assert_eq!(inbox[0]["delivery"], serde_json::json!("steer"));
        engine.compact(&id).unwrap();
        assert_eq!(engine.list_inbox(&id).len(), 1);

        // Admission still requires the session itself to exist.
        assert!(engine.add_synthetic("ses_nope", "x".to_string()).is_err());
        let err = engine.compact("ses_nope").unwrap_err();
        assert!(matches!(&err, SessionError::NotFound(mid) if mid == "ses_nope"), "err={err:?}");
        std::fs::remove_dir_all(&root).ok();
    }

    /// Same admission for a DB-only session (evicted from memory, as
    /// after a restart): `compact` resolves via the DB row and
    /// `add_synthetic` reloads via `list_sessions`, neither touching
    /// the deleted location directory.
    #[test]
    fn synthetic_and_compact_admit_db_only_deleted_location() {
        let root = move_temp_root("admit-db-only");
        let deleted = root.join("gone");
        std::fs::create_dir_all(&deleted).unwrap();
        let deleted_str = deleted.display().to_string();
        let engine = engine_at(&deleted_str);
        let info = engine
            .create_session_with(CreateSessionInput {
                location: Some(serde_json::json!({"directory": deleted_str})),
                ..Default::default()
            })
            .unwrap();
        let id = info["id"].as_str().unwrap().to_string();
        engine.sessions.lock().unwrap().remove(&id);
        assert!(engine.get(&id).is_none());
        std::fs::remove_dir_all(&deleted).unwrap();

        // Compact first: resolved purely from the DB row.
        let compacted = engine.compact(&id).unwrap();
        assert_eq!(compacted["type"], serde_json::json!("compaction"));
        // Evict again so synthetic admission takes the DB reload path too.
        engine.sessions.lock().unwrap().remove(&id);
        let synthetic = engine.add_synthetic(&id, "db only note".to_string()).unwrap();
        assert_eq!(synthetic["type"], serde_json::json!("synthetic"));

        let messages = engine.messages(&id);
        assert_eq!(messages.len(), 2);
        assert!(messages.iter().any(|m| m["type"] == serde_json::json!("compaction")));
        assert!(messages.iter().any(|m| m["type"] == serde_json::json!("synthetic")));
        std::fs::remove_dir_all(&root).ok();
    }

    /// Moving a session (and its same-directory children) drops pending
    /// inbox items admitted against the source location; a child in
    /// another directory keeps its queue, and a failed move clears
    /// nothing. Form/permission stores live in the route layer and are
    /// purged by the same code path (`purge_session_interactions`).
    #[test]
    fn move_session_clears_source_inbox_only_on_success() {
        let root = move_temp_root("clear-inbox");
        let source = root.join("source");
        let dest = root.join("dest");
        let other = root.join("other");
        for dir in [&source, &dest, &other] {
            std::fs::create_dir_all(dir).unwrap();
        }
        let source_str = source.display().to_string();
        let dest_str = dest.display().to_string();
        let other_str = other.display().to_string();
        let engine = engine_at(&source_str);
        let parent = engine
            .create_session_with(CreateSessionInput {
                location: Some(serde_json::json!({"directory": source_str})),
                ..Default::default()
            })
            .unwrap();
        let parent_id = parent["id"].as_str().unwrap().to_string();
        let child = engine
            .create_session_with(CreateSessionInput {
                parent_id: Some(parent_id.clone()),
                ..Default::default()
            })
            .unwrap();
        let child_id = child["id"].as_str().unwrap().to_string();
        let outsider = engine
            .create_session_with(CreateSessionInput {
                parent_id: Some(parent_id.clone()),
                ..Default::default()
            })
            .unwrap();
        let outsider_id = outsider["id"].as_str().unwrap().to_string();
        {
            let mut guard = engine.sessions.lock().unwrap();
            let state = guard.get_mut(&outsider_id).unwrap();
            state.info["location"] = serde_json::json!({"directory": other_str});
            state.info["directory"] = serde_json::json!(other_str);
        }

        let outsider_item = engine.enqueue(&outsider_id, "user", serde_json::json!({"text": "stay"}), "queue");
        for kind in ["user", "synthetic", "compaction", "move"] {
            engine.enqueue(&parent_id, kind, serde_json::json!({"text": "pending"}), "queue");
        }
        engine.enqueue(&child_id, "synthetic", serde_json::json!({"text": "child pending"}), "steer");
        assert_eq!(engine.list_inbox(&parent_id).len(), 4);
        assert_eq!(engine.list_inbox(&child_id).len(), 1);

        // Failed move (missing destination): error, queues intact.
        let missing = root.join("missing").display().to_string();
        let err = engine.move_session(&parent_id, missing).unwrap_err();
        assert!(matches!(&err, SessionError::DirMissing(_)), "err={err:?}");
        assert_eq!(engine.list_inbox(&parent_id).len(), 4);
        assert_eq!(location_of(&engine, &parent_id), source_str);

        engine.move_session(&parent_id, dest_str.clone()).unwrap();
        assert!(engine.list_inbox(&parent_id).is_empty());
        assert!(engine.list_inbox(&child_id).is_empty());
        assert_eq!(engine.get_inbox(&outsider_id, &outsider_item.id), Some(outsider_item));
        assert_eq!(location_of(&engine, &parent_id), dest_str);
        assert_eq!(location_of(&engine, &child_id), dest_str);
        assert_eq!(location_of(&engine, &outsider_id), other_str);
        std::fs::remove_dir_all(&root).ok();
    }

    /// Store a message in both the DB and the in-memory session (which
    /// must already exist in memory, e.g. via `create_session`).
    fn push_stored(engine: &Engine, id: &str, msg: Value) {
        engine.db.insert_message(id, &msg).unwrap();
        engine.sessions.lock().unwrap().get_mut(id).unwrap().messages.push(msg);
    }

    fn created_id(engine: &Engine) -> String {
        let info = engine
            .create_session_with(CreateSessionInput {
                title: Some("usage test".to_string()),
                ..Default::default()
            })
            .expect("test session create (no parent, uncapped DB)");
        info["id"].as_str().unwrap().to_string()
    }

    /// Cap the in-memory DB at its current page count (upstream
    /// defect-response leg-1 trick): writes needing growth then fail
    /// with `SQLITE_FULL`. Callers use oversized values so the write
    /// really needs new overflow pages.
    fn cap_db_at_current_size(engine: &Engine) {
        let conn = engine.db.conn.lock().unwrap();
        let pages: i64 = conn.query_row("PRAGMA page_count", [], |r| r.get(0)).unwrap();
        conn.execute_batch(&format!("PRAGMA max_page_count = {pages}")).unwrap();
    }

    #[test]
    fn storage_permanent_error_maps_only_permanent() {
        // Permanent texts (r43 set incl. the r28-2 FULL leg).
        for text in [
            "database or disk is full",
            "attempt to write a readonly database",
            "database disk image is malformed",
            "file is not a database",
            "unable to open database file",
        ] {
            assert!(
                matches!(
                    storage_permanent_error(&anyhow::anyhow!("persist session: {text}")),
                    Some(SessionError::Storage(_))
                ),
                "{text}"
            );
        }
        // Transient + other texts never propagate from sync sites.
        for text in [
            "database is locked",
            "database table is locked",
            "disk I/O error",
            "session not found",
        ] {
            assert!(storage_permanent_error(&anyhow::anyhow!("{text}")).is_none(), "{text}");
        }
        // Real SQLITE_READONLY (8) via query_only: typed walk, and
        // the mapped HTTP body is the upstream storage message.
        let conn = rusqlite::Connection::open_in_memory().unwrap();
        conn.execute_batch("CREATE TABLE t (x TEXT); PRAGMA query_only = ON;").unwrap();
        let err = anyhow::Error::new(conn.execute("INSERT INTO t VALUES ('x')", []).unwrap_err());
        let mapped = storage_permanent_error(&err).unwrap();
        match &mapped {
            SessionError::Storage(m) => {
                assert_eq!(crate::types::db_error_body(m)["message"], "Storage is read-only", "{m}");
            }
            other => panic!("expected Storage, got {other:?}"),
        }
    }

    /// r43: synchronous create under a *permanent* non-FULL failure
    /// (SQLITE_READONLY via `query_only`) propagates `Storage`
    /// exactly like the r28-2 FULL leg, leaving no RAM session.
    #[test]
    fn storage_readonly_create_propagates() {
        let engine = engine_at(".");
        engine.db.conn.lock().unwrap().execute_batch("PRAGMA query_only = ON;").unwrap();
        let err = engine
            .create_session_with(CreateSessionInput {
                title: Some("readonly create".to_string()),
                ..Default::default()
            })
            .unwrap_err();
        match &err {
            SessionError::Storage(m) => {
                assert_eq!(crate::types::db_error_body(m)["message"], "Storage is read-only", "{m}");
            }
            other => panic!("expected Storage, got {other:?}"),
        }
        assert!(engine.list().is_empty());
    }

    /// r43 pin (r28-2/r33 decision): `record_event` never
    /// propagates — under a capped (FULL) DB it returns normally
    /// and persists no event row, so callers that already committed
    /// their primary write are never 500'd by the auxiliary
    /// projection. The failure line is built by
    /// `format_record_event_failure` (code/class/message-class,
    /// no payload by construction: the formatter never sees `data`).
    #[test]
    fn record_event_failure_never_propagates() {
        let engine = engine_at(".");
        let id = created_id(&engine);
        cap_db_at_current_size(&engine);
        // Must return normally (no Result to unwrap; a panic or
        // propagation would fail this test) despite the FULL cap.
        // Oversized payload, matching the other r28-2 FULL tests,
        // so the insert genuinely needs new pages and fails.
        engine.record_event(
            &id,
            "session.record_event_pin",
            &serde_json::json!({"secret": format!("hunter2-payload-{}", "x".repeat(200_000))}),
        );
        let conn = engine.db.conn.lock().unwrap();
        let rows: i64 = conn
            .query_row("SELECT COUNT(*) FROM events WHERE type = 'session.record_event_pin'", [], |r| {
                r.get(0)
            })
            .unwrap();
        assert_eq!(rows, 0, "capped insert_event must persist nothing");
        drop(conn);

        // Formatter pin: code/class/message-class present, and the
        // signature itself carries no payload slot to leak.
        let line = format_record_event_failure("session.record_event_pin", &id, Some(13));
        assert!(line.contains("storage_code=Some(13)"), "{line}");
        assert!(line.contains("class=permanent"), "{line}");
        assert!(line.contains("storage_message=Storage is full"), "{line}");
        assert!(line.contains(&id), "{line}");
        assert!(!line.contains("hunter2"), "{line}");
        let transient = format_record_event_failure("session.x", "ses_1", Some(5));
        assert!(transient.contains("class=transient"), "{transient}");
        assert!(
            transient.contains("storage_message=Storage is in use by another process"),
            "{transient}"
        );
        let other = format_record_event_failure("session.x", "ses_1", None);
        assert!(other.contains("class=other"), "{other}");
    }

    /// r43: the supervised detached-prompt wrapper passes
    /// non-panic results through (here: the missing-session error)
    /// and always clears `running`; the panic log line carries the
    /// session id only. (The panic leg itself needs a panicking
    /// provider seam to trigger end-to-end; it is the same
    /// `catch_unwind` pattern `main`'s defect middleware pins.)
    #[tokio::test]
    async fn run_prompt_supervised_passthrough_clears_running() {
        let engine = engine_at(".");
        engine.record_event("ses_missing", "session.x", &serde_json::json!({}));
        let err = engine
            .run_prompt_supervised("ses_missing", "hi".to_string(), Vec::new(), Vec::new())
            .await
            .unwrap_err();
        assert!(format!("{err:#}").contains("session not found"), "{err:#}");
        assert!(!engine.is_running("ses_missing"));
        let line = format_run_prompt_panic_log_line("ses_1");
        assert_eq!(line, "run_prompt panicked session=ses_1");
    }

    /// Mutex-poison sweep (r33 §1.2): a panic while holding
    /// `sessions` must not cascade — `lock_unpoisoned` recovers the
    /// guard and engine reads keep working afterwards.
    #[test]
    fn lock_unpoisoned_recovers_poisoned_sessions_mutex() {
        let engine = engine_at(".");
        let id = created_id(&engine);
        let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            let _guard = engine.sessions.lock().unwrap();
            panic!("poison the sessions mutex on purpose");
        }));
        assert!(lock_unpoisoned(&engine.sessions).contains_key(&id));
        assert!(engine.get(&id).is_some(), "engine reads survive a poisoned sessions mutex");
    }

    /// r28-2: synchronous create under SQLITE_FULL propagates
    /// `SessionError::Storage` (handler maps it via `db_error_body`
    /// to the 500 `UnknownError`/"Storage is full" shape) and leaves
    /// no session in RAM or DB.
    #[test]
    fn storage_full_create_propagates() {
        let engine = engine_at(".");
        cap_db_at_current_size(&engine);
        let err = engine
            .create_session_with(CreateSessionInput {
                title: Some("x".repeat(200_000)),
                ..Default::default()
            })
            .unwrap_err();
        match &err {
            SessionError::Storage(m) => {
                assert!(m.contains("database or disk is full"), "{m}");
                let body = crate::types::db_error_body(m);
                assert_eq!(body["_tag"], "UnknownError");
                assert_eq!(body["message"], "Storage is full");
                let r = body["ref"].as_str().unwrap();
                assert_eq!(r.len(), 12, "{r}");
                assert!(
                    r.starts_with("err_") && r[4..].chars().all(|c| c.is_ascii_hexdigit() && !c.is_ascii_uppercase()),
                    "{r}"
                );
            }
            other => panic!("expected Storage, got {other:?}"),
        }
        assert!(engine.list().is_empty());
    }

    /// r28-2: synchronous patch under SQLITE_FULL propagates
    /// `Storage` (previously collapsed to `NotFound`/404 via
    /// `update_info`'s error mapping).
    #[test]
    fn storage_full_patch_propagates_not_notfound() {
        let engine = engine_at(".");
        let id = created_id(&engine);
        cap_db_at_current_size(&engine);
        let err = engine
            .patch_session(&id, &serde_json::json!({"metadata": {"blob": "x".repeat(200_000)}}))
            .unwrap_err();
        assert!(matches!(err, SessionError::Storage(_)), "{err:?}");
    }

    /// r28-2: checked prompt enqueue under SQLITE_FULL propagates
    /// and queues nothing (the HTTP prompt handler turns this into
    /// the leg-1 500).
    #[test]
    fn storage_full_enqueue_checked_propagates() {
        let engine = engine_at(".");
        let id = created_id(&engine);
        cap_db_at_current_size(&engine);
        let err = engine
            .enqueue_with_id_checked(&id, "msg_full", "user", serde_json::json!({"text": "x".repeat(200_000)}), "steer")
            .unwrap_err();
        assert!(matches!(err, SessionError::Storage(_)), "{err:?}");
        assert!(engine.list_inbox(&id).is_empty());
    }

    /// r28-2: async `push_message` under SQLITE_FULL keeps the
    /// message in RAM but annotates its `error` with the storage
    /// failure; the checked form propagates and keeps nothing. A
    /// pre-existing provider `error` is not overwritten.
    #[test]
    fn storage_full_push_message_annotates_async_copy() {
        let engine = engine_at(".");
        let id = created_id(&engine);
        cap_db_at_current_size(&engine);
        let big = "x".repeat(200_000);
        let checked_msg = serde_json::json!({"id": "msg_checked", "sessionID": id, "role": "assistant", "type": "assistant", "content": [{"type": "text", "text": big}]});
        let err = engine.push_message_checked(&id, checked_msg).unwrap_err();
        assert!(matches!(err, SessionError::Storage(_)), "{err:?}");
        assert!(engine.messages(&id).is_empty());

        engine.push_message(
            &id,
            serde_json::json!({"id": "msg_async", "sessionID": id, "role": "user", "type": "user", "content": [{"type": "text", "text": big}]}),
        );
        let msgs = engine.messages(&id);
        let stored = msgs
            .iter()
            .find(|m| m.get("id").and_then(|v| v.as_str()) == Some("msg_async"))
            .expect("async copy kept");
        assert_eq!(
            stored.pointer("/error/message").and_then(|v| v.as_str()),
            Some("Storage is full"),
            "{stored}"
        );

        engine.push_message(
            &id,
            serde_json::json!({"id": "msg_provider", "sessionID": id, "role": "assistant", "type": "assistant", "error": {"type": "error", "message": "provider boom"}, "content": [{"type": "text", "text": big}]}),
        );
        let msgs = engine.messages(&id);
        let stored = msgs
            .iter()
            .find(|m| m.get("id").and_then(|v| v.as_str()) == Some("msg_provider"))
            .expect("provider copy kept");
        assert_eq!(
            stored.pointer("/error/message").and_then(|v| v.as_str()),
            Some("provider boom"),
            "{stored}"
        );
    }

    /// r28-2: staging a revert whose boundary needs new pages under
    /// SQLITE_FULL propagates `Storage` through `set_revert_state`.
    #[test]
    fn storage_full_stage_revert_propagates() {
        let engine = engine_at(".");
        let id = created_id(&engine);
        let huge_id = format!("msg_{}", "y".repeat(100_000));
        engine
            .db
            .insert_message(
                &id,
                &serde_json::json!({"id": huge_id, "sessionID": id, "role": "user", "type": "user", "content": []}),
            )
            .unwrap();
        engine.ensure_loaded(&id, &engine.get(&id).unwrap());
        cap_db_at_current_size(&engine);
        let err = engine.stage_revert(&id, &huge_id).unwrap_err();
        assert!(matches!(err, SessionError::Storage(_)), "{err:?}");
    }

    /// `context_usage` returns exactly the required
    /// `SessionContextUsage.Info` fields, estimates tokens at
    /// chars/4 over the active epoch, and takes step/cache counts
    /// from the stored provider tokens.
    #[test]
    fn context_usage_estimates_active_epoch_and_matches_spec_shape() {
        let engine = engine_at(".");
        let id = created_id(&engine);
        push_stored(
            &engine,
            &id,
            serde_json::json!({"id":"msg_u1","sessionID":id,"role":"user","type":"user","text":"12345678","content":[{"type":"text","text":"12345678"}]}),
        );
        push_stored(
            &engine,
            &id,
            serde_json::json!({"id":"msg_a1","sessionID":id,"role":"assistant","type":"assistant","agent":"build","model":{"providerID":"test","id":"test"},"content":[{"type":"text","text":"abcd"}],"tokens":{"input":100,"output":5,"reasoning":2,"cache":{"read":3,"write":4}}}),
        );

        let usage = engine.context_usage(&id);
        // Exact SessionContextUsage.Info required field set, no extras.
        let mut keys: Vec<&str> = usage.as_object().unwrap().keys().map(|k| k.as_str()).collect();
        keys.sort_unstable();
        assert_eq!(
            keys,
            [
                "buckets",
                "cache",
                "compacted",
                "compactionCount",
                "estimatedTotal",
                "media",
                "prompt",
                "sessionID",
                "steps",
                "throughSeq",
                "window"
            ]
        );
        assert_eq!(usage["sessionID"], serde_json::json!(id));
        assert_eq!(usage["throughSeq"], serde_json::json!(2));
        assert_eq!(usage["compacted"], serde_json::json!(false));
        assert_eq!(usage["compactionCount"], serde_json::json!(0));
        assert_eq!(usage["prompt"]["source"], serde_json::json!("estimated"));
        assert_eq!(usage["prompt"]["tools"].as_array().unwrap().len(), tools::tool_defs().len());

        // 8 chars -> 2 tokens, 4 chars -> 1 token (ceil(chars/4)).
        let buckets = usage["buckets"].as_array().unwrap();
        assert_eq!(buckets.len(), 1);
        assert_eq!(buckets[0]["id"], serde_json::json!("chat"));
        assert_eq!(buckets[0]["tokens"], serde_json::json!(3));
        assert_eq!(buckets[0]["count"], serde_json::json!(2));
        let items = buckets[0]["items"].as_array().unwrap();
        assert_eq!(items[0]["tokens"], serde_json::json!(2));
        assert_eq!(items[0]["chars"], serde_json::json!(8));
        assert_eq!(items[0]["ref"]["messageID"], serde_json::json!("msg_u1"));
        assert_eq!(items[1]["tokens"], serde_json::json!(1));

        // One assistant step, provider counts taken verbatim, prompt =
        // cumulative epoch estimate up to and including that message.
        let steps = usage["steps"].as_array().unwrap();
        assert_eq!(steps.len(), 1);
        assert_eq!(steps[0]["seq"], serde_json::json!(1));
        assert_eq!(steps[0]["messageID"], serde_json::json!("msg_a1"));
        assert_eq!(steps[0]["prompt"], serde_json::json!(3));
        assert_eq!(steps[0]["delta"], serde_json::json!(3));
        assert_eq!(steps[0]["input"], serde_json::json!(100));
        assert_eq!(steps[0]["output"], serde_json::json!(5));
        assert_eq!(steps[0]["reasoning"], serde_json::json!(2));
        assert_eq!(steps[0]["cacheRead"], serde_json::json!(3));
        assert_eq!(steps[0]["cacheWrite"], serde_json::json!(4));

        assert_eq!(usage["cache"]["session"]["input"], serde_json::json!(100));
        assert_eq!(usage["cache"]["last"]["cacheWrite"], serde_json::json!(4));
        assert_eq!(usage["cache"]["misses"], serde_json::json!(0));
        assert_eq!(usage["media"], serde_json::json!({"count": 0, "bytes": 0}));
        // measured == estimatedTotal == prompt estimate + epoch (3).
        assert_eq!(usage["window"]["measured"], usage["estimatedTotal"]);
        assert!(usage["estimatedTotal"].as_u64().unwrap() >= 3);
        assert_eq!(usage["window"]["lastOutput"], serde_json::json!(5));
        assert_eq!(usage["window"]["lastReasoning"], serde_json::json!(2));
        // No registered model in this fixture: limit stays honestly 0.
        assert_eq!(usage["window"]["limit"], serde_json::json!(0));
    }

    /// After a completed compaction, usage and context cover only the
    /// active epoch starting at the compaction message; a pre-compaction
    /// assistant step disappears, `compacted`/`compactionCount` report it.
    #[test]
    fn context_usage_starts_new_epoch_at_compaction() {
        let engine = engine_with_fixture();
        let usage = engine.context_usage("ses_test");
        assert_eq!(usage["throughSeq"], serde_json::json!(9));
        assert_eq!(usage["compacted"], serde_json::json!(true));
        assert_eq!(usage["compactionCount"], serde_json::json!(1));
        // Epoch: compaction summary (20 chars -> 5), system text (20 -> 5),
        // "Third request" (13 -> 4), "Fourth request" (14 -> 4), idle (0).
        assert_eq!(usage["steps"].as_array().unwrap().len(), 0);
        let by_id: std::collections::HashMap<&str, &Value> = usage["buckets"]
            .as_array()
            .unwrap()
            .iter()
            .map(|b| (b["id"].as_str().unwrap(), b))
            .collect();
        assert_eq!(by_id["compaction"]["tokens"], serde_json::json!(5));
        assert_eq!(by_id["baseline"]["tokens"], serde_json::json!(5));
        assert_eq!(by_id["chat"]["tokens"], serde_json::json!(8));
        assert_eq!(by_id["chat"]["count"], serde_json::json!(3));

        let context = engine.context_messages("ses_test");
        assert_eq!(context.len(), 5);
        assert_eq!(context[0]["id"], serde_json::json!("msg_compaction"));

        // Unknown session: same shape, zeroed message-derived fields.
        let unknown = engine.context_usage("ses_nope");
        assert_eq!(unknown["sessionID"], serde_json::json!("ses_nope"));
        assert_eq!(unknown["throughSeq"], serde_json::json!(0));
        assert_eq!(unknown["buckets"].as_array().unwrap().len(), 0);
        assert_eq!(unknown["steps"].as_array().unwrap().len(), 0);
    }

    /// `compact` stores a completed manual compaction message whose
    /// summary is the first user text truncated to 500 chars, becomes
    /// the active-context boundary, and 404s (NotFound) when missing.
    #[test]
    fn compact_stores_truncated_first_user_text() {
        let engine = engine_at(".");
        let id = created_id(&engine);
        // An assistant message first: the summary must come from the
        // first *user* message, not the first message overall.
        push_stored(
            &engine,
            &id,
            serde_json::json!({"id":"msg_pre","sessionID":id,"role":"assistant","type":"assistant","content":[{"type":"text","text":"early answer"}]}),
        );
        let long = "a".repeat(600);
        push_stored(
            &engine,
            &id,
            serde_json::json!({"id":"msg_long","sessionID":id,"role":"user","type":"user","text":long,"content":[{"type":"text","text":long}]}),
        );

        let msg = engine.compact(&id).unwrap();
        assert_eq!(msg["type"], serde_json::json!("compaction"));
        assert_eq!(msg["status"], serde_json::json!("completed"));
        assert_eq!(msg["reason"], serde_json::json!("manual"));
        assert_eq!(msg["sessionID"], serde_json::json!(id));
        assert!(msg["id"].as_str().unwrap().starts_with("msg_"));
        let summary = msg["summary"].as_str().unwrap();
        assert_eq!(summary.chars().count(), 500);
        assert!(summary.chars().all(|c| c == 'a'));
        assert_eq!(msg["tokens"]["cache"], serde_json::json!({"read": 0, "write": 0}));

        // Stored: visible in memory, in the DB, and via the type filter.
        let stored = engine.messages(&id);
        assert_eq!(stored.last().unwrap(), &msg);
        let persisted = engine.db.list_messages(&id).unwrap();
        assert!(persisted.iter().any(|m| m == &msg));
        let (page, _, _) = engine.list_messages_page(&id, Some("compaction".to_string()), 50, None).unwrap();
        assert_eq!(page, vec![msg.clone()]);

        // The compaction message starts the new active context.
        let context = engine.context_messages(&id);
        assert_eq!(context, vec![msg]);

        let err = engine.compact("ses_nope").unwrap_err();
        assert!(matches!(&err, SessionError::NotFound(mid) if mid == "ses_nope"), "err={err:?}");
    }

    /// `diff_turns` reconstructs per-file entries from recorded
    /// write/edit tool inputs only, and is honestly empty otherwise.
    #[test]
    fn diff_turns_reconstructs_from_recorded_tool_inputs() {
        let engine = engine_at(".");
        let id = created_id(&engine);
        assert_eq!(engine.diff_turns(&id), Vec::<Value>::new());
        assert_eq!(engine.diff_turns("ses_nope"), Vec::<Value>::new());

        push_stored(
            &engine,
            &id,
            serde_json::json!({"id":"msg_w","sessionID":id,"role":"assistant","type":"assistant","content":[{"type":"tool","id":"call_1","name":"write","input":{"filePath":"a.txt","content":"l1\nl2"}}]}),
        );
        push_stored(
            &engine,
            &id,
            serde_json::json!({"id":"msg_e","sessionID":id,"role":"assistant","type":"assistant","content":[{"type":"tool","id":"call_2","name":"edit","input":{"filePath":"a.txt","oldString":"l1","newString":"x\ny"}},{"type":"tool","id":"call_3","name":"read","input":{"filePath":"a.txt"}}]}),
        );
        let diffs = engine.diff_turns(&id);
        assert_eq!(diffs.len(), 1);
        // Exact FileDiff.Info field set.
        let mut keys: Vec<&str> = diffs[0].as_object().unwrap().keys().map(|k| k.as_str()).collect();
        keys.sort_unstable();
        assert_eq!(keys, ["additions", "deletions", "file", "patch", "status"]);
        assert_eq!(diffs[0]["file"], serde_json::json!("a.txt"));
        assert_eq!(diffs[0]["additions"], serde_json::json!(4));
        assert_eq!(diffs[0]["deletions"], serde_json::json!(1));
        assert_eq!(diffs[0]["status"], serde_json::json!("modified"));
        let patch = diffs[0]["patch"].as_str().unwrap();
        assert!(patch.starts_with("--- a.txt\n+++ a.txt\n"));
        assert!(patch.contains("+l1\n+l2\n-l1\n+x\n+y\n"), "patch={patch:?}");
    }

    /// Two turns touching the same file `a.txt` (turn 2 also writes
    /// `b.txt`), stored in durable order for the diff tests below.
    fn engine_with_two_turn_file_edits() -> (Engine, String) {
        let engine = engine_at(".");
        let id = created_id(&engine);
        push_stored(
            &engine,
            &id,
            serde_json::json!({"id":"msg_u1","sessionID":id,"role":"user","type":"user","text":"first"}),
        );
        push_stored(
            &engine,
            &id,
            serde_json::json!({"id":"msg_aw","sessionID":id,"role":"assistant","type":"assistant","content":[{"type":"tool","id":"call_1","name":"write","input":{"filePath":"a.txt","content":"one\ntwo\n"}}]}),
        );
        push_stored(
            &engine,
            &id,
            serde_json::json!({"id":"msg_ae1","sessionID":id,"role":"assistant","type":"assistant","content":[{"type":"tool","id":"call_2","name":"edit","input":{"filePath":"a.txt","oldString":"two","newString":"2"}}]}),
        );
        push_stored(
            &engine,
            &id,
            serde_json::json!({"id":"msg_u2","sessionID":id,"role":"user","type":"user","text":"second"}),
        );
        push_stored(
            &engine,
            &id,
            serde_json::json!({"id":"msg_ae2","sessionID":id,"role":"assistant","type":"assistant","content":[{"type":"tool","id":"call_3","name":"edit","input":{"filePath":"a.txt","oldString":"one","newString":"uno"}},{"type":"tool","id":"call_4","name":"write","input":{"filePath":"b.txt","content":"new\n"}}]}),
        );
        push_stored(
            &engine,
            &id,
            serde_json::json!({"id":"msg_ae3","sessionID":id,"role":"assistant","type":"assistant","content":[{"type":"tool","id":"call_5","name":"edit","input":{"filePath":"a.txt","oldString":"2","newString":"2\nthree"}}]}),
        );
        (engine, id)
    }

    /// `diff_for_turn` groups only the turn's own write/edit calls:
    /// two turns editing the same file yield isolated per-turn
    /// entries (stats and patch), with `before` seeded from the
    /// content reconstructed at the turn boundary.
    #[test]
    fn diff_for_turn_isolates_consecutive_turns_editing_same_file() {
        let (engine, id) = engine_with_two_turn_file_edits();

        let first = engine.diff_for_turn(&id, "msg_u1");
        assert_eq!(first.len(), 1, "first={first:?}");
        // Exact {file, before, after, patch, additions, deletions} set.
        let mut keys: Vec<&str> = first[0].as_object().unwrap().keys().map(|k| k.as_str()).collect();
        keys.sort_unstable();
        assert_eq!(keys, ["additions", "after", "before", "deletions", "file", "patch"]);
        assert_eq!(first[0]["file"], serde_json::json!("a.txt"));
        assert_eq!(first[0]["before"], serde_json::json!(""));
        assert_eq!(first[0]["after"], serde_json::json!("one\n2\n"));
        assert_eq!(first[0]["additions"], serde_json::json!(3));
        assert_eq!(first[0]["deletions"], serde_json::json!(1));
        assert_eq!(first[0]["patch"], serde_json::json!("--- a.txt\n+++ a.txt\n+one\n+two\n-two\n+2\n"));

        let second = engine.diff_for_turn(&id, "msg_u2");
        assert_eq!(second.len(), 2, "second={second:?}");
        assert_eq!(second[0]["file"], serde_json::json!("a.txt"));
        assert_eq!(second[0]["before"], serde_json::json!("one\n2\n"));
        assert_eq!(second[0]["after"], serde_json::json!("uno\n2\nthree\n"));
        assert_eq!(second[0]["additions"], serde_json::json!(3));
        assert_eq!(second[0]["deletions"], serde_json::json!(2));
        assert_eq!(
            second[0]["patch"],
            serde_json::json!("--- a.txt\n+++ a.txt\n-one\n+uno\n-2\n+2\n+three\n")
        );
        assert_eq!(second[1]["file"], serde_json::json!("b.txt"));
        assert_eq!(second[1]["before"], serde_json::json!(""));
        assert_eq!(second[1]["after"], serde_json::json!("new\n"));
        assert_eq!(second[1]["additions"], serde_json::json!(1));
        assert_eq!(second[1]["deletions"], serde_json::json!(0));

        // Isolation is per-turn only: the whole-session aggregation
        // still sums both turns.
        let whole = engine.diff_turns(&id);
        assert_eq!(whole.len(), 2);
        assert_eq!(whole[0]["additions"], serde_json::json!(6));
        assert_eq!(whole[0]["deletions"], serde_json::json!(3));
        assert_eq!(whole[0]["status"], serde_json::json!("modified"));

        // Unknown ids, non-user anchors and unknown sessions are empty.
        assert_eq!(engine.diff_for_turn(&id, "msg_nope"), Vec::<Value>::new());
        assert_eq!(engine.diff_for_turn(&id, "msg_aw"), Vec::<Value>::new());
        assert_eq!(engine.diff_for_turn("ses_nope", "msg_u1"), Vec::<Value>::new());
    }

    /// `diff_since` cuts on the durable rowid (exclusive): seeding
    /// replays the rows at or before the cut, the window runs to
    /// the end of the session.
    #[test]
    fn diff_since_cuts_on_durable_rowid() {
        let (engine, id) = engine_with_two_turn_file_edits();
        let rowid = |mid: &str| engine.db.message_rowid_by_id(&id, mid).unwrap().unwrap();

        // From the first user message: every recorded call, as in
        // `diff_turns` but in the {before, after} entry shape.
        let since_first = engine.diff_since(&id, rowid("msg_u1"));
        assert_eq!(since_first.len(), 2, "since_first={since_first:?}");
        assert_eq!(since_first[0]["before"], serde_json::json!(""));
        assert_eq!(since_first[0]["after"], serde_json::json!("uno\n2\nthree\n"));
        assert_eq!(since_first[0]["additions"], serde_json::json!(6));
        assert_eq!(since_first[0]["deletions"], serde_json::json!(3));
        assert_eq!(engine.diff_since(&id, 0), since_first);

        // From the queued write onward: `before` is seeded by it.
        let since_write = engine.diff_since(&id, rowid("msg_aw"));
        assert_eq!(since_write[0]["before"], serde_json::json!("one\ntwo\n"));
        assert_eq!(since_write[0]["after"], serde_json::json!("uno\n2\nthree\n"));
        assert_eq!(since_write[0]["additions"], serde_json::json!(4));
        assert_eq!(since_write[0]["deletions"], serde_json::json!(3));

        // From the second user message the rowid window is exactly
        // the second turn.
        assert_eq!(engine.diff_since(&id, rowid("msg_u2")), engine.diff_for_turn(&id, "msg_u2"));

        assert_eq!(engine.diff_since(&id, i64::MAX), Vec::<Value>::new());
        assert_eq!(engine.diff_since("ses_nope", 0), Vec::<Value>::new());
    }

    /// With no prior recorded write, an edit's fragments are the
    /// reconstructed before/after; a `replaceAll` edit against a
    /// known write replaces every occurrence.
    #[test]
    fn diff_for_turn_edit_fragments_and_replace_all() {
        let engine = engine_at(".");
        let id = created_id(&engine);
        push_stored(
            &engine,
            &id,
            serde_json::json!({"id":"msg_u1","sessionID":id,"role":"user","type":"user","text":"edit only"}),
        );
        push_stored(
            &engine,
            &id,
            serde_json::json!({"id":"msg_a1","sessionID":id,"role":"assistant","type":"assistant","content":[{"type":"tool","id":"call_1","name":"edit","input":{"filePath":"c.txt","oldString":"alpha","newString":"beta\ngamma"}}]}),
        );
        let diffs = engine.diff_for_turn(&id, "msg_u1");
        assert_eq!(diffs.len(), 1);
        assert_eq!(diffs[0]["before"], serde_json::json!("alpha"));
        assert_eq!(diffs[0]["after"], serde_json::json!("beta\ngamma"));
        assert_eq!(diffs[0]["additions"], serde_json::json!(2));
        assert_eq!(diffs[0]["deletions"], serde_json::json!(1));
        assert_eq!(
            diffs[0]["patch"],
            serde_json::json!("--- c.txt\n+++ c.txt\n-alpha\n+beta\n+gamma\n")
        );

        let engine = engine_at(".");
        let id = created_id(&engine);
        push_stored(
            &engine,
            &id,
            serde_json::json!({"id":"msg_u1","sessionID":id,"role":"user","type":"user","text":"replace all"}),
        );
        push_stored(
            &engine,
            &id,
            serde_json::json!({"id":"msg_aw","sessionID":id,"role":"assistant","type":"assistant","content":[{"type":"tool","id":"call_1","name":"write","input":{"filePath":"d.txt","content":"x x\n"}}]}),
        );
        push_stored(
            &engine,
            &id,
            serde_json::json!({"id":"msg_ae","sessionID":id,"role":"assistant","type":"assistant","content":[{"type":"tool","id":"call_2","name":"edit","input":{"filePath":"d.txt","oldString":"x","newString":"y","replaceAll":true}}]}),
        );
        let diffs = engine.diff_for_turn(&id, "msg_u1");
        assert_eq!(diffs.len(), 1);
        assert_eq!(diffs[0]["before"], serde_json::json!(""));
        assert_eq!(diffs[0]["after"], serde_json::json!("y y\n"));
        assert_eq!(diffs[0]["additions"], serde_json::json!(2));
        assert_eq!(diffs[0]["deletions"], serde_json::json!(1));
    }

    /// `session_turn_diff` validation mirrors upstream
    /// `SessionDiff.turn` + the `session.diff` handler mapping:
    /// session checked first (404 `SessionNotFoundError`), unknown
    /// `from`/`to` 404 `MessageNotFoundError`, non-user `from`/`to`
    /// 400 `InvalidRequestError{field}` (the server test asserts
    /// `{_tag: "InvalidRequestError", field: "from"}` for an
    /// assistant `from`), and a backward `to` 400 with `field:
    /// "to"`.
    #[test]
    fn session_turn_diff_validation_and_error_wire_shapes() {
        let (engine, id) = engine_with_two_turn_file_edits();

        // Unknown session wins over message resolution.
        let err = engine.session_turn_diff("ses_nope", Some("msg_nope"), None, None).unwrap_err();
        assert_eq!(err, SessionDiffError::SessionNotFound("ses_nope".to_string()));
        assert_eq!(err.http_status(), 404);
        assert_eq!(
            err.to_wire(),
            serde_json::json!({"_tag": "SessionNotFoundError", "sessionID": "ses_nope", "message": "Session not found: ses_nope"})
        );

        // Unknown `from` (and `to`): 404 MessageNotFoundError.
        let err = engine.session_turn_diff(&id, Some("msg_nope"), None, None).unwrap_err();
        assert_eq!(
            err,
            SessionDiffError::MessageNotFound {
                session_id: id.clone(),
                message_id: "msg_nope".to_string(),
            }
        );
        assert_eq!(err.http_status(), 404);
        assert_eq!(
            err.to_wire(),
            serde_json::json!({"_tag": "MessageNotFoundError", "sessionID": id.clone(), "messageID": "msg_nope", "message": "Message not found: msg_nope"})
        );
        let err = engine.session_turn_diff(&id, Some("msg_u1"), Some("msg_nope"), None).unwrap_err();
        assert!(
            matches!(&err, SessionDiffError::MessageNotFound { message_id, .. } if message_id == "msg_nope"),
            "err={err:?}"
        );

        // Assistant (non-user) `from`/`to`: 400 InvalidRequestError with `field`.
        let err = engine.session_turn_diff(&id, Some("msg_aw"), None, None).unwrap_err();
        assert_eq!(
            err,
            SessionDiffError::TurnRange {
                field: "from",
                message: "Message msg_aw is not a user message".to_string(),
            }
        );
        assert_eq!(err.http_status(), 400);
        assert_eq!(
            err.to_wire(),
            serde_json::json!({"_tag": "InvalidRequestError", "message": "Message msg_aw is not a user message", "field": "from"})
        );
        let err = engine.session_turn_diff(&id, Some("msg_u1"), Some("msg_aw"), None).unwrap_err();
        assert!(matches!(&err, SessionDiffError::TurnRange { field: "to", .. }), "err={err:?}");
        assert_eq!(err.to_wire()["field"], serde_json::json!("to"));

        // Backward range (`to` precedes the `from` anchor): 400, field "to".
        let err = engine.session_turn_diff(&id, Some("msg_u2"), Some("msg_u1"), None).unwrap_err();
        assert_eq!(
            err,
            SessionDiffError::TurnRange {
                field: "to",
                message: "Message msg_u1 precedes msg_u2".to_string(),
            }
        );
        assert_eq!(err.http_status(), 400);
    }

    /// `session_turn_diff` ranges tool edits by turn (legacy
    /// next-user slicing when no `idle` markers exist, busy-period
    /// slicing when they do), defaults to the newest user turn,
    /// extends through `to`, and screens spec `FileDiff.Info` keys.
    #[test]
    fn session_turn_diff_ranges_tool_edits() {
        let (engine, id) = engine_with_two_turn_file_edits();
        let files = |diffs: &[Value]| {
            diffs
                .iter()
                .map(|d| {
                    (
                        d["file"].as_str().unwrap().to_string(),
                        d["additions"].as_u64().unwrap(),
                        d["deletions"].as_u64().unwrap(),
                        d["status"].as_str().unwrap().to_string(),
                    )
                })
                .collect::<Vec<_>>()
        };

        // No `from`: newest user's turn only, exact FileDiff.Info keys.
        let latest = engine.session_turn_diff(&id, None, None, None).unwrap();
        assert_eq!(
            files(&latest),
            vec![
                ("a.txt".to_string(), 3, 2, "modified".to_string()),
                ("b.txt".to_string(), 1, 0, "added".to_string()),
            ]
        );
        let mut keys: Vec<&str> = latest[0].as_object().unwrap().keys().map(|k| k.as_str()).collect();
        keys.sort_unstable();
        assert_eq!(keys, ["additions", "deletions", "file", "patch", "status"]);

        // `context` does not change the reconstructed changed-line patch.
        assert_eq!(engine.session_turn_diff(&id, None, None, Some(3)).unwrap(), latest);

        // First turn alone; its write creates `a.txt` (write+edit => modified).
        let first = engine.session_turn_diff(&id, Some("msg_u1"), None, None).unwrap();
        assert_eq!(files(&first), vec![("a.txt".to_string(), 3, 1, "modified".to_string())]);

        // `to` extends through the later turn: both turns' edits summed.
        let ranged = engine.session_turn_diff(&id, Some("msg_u1"), Some("msg_u2"), None).unwrap();
        assert_eq!(
            files(&ranged),
            vec![
                ("a.txt".to_string(), 6, 3, "modified".to_string()),
                ("b.txt".to_string(), 1, 0, "added".to_string()),
            ]
        );
        assert!(
            ranged[0]["patch"].as_str().unwrap().contains("-one\n+uno\n"),
            "patch={}",
            ranged[0]["patch"]
        );
    }

    /// A first-touch `write` overwriting a file known from before
    /// the range is `modified`, not `added`; a turn with no
    /// recorded file-changing call (prompt + text step, as in the
    /// server test's non-git session) diffs to `[]`.
    #[test]
    fn session_turn_diff_write_status_and_empty() {
        let engine = engine_at(".");
        let id = created_id(&engine);
        push_stored(
            &engine,
            &id,
            serde_json::json!({"id":"msg_u1","sessionID":id,"role":"user","type":"user","text":"create"}),
        );
        push_stored(
            &engine,
            &id,
            serde_json::json!({"id":"msg_a1","sessionID":id,"role":"assistant","type":"assistant","content":[{"type":"tool","id":"call_1","name":"write","input":{"filePath":"a.txt","content":"one\n"}}]}),
        );
        push_stored(
            &engine,
            &id,
            serde_json::json!({"id":"msg_u2","sessionID":id,"role":"user","type":"user","text":"overwrite"}),
        );
        push_stored(
            &engine,
            &id,
            serde_json::json!({"id":"msg_a2","sessionID":id,"role":"assistant","type":"assistant","content":[{"type":"tool","id":"call_2","name":"write","input":{"filePath":"a.txt","content":"two\n"}}]}),
        );
        let first = engine.session_turn_diff(&id, Some("msg_u1"), None, None).unwrap();
        assert_eq!(first[0]["status"], serde_json::json!("added"));
        let second = engine.session_turn_diff(&id, Some("msg_u2"), None, None).unwrap();
        assert_eq!(second[0]["status"], serde_json::json!("modified"));

        let engine = engine_at(".");
        let id = created_id(&engine);
        assert_eq!(engine.session_turn_diff(&id, None, None, None), Ok(Vec::<Value>::new()));
        push_stored(
            &engine,
            &id,
            serde_json::json!({"id":"msg_u1","sessionID":id,"role":"user","type":"user","text":"prompt"}),
        );
        push_stored(
            &engine,
            &id,
            serde_json::json!({"id":"msg_a1","sessionID":id,"role":"assistant","type":"assistant","content":[{"type":"text","text":"answer"}]}),
        );
        assert_eq!(
            engine.session_turn_diff(&id, Some("msg_u1"), None, Some(3)),
            Ok(Vec::<Value>::new())
        );
        assert_eq!(engine.session_turn_diff(&id, None, None, None), Ok(Vec::<Value>::new()));
    }

    /// With `idle` markers a turn is the whole busy period (steered
    /// prompts included); an earlier marker bounds a `from` range
    /// to its own period, and a `location-switched` message
    /// between the range's assistant steps is rejected.
    #[test]
    fn session_turn_diff_idle_busy_periods_and_location_span() {
        let engine = engine_at(".");
        let id = created_id(&engine);
        for msg in [
            serde_json::json!({"id":"msg_u1","sessionID":id,"role":"user","type":"user","text":"a"}),
            serde_json::json!({"id":"msg_a1","sessionID":id,"role":"assistant","type":"assistant","content":[{"type":"tool","id":"call_1","name":"write","input":{"filePath":"a.txt","content":"1\n"}}]}),
            serde_json::json!({"id":"msg_idle1","type":"idle","outcome":"succeeded","time":{"created":10}}),
            serde_json::json!({"id":"msg_u2","sessionID":id,"role":"user","type":"user","text":"b"}),
            serde_json::json!({"id":"msg_a2","sessionID":id,"role":"assistant","type":"assistant","content":[{"type":"tool","id":"call_2","name":"write","input":{"filePath":"b.txt","content":"2\n"}}]}),
            serde_json::json!({"id":"msg_u3","sessionID":id,"role":"user","type":"user","text":"steer"}),
            serde_json::json!({"id":"msg_a3","sessionID":id,"role":"assistant","type":"assistant","content":[{"type":"tool","id":"call_3","name":"edit","input":{"filePath":"b.txt","oldString":"2","newString":"two"}}]}),
            serde_json::json!({"id":"msg_idle2","type":"idle","outcome":"failed","time":{"created":20}}),
            serde_json::json!({"id":"msg_u4","sessionID":id,"role":"user","type":"user","text":"c"}),
            serde_json::json!({"id":"msg_a4","sessionID":id,"role":"assistant","type":"assistant","content":[{"type":"tool","id":"call_4","name":"write","input":{"filePath":"c.txt","content":"3\n"}}]}),
        ] {
            push_stored(&engine, &id, msg);
        }
        let names = |diffs: &[Value]| diffs.iter().map(|d| d["file"].as_str().unwrap().to_string()).collect::<Vec<_>>();

        // Steered `msg_u3` belongs to the busy period opened by `msg_u2`.
        let busy = engine.session_turn_diff(&id, Some("msg_u3"), None, None).unwrap();
        assert_eq!(names(&busy), vec!["b.txt".to_string()]);
        assert_eq!(
            (busy[0]["additions"].as_u64().unwrap(), busy[0]["deletions"].as_u64().unwrap()),
            (2, 1)
        );
        // Default anchor is the newest user message (`msg_u4`).
        assert_eq!(
            names(&engine.session_turn_diff(&id, None, None, None).unwrap()),
            vec!["c.txt".to_string()]
        );
        // First busy period stops at its idle marker.
        assert_eq!(
            names(&engine.session_turn_diff(&id, Some("msg_u1"), None, None).unwrap()),
            vec!["a.txt".to_string()]
        );
        // `to` extends from the `msg_u2` period through `msg_u4`'s turn.
        assert_eq!(
            names(&engine.session_turn_diff(&id, Some("msg_u2"), Some("msg_u4"), None).unwrap()),
            vec!["b.txt".to_string(), "c.txt".to_string()]
        );

        let engine = engine_at(".");
        let id = created_id(&engine);
        for msg in [
            serde_json::json!({"id":"msg_u1","sessionID":id,"role":"user","type":"user","text":"x"}),
            serde_json::json!({"id":"msg_a1","sessionID":id,"role":"assistant","type":"assistant","content":[{"type":"tool","id":"call_1","name":"write","input":{"filePath":"x.txt","content":"1\n"}}]}),
            serde_json::json!({"id":"msg_loc","type":"location-switched","location":{"directory":"/elsewhere"},"time":{"created":10}}),
            serde_json::json!({"id":"msg_a2","sessionID":id,"role":"assistant","type":"assistant","content":[{"type":"tool","id":"call_2","name":"edit","input":{"filePath":"x.txt","oldString":"1","newString":"2"}}]}),
        ] {
            push_stored(&engine, &id, msg);
        }
        let err = engine.session_turn_diff(&id, Some("msg_u1"), None, None).unwrap_err();
        assert_eq!(
            err,
            SessionDiffError::TurnRange {
                field: "to",
                message: "Turn range spans a location change".to_string(),
            }
        );
    }

    /// Inbox enqueue/list/get/patch/cancel: wire shape is exactly
    /// `Session.Inbox.Item`, ordering is oldest-first, unknown
    /// kind/delivery normalize to `user`/`steer`, and cancel/patch
    /// only succeed on still-pending items.
    #[test]
    fn inbox_enqueue_list_get_patch_cancel() {
        let engine = engine_at(".");
        let id = created_id(&engine);
        assert!(engine.list_inbox(&id).is_empty());
        assert!(engine.list_inbox("ses_nope").is_empty());
        assert_eq!(engine.get_inbox(&id, "msg_nope"), None);

        let first = engine.enqueue(&id, "user", serde_json::json!({"text": "queued hi"}), "queue");
        assert!(first.id.starts_with("msg_"), "id={}", first.id);
        assert_eq!(first.session_id, id);
        assert_eq!(first.kind, "user");
        assert_eq!(first.delivery, "queue");
        assert_eq!(first.payload, serde_json::json!({"text": "queued hi"}));
        assert!(first.time_created > 0);

        // Empty delivery defaults to steer (spec default).
        let second = engine.enqueue(&id, "synthetic", serde_json::json!({"text": "note"}), "");
        assert_eq!(second.delivery, "steer");
        // Unknown kind/delivery normalize instead of being stored verbatim.
        let third = engine.enqueue(&id, "bogus", serde_json::json!({"text": "x"}), "bogus");
        assert_eq!(third.kind, "user");
        assert_eq!(third.delivery, "steer");

        // Wire list: oldest first, exact Session.Inbox.Item field set.
        let wire = engine.list_inbox(&id);
        assert_eq!(wire.len(), 3);
        assert_eq!(
            wire.iter().map(|w| w["id"].as_str().unwrap().to_string()).collect::<Vec<_>>(),
            vec![first.id.clone(), second.id.clone(), third.id.clone()]
        );
        let mut keys: Vec<&str> = wire[0].as_object().unwrap().keys().map(|k| k.as_str()).collect();
        keys.sort_unstable();
        assert_eq!(keys, ["delivery", "id", "payload", "sessionID", "time", "type"]);
        assert_eq!(wire[0]["sessionID"], serde_json::json!(id));
        assert_eq!(wire[0]["type"], serde_json::json!("user"));
        assert_eq!(wire[0]["delivery"], serde_json::json!("queue"));
        assert_eq!(wire[0]["payload"], serde_json::json!({"text": "queued hi"}));
        assert_eq!(wire[0]["time"], serde_json::json!({"created": first.time_created}));
        assert_eq!(wire[0], first.to_wire());

        assert_eq!(engine.get_inbox(&id, &second.id), Some(second.clone()));
        assert_eq!(engine.get_inbox(&id, "msg_nope"), None);
        assert_eq!(engine.get_inbox("ses_nope", &second.id), None);

        // Patch updates delivery on a pending item only.
        assert!(engine.patch_inbox(&id, &first.id, "steer"));
        assert_eq!(engine.get_inbox(&id, &first.id).unwrap().delivery, "steer");
        assert!(!engine.patch_inbox(&id, "msg_nope", "queue"));
        assert!(!engine.patch_inbox("ses_nope", &first.id, "queue"));

        // Cancel removes a pending item exactly once.
        assert!(engine.cancel_inbox(&id, &second.id));
        assert_eq!(engine.get_inbox(&id, &second.id), None);
        assert!(!engine.cancel_inbox(&id, &second.id));
        assert!(!engine.cancel_inbox("ses_nope", &first.id));
        let remaining = engine.list_inbox(&id);
        assert_eq!(remaining.len(), 2);
        assert_eq!(remaining[0]["id"], serde_json::json!(first.id));
        assert_eq!(remaining[1]["id"], serde_json::json!(third.id));

        // Deleting the session drops its pending inbox items.
        assert!(engine.delete(&id).unwrap());
        assert!(engine.list_inbox(&id).is_empty());
    }

    /// `cancel_inbox` releases the cancelled item's blob refs
    /// (upstream `projectCancelled` → `releaseMessage`): pending
    /// input is externalized under the inbox id, so cancelling drops
    /// those refs and any blob they alone kept alive, while shared
    /// and catalogued blobs survive. A failed cancel (unknown id)
    /// releases nothing, and the consumed path
    /// (`take_next_user_inbox`, via `next_user_message`) is not a
    /// cancel — its refs transfer to the delivered message.
    #[test]
    fn inbox_cancel_releases_blob_refs() {
        let engine = engine_at(".");
        let id = created_id(&engine);

        let doomed = engine.enqueue(&id, "user", serde_json::json!({"text": "cancel me with media"}), "queue");
        // Externalize under the inbox id, as the prompt HTTP path does.
        let refs = engine
            .externalize_attachments(
                &id,
                &doomed.id,
                &serde_json::json!([
                    {"data": "aGVsbG8=", "mime": "text/plain", "name": "hi.txt"},
                    {"data": "c2hhcmVk", "mime": "image/png", "name": "shared.png"}
                ])
                .as_array()
                .unwrap()
                .clone(),
            )
            .unwrap();
        assert_eq!(refs.len(), 2);
        let solo = crate::storage::sha256_hex(b"hello");
        let shared = crate::storage::sha256_hex(b"shared");
        assert_eq!(refs[0]["media"], serde_json::json!(solo));
        assert_eq!(refs[1]["media"], serde_json::json!(shared));
        // The same bytes referenced by a surviving message, and a
        // catalogued blob referenced only by the doomed item.
        engine.db.add_ref(&shared, &id, "msg_keep").unwrap();
        let catalogued = crate::storage::sha256_hex(b"inbox-cat");
        engine.db.put_blob(&catalogued, b"inbox-cat", "image/png").unwrap();
        engine.db.put_catalog("blob_cat_inbox", &catalogued, "image/png", 9, None).unwrap();
        engine.db.add_ref(&catalogued, &id, &doomed.id).unwrap();

        // A failed cancel releases nothing.
        assert!(!engine.cancel_inbox(&id, "msg_nope"));
        assert!(engine.db.blob_referenced(&solo));
        assert!(matches!(engine.db.get_blob(&solo), Ok(Some(_))));

        assert!(engine.cancel_inbox(&id, &doomed.id));
        assert_eq!(engine.db.refcount(&solo).unwrap(), 0);
        assert!(!engine.db.blob_referenced(&solo));
        assert!(matches!(engine.db.get_blob(&solo), Ok(None)), "unshared cancelled blob deleted");

        assert!(
            matches!(engine.db.get_blob(&shared), Ok(Some(_))),
            "shared blob survives via msg_keep"
        );
        assert!(engine.db.blob_referenced(&shared));
        assert_eq!(engine.db.refcount(&shared).unwrap(), 1);

        assert!(
            matches!(engine.db.get_blob(&catalogued), Ok(Some(_))),
            "catalog row keeps bytes alive"
        );
        assert!(!engine.db.blob_referenced(&catalogued), "cancelled item ref released");
        assert!(engine.db.get_catalog("blob_cat_inbox").unwrap().is_some());

        // Consuming (not cancelling) an item keeps its refs: they now
        // belong to the delivered message under the same id.
        let delivered = engine.enqueue(&id, "user", serde_json::json!({"text": "deliver me"}), "queue");
        engine
            .externalize_attachments(
                &id,
                &delivered.id,
                &serde_json::json!([{"data": "aGVsbG8=", "mime": "text/plain", "name": "hi.txt"}])
                    .as_array()
                    .unwrap()
                    .clone(),
            )
            .unwrap();
        let (message_id, _, _, _) = engine.next_user_message(&id, "fallback".to_string());
        assert_eq!(message_id, delivered.id);
        assert_eq!(engine.db.refcount(&solo).unwrap(), 1);
        assert!(
            matches!(engine.db.get_blob(&solo), Ok(Some(_))),
            "consumed item refs transfer to the message"
        );
    }

    /// Pending inbox items are written through to the DB: a fresh
    /// engine over a reopened file DB sees them (hydrated on first
    /// inbox access, no session load needed), with delivery patches
    /// applied, cancelled items gone, and delivered (consumed) items
    /// not resurrected by a second restart.
    #[test]
    fn inbox_survives_engine_restart() {
        fn engine_on(db: Db) -> Engine {
            Engine::new(
                Arc::new(Registry {
                    providers: Vec::new(),
                    infos: Vec::new(),
                    models: std::sync::RwLock::new(Vec::new()),
                }),
                EventBus::new(),
                Arc::new(db),
                ".".to_string(),
            )
        }

        let path = std::env::temp_dir().join(format!("opencode-session-inbox-restart-{}-{}.db", std::process::id(), now_ms()));
        for suffix in ["", "-wal", "-shm", "-journal"] {
            let _ = std::fs::remove_file(format!("{}{suffix}", path.display()));
        }

        let (id, first_id, second_id) = {
            let engine = engine_on(Db::open(&path).unwrap());
            let id = created_id(&engine);
            let first = engine.enqueue(&id, "user", serde_json::json!({"text": "survive restart"}), "queue");
            let doomed = engine.enqueue(&id, "synthetic", serde_json::json!({"text": "cancel me"}), "steer");
            let second = engine.enqueue(&id, "user", serde_json::json!({"text": "second user"}), "steer");
            assert!(engine.patch_inbox(&id, &first.id, "steer"));
            assert!(engine.cancel_inbox(&id, &doomed.id));
            (id, first.id, second.id)
        };

        {
            // Fresh engine + fresh Db on the same file: pending items
            // hydrate straight from `inbox_items`.
            let engine = engine_on(Db::open(&path).unwrap());
            let wire = engine.list_inbox(&id);
            let ids: Vec<&str> = wire.iter().map(|w| w["id"].as_str().unwrap()).collect();
            assert_eq!(ids, [first_id.as_str(), second_id.as_str()]);
            assert_eq!(wire[0]["delivery"], serde_json::json!("steer"), "patched delivery persisted");
            assert_eq!(wire[0]["payload"], serde_json::json!({"text": "survive restart"}));
            assert_eq!(engine.get_inbox(&id, &first_id).unwrap().delivery, "steer");

            // Delivering the oldest user item consumes it durably.
            let (message_id, text, _, _) = engine.next_user_message(&id, "fallback".to_string());
            assert_eq!(message_id, first_id);
            assert_eq!(text, "survive restart");
            let wire = engine.list_inbox(&id);
            assert_eq!(wire.len(), 1);
            assert_eq!(wire[0]["id"], serde_json::json!(second_id));
        }

        {
            // Second restart: the consumed item stays gone, the
            // still-pending one survives again.
            let engine = engine_on(Db::open(&path).unwrap());
            let wire = engine.list_inbox(&id);
            assert_eq!(wire.len(), 1);
            assert_eq!(wire[0]["id"], serde_json::json!(second_id));
            assert_eq!(engine.get_inbox(&id, &first_id), None);
        }

        for suffix in ["", "-wal", "-shm", "-journal"] {
            let _ = std::fs::remove_file(format!("{}{suffix}", path.display()));
        }
    }

    /// The `run_prompt` delivery step (`next_user_message`): a
    /// pending `user` item is popped, its id becomes the user
    /// message id, its payload text the message text and its
    /// payload `files` the message attachments; other kinds stay
    /// queued. With no user item pending, a fresh `msg_` id is
    /// minted and the direct text is used with no files.
    #[test]
    fn prompt_delivery_uses_queued_item_id_and_text() {
        let engine = engine_at(".");
        let id = created_id(&engine);

        // A synthetic item queued first must not be consumed as the prompt.
        let synthetic = engine.enqueue(&id, "synthetic", serde_json::json!({"text": "bg note"}), "steer");
        let queued = engine.enqueue(
            &id,
            "user",
            serde_json::json!({
                "text": "queued prompt",
                "files": [{"data": "aGVsbG8=", "mime": "text/plain", "name": "hi.txt"}]
            }),
            "queue",
        );

        let (message_id, text, files, _) = engine.next_user_message(&id, "direct fallback".to_string());
        assert_eq!(message_id, queued.id);
        assert_eq!(text, "queued prompt");
        assert_eq!(
            files,
            serde_json::json!([{"data": "aGVsbG8=", "mime": "text/plain", "name": "hi.txt"}])
                .as_array()
                .unwrap()
                .clone()
        );
        // Popped: no longer pending; the synthetic item remains.
        assert_eq!(engine.get_inbox(&id, &queued.id), None);
        assert_eq!(engine.get_inbox(&id, &synthetic.id), Some(synthetic.clone()));

        // No user item left: fresh id, direct text, no files.
        let (fresh_id, text, files, _) = engine.next_user_message(&id, "direct fallback".to_string());
        assert!(fresh_id.starts_with("msg_"));
        assert_ne!(fresh_id, queued.id);
        assert_eq!(text, "direct fallback");
        assert!(files.is_empty());

        // A queued user item without payload text keeps its id but
        // falls back to the direct text.
        let bare = engine.enqueue(&id, "user", serde_json::json!({}), "steer");
        let (message_id, text, files, _) = engine.next_user_message(&id, "direct fallback".to_string());
        assert_eq!(message_id, bare.id);
        assert_eq!(text, "direct fallback");
        assert!(files.is_empty());
    }

    #[test]
    fn base64_decode_vectors() {
        assert_eq!(base64_decode(""), Some(Vec::new()));
        assert_eq!(base64_decode("aGVsbG8=").unwrap(), b"hello");
        assert_eq!(base64_decode("aGVsbG8").unwrap(), b"hello");
        assert_eq!(base64_decode("TWFu").unwrap(), b"Man");
        assert_eq!(base64_decode("TWE=").unwrap(), b"Ma");
        assert_eq!(base64_decode("TQ==").unwrap(), b"M");
        // Whitespace is ignored; urlsafe alphabet decodes like standard.
        assert_eq!(base64_decode("aGVs bG8=\n").unwrap(), b"hello");
        assert_eq!(base64_decode("-_8=").unwrap(), vec![0xfb, 0xff]);
        // Rejected: non-alphabet bytes, lone trailing char, payload after padding.
        assert_eq!(base64_decode("!!!"), None);
        assert_eq!(base64_decode("a"), None);
        assert_eq!(base64_decode("a==="), None);
        assert_eq!(base64_decode("TQ==TQ=="), None);
    }

    /// Inline attachments are stored content-addressed and returned
    /// as media-ref parts (`media` = bare sha256 hex, `uri` =
    /// upstream `media:<hash>` ref form).
    #[test]
    fn externalize_stores_blob_and_returns_ref_parts() {
        let engine = engine_at(".");
        let png = "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAQAAAC1HAwCAAAAC0lEQVR42mNk+A8AAQUBAScY42YAAAAASUVORK5CYII=";
        let files = serde_json::json!([
            {"data": "aGVsbG8=", "mime": "text/plain", "name": "hi.txt"},
            {"data": png, "mime": "image/png", "name": "shot.png"},
            {"url": "data:text/plain;base64,TWFu", "name": "man.txt"}
        ])
        .as_array()
        .unwrap()
        .clone();
        let refs = engine.externalize_attachments("ses_test", "msg_test", &files).unwrap();
        assert_eq!(refs.len(), 3);

        let hello_hash = crate::storage::sha256_hex(b"hello");
        assert_eq!(refs[0]["type"], serde_json::json!("file"));
        assert_eq!(refs[0]["media"], serde_json::json!(hello_hash));
        assert_eq!(refs[0]["uri"], serde_json::json!(format!("media:{hello_hash}")));
        assert_eq!(refs[0]["mime"], serde_json::json!("text/plain"));
        assert_eq!(refs[0]["name"], serde_json::json!("hi.txt"));
        assert_eq!(refs[0]["bytes"].as_u64(), Some(5));
        assert_eq!(
            engine.db.get_blob(&hello_hash).unwrap(),
            Some((b"hello".to_vec(), "text/plain".to_string()))
        );

        let png_hash = refs[1]["media"].as_str().unwrap().to_string();
        assert_eq!(png_hash.len(), 64);
        assert_eq!(refs[1]["uri"], serde_json::json!(format!("media:{png_hash}")));
        assert_eq!(refs[1]["mime"], serde_json::json!("image/png"));
        assert_eq!(refs[1]["name"], serde_json::json!("shot.png"));
        assert_eq!(engine.db.get_blob(&png_hash).unwrap().unwrap().1, "image/png");

        // Data-URI url: mime taken from the URI when not given explicitly.
        assert_eq!(refs[2]["media"], serde_json::json!(crate::storage::sha256_hex(b"Man")));
        assert_eq!(refs[2]["mime"], serde_json::json!("text/plain"));
        assert_eq!(refs[2]["name"], serde_json::json!("man.txt"));
        assert_eq!(refs[2]["bytes"].as_u64(), Some(3));
    }

    /// Attachments without decodable bytes are skipped (no blob, no
    /// ref); a storable entry without mime/name defaults the mime
    /// and omits `name`.
    #[test]
    fn externalize_skips_missing_or_invalid_data() {
        let engine = engine_at(".");
        let files = serde_json::json!([
            {"mime": "image/png", "name": "nope.png"},
            {"url": "https://example.com/x.png", "mime": "image/png", "name": "remote.png"},
            {"data": "!!!not-base64!!!", "mime": "text/plain"},
            {"name": "empty.txt"},
            "not-an-object",
            {"data": "aGVsbG8="}
        ])
        .as_array()
        .unwrap()
        .clone();
        let refs = engine.externalize_attachments("ses_test", "msg_test", &files).unwrap();
        assert_eq!(refs.len(), 1);
        assert_eq!(refs[0]["media"], serde_json::json!(crate::storage::sha256_hex(b"hello")));
        assert_eq!(refs[0]["mime"], serde_json::json!("application/octet-stream"));
        assert!(refs[0].get("name").is_none());
        assert_eq!(engine.db.list_blob_hashes().unwrap(), vec![crate::storage::sha256_hex(b"hello")]);
    }

    /// An already-external `media:<hash>` ref passes through as a
    /// ref part without needing inline bytes.
    #[test]
    fn externalize_passes_through_existing_media_ref() {
        let engine = engine_at(".");
        let hash = "a".repeat(64);
        let files = serde_json::json!([{"uri": format!("media:{hash}"), "mime": "image/png", "name": "again.png"}])
            .as_array()
            .unwrap()
            .clone();
        let refs = engine.externalize_attachments("ses_test", "msg_test", &files).unwrap();
        assert_eq!(refs.len(), 1);
        assert_eq!(refs[0]["media"], serde_json::json!(hash));
        assert_eq!(refs[0]["uri"], serde_json::json!(format!("media:{hash}")));
        assert_eq!(refs[0]["mime"], serde_json::json!("image/png"));
        assert_eq!(refs[0]["name"], serde_json::json!("again.png"));
        assert!(refs[0].get("bytes").is_none());
        assert!(engine.db.list_blob_hashes().unwrap().is_empty());
    }

    /// r29-2: a `put_blob` failure under `SQLITE_FULL` propagates
    /// out of `externalize_attachments` (upstream `save` `orDie`)
    /// instead of silently dropping the file: the error chain
    /// still carries the rusqlite full-disk text the HTTP prompt
    /// handler maps via `db_error_body` to the 500 "Storage is
    /// full" defect shape, and no blob row is left behind.
    #[test]
    fn externalize_blob_storage_full_propagates() {
        let engine = engine_at(".");
        cap_db_at_current_size(&engine);
        // "eHh4" decodes to "xxx"; repeated, it needs new pages
        // the capped DB cannot provide.
        let files = serde_json::json!([{"data": "eHh4".repeat(50_000), "mime": "text/plain", "name": "big.txt"}])
            .as_array()
            .unwrap()
            .clone();
        let err = engine.externalize_attachments("ses_test", "msg_test", &files).unwrap_err();
        assert!(crate::storage::is_storage_full(&err), "{err:#}");
        let body = crate::types::db_error_body(&format!("{err:#}"));
        assert_eq!(body["_tag"], "UnknownError");
        assert_eq!(body["message"], "Storage is full");
        let big_hash = crate::storage::sha256_hex("xxx".repeat(50_000).as_bytes());
        assert!(matches!(engine.db.get_blob(&big_hash), Ok(None)), "no blob row left behind");
    }

    /// r29-2: any other `put_blob` failure (here: dropped `blobs`
    /// table, a non-FULL error) also propagates, with context,
    /// rather than silently skipping the file — upstream `save`
    /// `orDie`s on every DB error, not only `SQLITE_FULL`.
    #[test]
    fn externalize_blob_failure_propagates() {
        let engine = engine_at(".");
        engine.db.conn.lock().unwrap().execute_batch("DROP TABLE blobs").unwrap();
        let files = serde_json::json!([{"data": "aGVsbG8=", "mime": "text/plain", "name": "hi.txt"}])
            .as_array()
            .unwrap()
            .clone();
        let err = engine.externalize_attachments("ses_test", "msg_test", &files).unwrap_err();
        assert!(!crate::storage::is_storage_full(&err), "{err:#}");
        assert!(format!("{err:#}").contains("store blob"), "{err:#}");
    }

    /// r30-3: an `add_ref` failure (dropped `blob_refs`) does not fail
    /// externalize: the ref part is still returned, and the blob this
    /// call just stored (unreferenced, uncatalogued) is cleaned up.
    #[test]
    fn externalize_add_ref_failure_logs_and_cleans_up() {
        let engine = engine_at(".");
        engine.db.conn.lock().unwrap().execute_batch("DROP TABLE blob_refs").unwrap();
        let files = serde_json::json!([{"data": "aGVsbG8=", "mime": "text/plain", "name": "hi.txt"}])
            .as_array()
            .unwrap()
            .clone();
        let refs = engine.externalize_attachments("ses_test", "msg_test", &files).unwrap();
        assert_eq!(refs.len(), 1);
        let hash = crate::storage::sha256_hex(b"hello");
        assert_eq!(refs[0]["uri"], serde_json::json!(format!("media:{hash}")));
        assert!(
            matches!(engine.db.get_blob(&hash), Ok(None)),
            "newly stored unreferenced blob removed"
        );
    }

    /// r30-3: cleanup must not delete a catalogued blob whose hash
    /// matches, even when `add_ref` fails.
    #[test]
    fn externalize_add_ref_failure_keeps_catalogued_blob() {
        let engine = engine_at(".");
        let hash = crate::storage::sha256_hex(b"hello");
        engine.db.put_catalog("blob_cat_r303", &hash, "text/plain", 5, None).unwrap();
        engine.db.conn.lock().unwrap().execute_batch("DROP TABLE blob_refs").unwrap();
        let files = serde_json::json!([{"data": "aGVsbG8=", "mime": "text/plain", "name": "hi.txt"}])
            .as_array()
            .unwrap()
            .clone();
        let refs = engine.externalize_attachments("ses_test", "msg_test", &files).unwrap();
        assert_eq!(refs.len(), 1);
        assert_eq!(
            engine.db.get_blob(&hash).unwrap(),
            Some((b"hello".to_vec(), "text/plain".to_string()))
        );
    }

    fn durable_ids(engine: &Engine, id: &str) -> Vec<String> {
        engine
            .db
            .list_messages_durable(id)
            .unwrap()
            .iter()
            .map(|m| m["id"].as_str().unwrap().to_string())
            .collect()
    }

    /// `stage_revert` records `{messageID}` on the session info (memory
    /// and DB), rejects unknown sessions/messages without disturbing a
    /// previously staged boundary, and `clear_revert` removes it
    /// (idempotently) without touching messages.
    #[test]
    fn revert_stage_and_clear_round_trip() {
        let engine = engine_with_fixture();
        let staged = engine.stage_revert("ses_test", "msg_b").unwrap();
        // Exact Session.Revert shape: only the required field.
        assert_eq!(staged, serde_json::json!({"messageID": "msg_b"}));
        assert_eq!(engine.get("ses_test").unwrap()["revert"], staged);
        let persisted = engine.db.get_session("ses_test").unwrap().unwrap();
        assert_eq!(persisted["revert"], staged);
        // Staging alone removes nothing.
        assert_eq!(durable_ids(&engine, "ses_test").len(), 9);

        // Unknown message: MessageNotFound, staged boundary unchanged.
        let err = engine.stage_revert("ses_test", "msg_nope").unwrap_err();
        assert!(
            matches!(&err, SessionError::MessageNotFound(mid) if mid == "msg_nope"),
            "err={err:?}"
        );
        assert_eq!(engine.get("ses_test").unwrap()["revert"], staged);

        // Unknown session wins over the message check.
        let err = engine.stage_revert("ses_nope", "msg_nope").unwrap_err();
        assert!(matches!(&err, SessionError::NotFound(mid) if mid == "ses_nope"), "err={err:?}");

        // Re-staging moves the boundary.
        let restaged = engine.stage_revert("ses_test", "msg_x").unwrap();
        assert_eq!(restaged, serde_json::json!({"messageID": "msg_x"}));
        assert_eq!(engine.get("ses_test").unwrap()["revert"], restaged);

        // Clear removes the key in memory and in the DB; messages stay.
        let cleared = engine.clear_revert("ses_test").unwrap();
        assert!(cleared.get("revert").is_none());
        assert!(engine.get("ses_test").unwrap().get("revert").is_none());
        let persisted = engine.db.get_session("ses_test").unwrap().unwrap();
        assert!(persisted.get("revert").is_none());
        assert_eq!(durable_ids(&engine, "ses_test").len(), 9);

        // Clearing again is an idempotent Ok; unknown session is NotFound.
        assert!(engine.clear_revert("ses_test").unwrap().get("revert").is_none());
        let err = engine.clear_revert("ses_nope").unwrap_err();
        assert!(matches!(&err, SessionError::NotFound(mid) if mid == "ses_nope"), "err={err:?}");
    }

    /// `commit_revert` keeps messages up to and including the boundary
    /// (fixture order: msg_z, msg_assistant, msg_b, ...) in memory and
    /// in the DB, deletes the rest, and clears the staged state.
    #[test]
    fn revert_commit_truncates_after_boundary() {
        let engine = engine_with_fixture();
        engine.stage_revert("ses_test", "msg_b").unwrap();
        let committed = engine.commit_revert("ses_test").unwrap();
        assert!(committed.get("revert").is_none());

        let expected = vec!["msg_z".to_string(), "msg_assistant".to_string(), "msg_b".to_string()];
        assert_eq!(ids(&engine.messages("ses_test")), expected);
        assert_eq!(durable_ids(&engine, "ses_test"), expected);
        let (page, _, _) = engine
            .list_messages_page_ordered("ses_test", None, 50, Some(MessageOrder::Asc), None)
            .unwrap();
        assert_eq!(ids(&page), expected);
        let persisted = engine.db.get_session("ses_test").unwrap().unwrap();
        assert!(persisted.get("revert").is_none());

        // Committing at the last message keeps the whole transcript.
        let engine = engine_with_fixture();
        engine.stage_revert("ses_test", "msg_idle").unwrap();
        engine.commit_revert("ses_test").unwrap();
        assert_eq!(durable_ids(&engine, "ses_test").len(), 9);
        assert_eq!(engine.messages("ses_test").len(), 9);
    }

    /// `commit_revert` releases the truncated messages' blob refs
    /// (upstream projector `releaseFrom`): an unshared blob's row is
    /// deleted with its last ref, a blob shared with another session
    /// or named by a catalog row survives, and the kept boundary
    /// message's refs are untouched. Staging alone releases nothing.
    #[test]
    fn revert_commit_releases_blob_refs_of_truncated_messages() {
        let engine = engine_with_fixture();
        let solo = crate::storage::sha256_hex(b"revert-solo");
        engine.db.put_blob(&solo, b"revert-solo", "image/png").unwrap();
        engine.db.add_ref(&solo, "ses_test", "msg_x").unwrap();

        let shared = crate::storage::sha256_hex(b"revert-shared");
        engine.db.put_blob(&shared, b"revert-shared", "image/png").unwrap();
        engine.db.add_ref(&shared, "ses_test", "msg_x").unwrap();
        engine.db.add_ref(&shared, "ses_other", "msg_other").unwrap();

        let kept = crate::storage::sha256_hex(b"revert-kept");
        engine.db.put_blob(&kept, b"revert-kept", "image/png").unwrap();
        engine.db.add_ref(&kept, "ses_test", "msg_b").unwrap();

        let catalogued = crate::storage::sha256_hex(b"revert-catalogued");
        engine.db.put_blob(&catalogued, b"revert-catalogued", "image/png").unwrap();
        engine
            .db
            .put_catalog("blob_cat_revert", &catalogued, "image/png", 15, None)
            .unwrap();
        engine.db.add_ref(&catalogued, "ses_test", "msg_a").unwrap();

        let cat_keyed = crate::storage::sha256_hex(b"revert-cat-keyed");
        engine.db.put_blob(&cat_keyed, b"revert-cat-keyed", "image/png").unwrap();
        engine
            .db
            .put_catalog("blob_cat_revert2", &cat_keyed, "image/png", 16, None)
            .unwrap();
        engine.db.add_ref("blob_cat_revert2", "ses_test", "msg_synthetic").unwrap();

        engine.stage_revert("ses_test", "msg_b").unwrap();
        assert!(engine.db.blob_referenced(&solo), "staging alone releases nothing");
        engine.commit_revert("ses_test").unwrap();
        assert_eq!(
            durable_ids(&engine, "ses_test"),
            vec!["msg_z".to_string(), "msg_assistant".to_string(), "msg_b".to_string()]
        );

        assert!(matches!(engine.db.get_blob(&solo), Ok(None)), "unshared truncated blob deleted");
        assert!(!engine.db.blob_referenced(&solo));
        assert_eq!(engine.db.refcount(&solo).unwrap(), 0);

        assert!(
            matches!(engine.db.get_blob(&shared), Ok(Some(_))),
            "shared blob survives for ses_other"
        );
        assert!(engine.db.blob_referenced(&shared));
        let shared_refs = engine.db.refs_for_hash(&shared);
        assert_eq!(shared_refs.len(), 1);
        assert_eq!(shared_refs[0]["sessionID"], serde_json::json!("ses_other"));

        assert!(matches!(engine.db.get_blob(&kept), Ok(Some(_))), "boundary message blob kept");
        assert_eq!(engine.db.refcount(&kept).unwrap(), 1);

        assert!(
            matches!(engine.db.get_blob(&catalogued), Ok(Some(_))),
            "catalog row keeps bytes alive"
        );
        assert!(!engine.db.blob_referenced(&catalogued), "truncated bare-hash ref released");
        assert!(engine.db.get_catalog("blob_cat_revert").unwrap().is_some());

        assert!(
            matches!(engine.db.get_blob(&cat_keyed), Ok(Some(_))),
            "catalog row keeps cat-keyed bytes alive"
        );
        assert!(engine.db.refs_for_hash(&cat_keyed).is_empty(), "truncated catalog-id ref released");
    }

    /// Commit errors: nothing staged, unknown session, and a staged
    /// boundary that no longer exists (state then left untouched).
    #[test]
    fn revert_commit_errors_leave_state_untouched() {
        let engine = engine_with_fixture();
        let err = engine.commit_revert("ses_test").unwrap_err();
        assert!(matches!(&err, SessionError::NoRevertStaged), "err={err:?}");
        let err = engine.commit_revert("ses_nope").unwrap_err();
        assert!(matches!(&err, SessionError::NotFound(mid) if mid == "ses_nope"), "err={err:?}");
        assert_eq!(durable_ids(&engine, "ses_test").len(), 9);

        // Boundary message removed from both the DB and memory after
        // staging: commit reports MessageNotFound and changes nothing.
        engine.stage_revert("ses_test", "msg_b").unwrap();
        engine
            .db
            .conn
            .lock()
            .unwrap()
            .execute(
                "DELETE FROM messages WHERE session_id = ?1 AND id = ?2",
                rusqlite::params!["ses_test", "msg_b"],
            )
            .unwrap();
        engine
            .sessions
            .lock()
            .unwrap()
            .get_mut("ses_test")
            .unwrap()
            .messages
            .retain(|m| m.get("id").and_then(|v| v.as_str()) != Some("msg_b"));
        let err = engine.commit_revert("ses_test").unwrap_err();
        assert!(matches!(&err, SessionError::MessageNotFound(mid) if mid == "msg_b"), "err={err:?}");
        assert_eq!(durable_ids(&engine, "ses_test").len(), 8);
        assert_eq!(engine.get("ses_test").unwrap()["revert"], serde_json::json!({"messageID": "msg_b"}));
    }

    /// `session_stats` returns exactly the required
    /// `SessionStats.Info` fields, derived from durable messages:
    /// user/assistant counts, assistant token/cost sums, summary tool
    /// totals by part status, UTC-day activity with
    /// activeDays/streak, first/last range, and per-model grouping.
    #[test]
    fn session_stats_derives_from_messages() {
        let engine = engine_at(".");
        let id = created_id(&engine);
        push_stored(
            &engine,
            &id,
            serde_json::json!({"id":"msg_u1","sessionID":id,"role":"user","type":"user","text":"hi","time":{"created":0}}),
        );
        push_stored(
            &engine,
            &id,
            serde_json::json!({"id":"msg_syn","sessionID":id,"role":"synthetic","type":"synthetic","text":"note","time":{"created":1000}}),
        );
        push_stored(
            &engine,
            &id,
            serde_json::json!({"id":"msg_a1","sessionID":id,"role":"assistant","type":"assistant","agent":"build","model":{"providerID":"test","id":"m1"},"cost":1.5,"tokens":{"input":10,"output":2,"reasoning":1,"cache":{"read":3,"write":4}},"content":[{"type":"text","text":"one"},{"type":"tool","id":"call_1","name":"read","state":{"status":"completed"}},{"type":"tool","id":"call_2","name":"bash","state":{"status":"error"}},{"type":"tool","id":"call_3","name":"read","state":{"status":"pending"}}],"time":{"created":3600000}}),
        );
        push_stored(
            &engine,
            &id,
            serde_json::json!({"id":"msg_a2","sessionID":id,"role":"assistant","type":"assistant","agent":"build","model":{"providerID":"test","id":"m1"},"cost":0.5,"tokens":{"input":5,"output":1,"reasoning":0,"cache":{"read":0,"write":0}},"content":[{"type":"text","text":"two"}],"time":{"created":86401000}}),
        );
        push_stored(
            &engine,
            &id,
            serde_json::json!({"id":"msg_u2","sessionID":id,"role":"user","type":"user","text":"again","time":{"created":172800000}}),
        );

        let stats = engine.session_stats(&id);
        // Exact SessionStats.Info required field set, no extras.
        let mut keys: Vec<&str> = stats.as_object().unwrap().keys().map(|k| k.as_str()).collect();
        keys.sort_unstable();
        assert_eq!(
            keys,
            [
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
                "tools"
            ]
        );
        assert_eq!(stats["sessions"], serde_json::json!(1));
        assert_eq!(stats["subagents"], serde_json::json!(0));
        assert_eq!(stats["prompts"], serde_json::json!(2));
        assert_eq!(stats["steps"], serde_json::json!(2));
        assert_eq!(
            stats["tokens"],
            serde_json::json!({"input":15,"output":3,"reasoning":1,"cache":{"read":3,"write":4}})
        );
        assert_eq!(stats["cost"].as_f64(), Some(2.0));
        assert_eq!(
            stats["tools"],
            serde_json::json!({"mode":"summary","totals":{"calls":3,"succeeded":1,"failed":1,"unfinished":1}})
        );
        assert_eq!(stats["range"], serde_json::json!({"from":0,"to":172800000}));
        assert_eq!(
            stats["activity"],
            serde_json::json!([
                {"date":"1970-01-01","steps":1},
                {"date":"1970-01-02","steps":1}
            ])
        );
        assert_eq!(stats["activeDays"], serde_json::json!(2));
        assert_eq!(stats["streak"], serde_json::json!(2));
        let models = stats["models"].as_array().unwrap();
        assert_eq!(models.len(), 1);
        assert_eq!(models[0]["model"], serde_json::json!({"id":"m1","providerID":"test"}));
        assert_eq!(models[0]["steps"], serde_json::json!(2));
        assert_eq!(models[0]["tokens"], stats["tokens"]);
        assert_eq!(models[0]["cost"].as_f64(), Some(2.0));

        // Unknown session: same shape, zeroed.
        let unknown = engine.session_stats("ses_nope");
        assert_eq!(unknown["sessions"], serde_json::json!(0));
        assert_eq!(unknown["subagents"], serde_json::json!(0));
        assert_eq!(unknown["prompts"], serde_json::json!(0));
        assert_eq!(unknown["steps"], serde_json::json!(0));
        assert_eq!(
            unknown["tokens"],
            serde_json::json!({"input":0,"output":0,"reasoning":0,"cache":{"read":0,"write":0}})
        );
        assert_eq!(unknown["cost"].as_f64(), Some(0.0));
        assert_eq!(unknown["range"], serde_json::json!({"from":0,"to":0}));
        assert_eq!(unknown["activity"], serde_json::json!([]));
        assert_eq!(unknown["models"], serde_json::json!([]));
        assert_eq!(
            unknown["tools"],
            serde_json::json!({"mode":"summary","totals":{"calls":0,"succeeded":0,"failed":0,"unfinished":0}})
        );
        assert_eq!(unknown["activeDays"], serde_json::json!(0));
        assert_eq!(unknown["streak"], serde_json::json!(0));
    }

    /// `session_log` returns only the requested session's events,
    /// projected to exactly `{seq,type,data,time}` in ascending seq
    /// order, with `limit` applied after filtering.
    #[test]
    fn session_log_filters_by_session_and_caps_after_filtering() {
        let engine = engine_at(".");
        // Creating the session records one `session.created` event.
        let id = created_id(&engine);
        engine
            .db
            .insert_event(Some(&id), "custom.one", &serde_json::json!({"x": 1}))
            .unwrap();
        engine
            .db
            .insert_event(Some("ses_other"), "custom.other", &serde_json::json!({"y": 2}))
            .unwrap();
        engine
            .db
            .insert_event(Some(&id), "custom.two", &serde_json::json!({"z": 3}))
            .unwrap();

        let log = engine.session_log(&id, 50);
        assert_eq!(log.len(), 3);
        for event in &log {
            let mut keys: Vec<&str> = event.as_object().unwrap().keys().map(|k| k.as_str()).collect();
            keys.sort_unstable();
            assert_eq!(keys, ["data", "seq", "time", "type"]);
            assert!(event["time"]["created"].as_i64().unwrap_or(0) > 0);
        }
        let seqs: Vec<i64> = log.iter().map(|e| e["seq"].as_i64().unwrap()).collect();
        assert!(seqs[0] < seqs[1] && seqs[1] < seqs[2], "seqs={seqs:?}");
        assert_eq!(log[0]["type"], serde_json::json!("session.created"));
        assert_eq!(log[1]["type"], serde_json::json!("custom.one"));
        assert_eq!(log[1]["data"], serde_json::json!({"x": 1}));
        assert_eq!(log[2]["type"], serde_json::json!("custom.two"));
        assert_eq!(log[2]["data"], serde_json::json!({"z": 3}));

        let capped = engine.session_log(&id, 2);
        assert_eq!(capped.len(), 2);
        assert_eq!(capped[1]["type"], serde_json::json!("custom.one"));
        assert!(engine.session_log(&id, 0).is_empty());

        let other = engine.session_log("ses_other", 10);
        assert_eq!(other.len(), 1);
        assert_eq!(other[0]["type"], serde_json::json!("custom.other"));
        assert!(engine.session_log("ses_nope", 10).is_empty());
    }

    /// `context_raw` indexes the prompt parts before the active-epoch
    /// messages, maps message roles tolerantly, keeps indices and
    /// offsets sequential, sums `measuredPrompt` over all parts, and
    /// never embeds verbatim text.
    #[test]
    fn context_raw_indexes_prompt_and_epoch_messages() {
        let engine = engine_at(".");
        let id = created_id(&engine);
        push_stored(
            &engine,
            &id,
            serde_json::json!({"id":"msg_u","sessionID":id,"role":"user","type":"user","content":[{"type":"text","text":"12345678"}]}),
        );
        push_stored(
            &engine,
            &id,
            serde_json::json!({"id":"msg_a","sessionID":id,"role":"assistant","type":"assistant","content":[{"type":"text","text":"abcd"}]}),
        );
        push_stored(
            &engine,
            &id,
            serde_json::json!({"id":"msg_t","sessionID":id,"role":"tool","content":[{"type":"tool-result","id":"call_1","name":"read","text":"x"}]}),
        );
        push_stored(
            &engine,
            &id,
            serde_json::json!({"id":"msg_s","sessionID":id,"role":"system","type":"system","text":"sys!"}),
        );

        let raw = engine.context_raw(&id);
        assert_eq!(raw["sessionID"], serde_json::json!(id));
        assert_eq!(raw["throughSeq"], serde_json::json!(4));
        assert_eq!(raw["source"], serde_json::json!("estimated"));
        let parts = raw["parts"].as_array().unwrap();
        assert!(!parts.is_empty());
        let mut total: u64 = 0;
        for (pos, part) in parts.iter().enumerate() {
            assert_eq!(part["index"].as_u64(), Some(pos as u64));
            assert!(part.get("text").is_none(), "part embeds text: {part}");
            assert_eq!(part["offsetTokens"].as_u64(), Some(total));
            total += part["tokens"].as_u64().unwrap();
        }
        assert_eq!(raw["measuredPrompt"].as_u64(), Some(total));

        let msg_parts: Vec<&Value> = parts.iter().filter(|p| p["slot"] == "messages").collect();
        let roles: Vec<&str> = msg_parts.iter().map(|p| p["role"].as_str().unwrap()).collect();
        assert_eq!(roles, ["user", "assistant", "tool", "system"]);
        let tokens: Vec<u64> = msg_parts.iter().map(|p| p["tokens"].as_u64().unwrap()).collect();
        assert_eq!(tokens, [2, 1, 1, 1]);
        assert_eq!(msg_parts[0]["ref"]["messageID"], serde_json::json!("msg_u"));
        assert_eq!(msg_parts[3]["category"], serde_json::json!("baseline"));
        assert_eq!(msg_parts[0]["category"], serde_json::json!("chat"));
        // Prompt parts (when present) precede the message parts.
        let first_msg = parts.iter().position(|p| p["slot"] == "messages").unwrap();
        assert!(
            parts[..first_msg]
                .iter()
                .all(|p| matches!(p["slot"].as_str(), Some("system" | "tools")))
        );
    }

    /// `is_running` is the running set minus the cancelled set.
    #[test]
    fn is_running_tracks_running_and_cancelled_sets() {
        let engine = engine_at(".");
        let id = created_id(&engine);
        assert!(!engine.is_running(&id));
        assert!(!engine.is_running("ses_nope"));
        engine.running.lock().unwrap().insert(id.clone());
        assert!(engine.is_running(&id));
        engine.cancelled.lock().unwrap().insert(id.clone());
        assert!(!engine.is_running(&id));
        engine.cancelled.lock().unwrap().remove(&id);
        assert!(engine.is_running(&id));
        engine.running.lock().unwrap().remove(&id);
        assert!(!engine.is_running(&id));
    }

    /// Equivalent origin spellings (scp-like vs https, user/port, host
    /// case, trailing `.git`/slash) normalize to one https URL; paths
    /// keep their case, so a different repo path stays distinct.
    #[test]
    fn git_origin_normalization_collapses_equivalent_urls() {
        let expected = Some("https://github.com/Org/Repo".to_string());
        for origin in [
            "git@github.com:Org/Repo.git",
            "git@GitHub.COM:Org/Repo.git/",
            "https://github.com/Org/Repo",
            "https://github.com/Org/Repo.git/",
            "https://user@github.com/Org/Repo.git",
            "ssh://git@github.com/Org/Repo.git",
            "ssh://git@github.com:22/Org/Repo/",
            "  git@github.com:Org/Repo.git  ",
        ] {
            assert_eq!(normalize_git_origin(origin), expected, "origin={origin:?}");
        }
        assert_eq!(
            normalize_git_origin("git@github.com:Org/Other.git"),
            Some("https://github.com/Org/Other".to_string())
        );
        for origin in [
            "",
            "   ",
            "/tmp/local/repo",
            "../repo",
            "file:///tmp/repo",
            "https://github.com/",
            "https://github.com/.git",
            "git@github.com:",
        ] {
            assert_eq!(normalize_git_origin(origin), None, "origin={origin:?}");
        }
    }

    /// Only the server directory itself is `"global"`; any other
    /// directory (even nested under it) gets a deterministic
    /// `proj_<16 hex>` id, and a child inherits its parent's id.
    #[test]
    fn project_id_is_global_only_for_server_directory() {
        let root = move_temp_root("project-global");
        let server = root.join("server");
        let nested = server.join("nested");
        let other = root.join("other");
        for dir in [&server, &nested, &other] {
            std::fs::create_dir_all(dir).unwrap();
        }
        let server_str = server.display().to_string();
        let nested_str = nested.display().to_string();
        let other_str = other.display().to_string();
        let engine = engine_at(&server_str);

        let at_server = engine
            .create_session_with(CreateSessionInput {
                location: Some(serde_json::json!({"directory": server_str})),
                ..Default::default()
            })
            .unwrap();
        assert_eq!(at_server["projectID"], serde_json::json!("global"));

        let elsewhere = engine
            .create_session_with(CreateSessionInput {
                location: Some(serde_json::json!({"directory": other_str.clone()})),
                ..Default::default()
            })
            .unwrap();
        let elsewhere_id = elsewhere["projectID"].as_str().unwrap().to_string();
        assert!(elsewhere_id.starts_with("proj_"), "projectID={elsewhere_id}");
        assert_eq!(elsewhere_id.len(), "proj_".len() + 16);
        assert!(
            elsewhere_id["proj_".len()..]
                .chars()
                .all(|c| c.is_ascii_hexdigit() && !c.is_ascii_uppercase())
        );
        assert_eq!(elsewhere_id, project_id_for_directory(&other_str, &server_str));

        // Nested under the server directory is still not the server dir.
        let nested_info = engine
            .create_session_with(CreateSessionInput {
                location: Some(serde_json::json!({"directory": nested_str})),
                ..Default::default()
            })
            .unwrap();
        assert_ne!(nested_info["projectID"], serde_json::json!("global"));

        let child = engine
            .create_session_with(CreateSessionInput {
                parent_id: Some(elsewhere["id"].as_str().unwrap().to_string()),
                ..Default::default()
            })
            .unwrap();
        assert_eq!(child["projectID"], serde_json::json!(elsewhere_id));

        std::fs::remove_dir_all(&root).ok();
    }

    fn git_available() -> bool {
        std::process::Command::new("git")
            .arg("--version")
            .output()
            .is_ok_and(|out| out.status.success())
    }

    fn git_ok(dir: &Path, args: &[&str]) -> bool {
        std::process::Command::new("git")
            .arg("-C")
            .arg(dir)
            .args(args)
            .output()
            .is_ok_and(|out| out.status.success())
    }

    /// Two clones whose origins differ only in spelling share one
    /// `proj_…` id (the sha256 prefix of the normalized origin); a
    /// different origin path gets a different id. Skipped when git
    /// is unavailable in the test environment.
    #[test]
    fn same_origin_clones_share_project_id() {
        if !git_available() {
            return;
        }
        let root = move_temp_root("project-origin");
        let server = root.join("server");
        let clone_a = root.join("clone-a");
        let clone_b = root.join("clone-b");
        for dir in [&server, &clone_a, &clone_b] {
            std::fs::create_dir_all(dir).unwrap();
        }
        let server_str = server.display().to_string();
        let a_str = clone_a.display().to_string();
        let b_str = clone_b.display().to_string();
        for (dir, origin) in [(&clone_a, "git@GitHub.COM:Org/Repo.git"), (&clone_b, "https://github.com/Org/Repo")] {
            assert!(git_ok(dir, &["init", "-q"]), "git init {dir:?}");
            assert!(git_ok(dir, &["remote", "add", "origin", origin]), "git remote add {dir:?}");
        }
        let normalized = Some("https://github.com/Org/Repo".to_string());
        assert_eq!(git_origin_project_key(&a_str), normalized);
        assert_eq!(git_origin_project_key(&b_str), normalized);
        assert_eq!(project_key_for_directory(&a_str), project_key_for_directory(&b_str));

        let engine = engine_at(&server_str);
        let mut ids = Vec::new();
        for dir_str in [&a_str, &b_str] {
            let info = engine
                .create_session_with(CreateSessionInput {
                    location: Some(serde_json::json!({"directory": dir_str})),
                    ..Default::default()
                })
                .unwrap();
            ids.push(info["projectID"].as_str().unwrap().to_string());
        }
        let expected = format!("proj_{}", &crate::storage::sha256_hex(b"https://github.com/Org/Repo")[..16]);
        assert_eq!(ids[0], expected);
        assert_eq!(ids[1], expected);

        assert!(git_ok(&clone_b, &["remote", "set-url", "origin", "https://github.com/Org/Other"]));
        assert_ne!(
            project_id_for_directory(&b_str, &server_str),
            expected,
            "different origin path must not share the project id"
        );

        std::fs::remove_dir_all(&root).ok();
    }

    /// Without an origin, a linked worktree and any subdirectory of
    /// the main checkout key on the main checkout's canonical path,
    /// so they share its project id. Skipped when git is unavailable.
    #[test]
    fn linked_worktree_shares_main_checkout_project_key() {
        if !git_available() {
            return;
        }
        let root = move_temp_root("project-worktree");
        let main = root.join("main");
        let subdir = main.join("subdir");
        let linked = root.join("linked");
        std::fs::create_dir_all(&subdir).unwrap();
        let main_str = main.display().to_string();
        let subdir_str = subdir.display().to_string();
        let linked_str = linked.display().to_string();
        let server_str = root.join("server").display().to_string();

        assert!(git_ok(&main, &["init", "-q"]), "git init");
        assert!(git_ok(&main, &["config", "user.email", "test@example.com"]));
        assert!(git_ok(&main, &["config", "user.name", "Test"]));
        std::fs::write(main.join("file.txt"), "x\n").unwrap();
        assert!(git_ok(&main, &["add", "file.txt"]));
        assert!(git_ok(&main, &["-c", "commit.gpgsign=false", "commit", "-qm", "init"]));
        assert!(git_ok(&main, &["worktree", "add", "-q", &linked_str]), "git worktree add");

        let main_canonical = canonical_or_self(&main);
        assert_eq!(git_main_checkout(&main_str), Some(main_canonical.clone()));
        assert_eq!(git_main_checkout(&linked_str), Some(main_canonical.clone()));
        assert_eq!(git_main_checkout(&subdir_str), Some(main_canonical.clone()));
        let main_key = main_canonical.display().to_string();
        assert_eq!(project_key_for_directory(&main_str), main_key);
        assert_eq!(project_key_for_directory(&linked_str), main_key);
        assert_eq!(project_key_for_directory(&subdir_str), main_key);
        assert_eq!(
            project_id_for_directory(&linked_str, &server_str),
            project_id_for_directory(&main_str, &server_str)
        );

        std::fs::remove_dir_all(&root).ok();
    }

    /// Upstream `FinishReason`: provider spellings collapse to canonical values;
    /// `stop` with tool calls is `tool-calls`, and no finish falls back by calls.
    #[test]
    fn finish_reason_mapping_matches_upstream() {
        assert_eq!(canonical_finish_reason(Some("stop"), false), "stop");
        assert_eq!(canonical_finish_reason(Some("stop"), true), "tool-calls");
        assert_eq!(canonical_finish_reason(Some("end"), false), "stop");
        assert_eq!(canonical_finish_reason(Some("tool_calls"), false), "tool-calls");
        assert_eq!(canonical_finish_reason(Some("function_call"), false), "tool-calls");
        assert_eq!(canonical_finish_reason(Some("length"), true), "length");
        assert_eq!(canonical_finish_reason(Some("max_tokens"), false), "length");
        assert_eq!(canonical_finish_reason(Some("model_context_window_exceeded"), false), "length");
        assert_eq!(canonical_finish_reason(Some("content_filter"), false), "content-filter");
        assert_eq!(canonical_finish_reason(Some("sensitive"), false), "content-filter");
        assert_eq!(canonical_finish_reason(Some("network_error"), false), "error");
        assert_eq!(canonical_finish_reason(Some("something_new"), false), "unknown");
        assert_eq!(canonical_finish_reason(None, false), "stop");
        assert_eq!(canonical_finish_reason(None, true), "tool-calls");
    }

    /// OpenAI inclusive usage becomes upstream `TokenUsage.Info`: input minus
    /// cached, visible output minus reasoning, and cache read/write counts.
    #[test]
    fn provider_usage_maps_openai_and_anthropic_shapes() {
        let openai = token_usage_from_provider(&serde_json::json!({
            "prompt_tokens": 10,
            "completion_tokens": 7,
            "total_tokens": 17,
            "prompt_tokens_details": {"cached_tokens": 2},
            "completion_tokens_details": {"reasoning_tokens": 3}
        }));
        assert_eq!(
            openai,
            serde_json::json!({
                "input": 8,
                "output": 4,
                "reasoning": 3,
                "cache": {"read": 2, "write": 0}
            })
        );

        // DeepSeek cache-hit spelling, reasoning already separate from output.
        let deepseek = token_usage_from_provider(&serde_json::json!({
            "prompt_tokens": 9,
            "completion_tokens": 4,
            "total_tokens": 16,
            "prompt_cache_hit_tokens": 5,
            "completion_tokens_details": {"reasoning_tokens": 1}
        }));
        assert_eq!(deepseek["input"], serde_json::json!(4));
        assert_eq!(deepseek["output"], serde_json::json!(3));
        assert_eq!(deepseek["cache"]["read"], serde_json::json!(5));

        // Anthropic `input_tokens` is already non-cached; cache fields stay separate.
        let anthropic = token_usage_from_provider(&serde_json::json!({
            "input_tokens": 4,
            "output_tokens": 6,
            "cache_read_input_tokens": 7,
            "cache_creation_input_tokens": 2,
            "output_tokens_details": {"thinking_tokens": 2}
        }));
        assert_eq!(
            anthropic,
            serde_json::json!({
                "input": 4,
                "output": 4,
                "reasoning": 2,
                "cache": {"read": 7, "write": 2}
            })
        );

        assert_eq!(
            token_usage_from_provider(&serde_json::json!(null)),
            serde_json::json!({
                "input": 0, "output": 0, "reasoning": 0,
                "cache": {"read": 0, "write": 0}
            })
        );
    }

    /// Indexed deltas merge per call, keep argument order, and assemble a name
    /// split across chunks without duplicating a repeated cumulative value.
    #[test]
    fn split_tool_deltas_merge_indexes_and_fragments() {
        let mut calls: HashMap<usize, (String, String, String)> = HashMap::new();
        merge_tool_call_delta(&mut calls, 1, Some("call_b".into()), Some("wr".into()), "{\"path\":");
        merge_tool_call_delta(&mut calls, 0, Some("call_a".into()), Some("read".into()), "{\"filePath\":\"a\"}");
        merge_tool_call_delta(&mut calls, 1, Some("call_b".into()), Some("ite".into()), "\"b\"}");
        merge_tool_call_delta(&mut calls, 1, None, Some("write".into()), "");
        let ordered = ordered_tool_calls(&mut calls);
        assert_eq!(ordered.len(), 2);
        assert_eq!((ordered[0].id.as_str(), ordered[0].name.as_str()), ("call_a", "read"));
        assert_eq!((ordered[1].id.as_str(), ordered[1].name.as_str()), ("call_b", "write"));
        assert_eq!(ordered[1].args, "{\"path\":\"b\"}");
        assert!(calls.is_empty(), "ordered calls consume the accumulator");
    }

    #[test]
    fn system_prompt_includes_described_reference_guidance() {
        let root = std::env::temp_dir().join(format!("opencode-rust-session-refs-{}-{}", std::process::id(), now_ms()));
        let docs = root.join("docs");
        std::fs::create_dir_all(&docs).unwrap();
        std::fs::write(
            root.join("opencode.json"),
            serde_json::json!({
                "references": {
                    "docs": {"path": "./docs", "description": "Use for docs"},
                    "plain": {"path": "./plain"}
                }
            })
            .to_string(),
        )
        .unwrap();
        std::fs::write(root.join("AGENTS.md"), "Base rules\n").unwrap();
        let prompt = super::system_prompt(&root.display().to_string());
        let _ = std::fs::remove_dir_all(&root);
        assert!(prompt.starts_with("Base rules"), "prompt: {prompt}");
        let expected = format!(
            "<available_references>\n  <reference>\n    <name>docs</name>\n    <path>{}</path>\n    <description>Use for docs</description>\n  </reference>\n</available_references>",
            docs.display()
        );
        assert!(prompt.contains(&expected), "prompt: {prompt}");
        assert!(!prompt.contains("<name>plain</name>"), "prompt: {prompt}");
    }

    #[derive(Clone)]
    struct PluginLoopProvider {
        responses: Arc<Mutex<Vec<Vec<StreamEvent>>>>,
        requests: Arc<Mutex<Vec<(Vec<ChatMessage>, Vec<ToolDef>)>>>,
    }

    impl Provider for PluginLoopProvider {
        fn id(&self) -> &str {
            "mock"
        }

        fn stream_chat<'a>(
            &'a self,
            _model: &'a ModelInfo,
            messages: &'a [ChatMessage],
            tools: &'a [ToolDef],
            _session_id: &'a str,
            _trace_headers: &'a [(String, String)],
        ) -> std::pin::Pin<Box<dyn std::future::Future<Output = anyhow::Result<BoxStream>> + Send + 'a>> {
            self.requests
                .lock()
                .unwrap_or_else(|err| err.into_inner())
                .push((messages.to_vec(), tools.to_vec()));
            let mut responses = self.responses.lock().unwrap_or_else(|err| err.into_inner());
            let events = if responses.is_empty() {
                vec![
                    StreamEvent::TextDelta("done".to_string()),
                    StreamEvent::Done {
                        finish_reason: Some("stop".to_string()),
                    },
                ]
            } else {
                responses.remove(0)
            };
            Box::pin(async move { Ok(Box::pin(futures_util::stream::iter(events.into_iter().map(Ok))) as BoxStream) })
        }
    }

    #[tokio::test]
    async fn plugin_tools_hooks_and_permissions_wire_into_prompt_loop() {
        let _ = tracing_subscriber::fmt().with_env_filter("warn").try_init();
        let root = std::env::temp_dir().join(format!("opencode-rust-session-plugin-loop-{}-{}", std::process::id(), now_ms()));
        std::fs::create_dir_all(root.join("loop-plugin")).unwrap();
        std::fs::write(root.join("opencode.json"), r#"{"plugins":["./loop-plugin"]}"#).unwrap();
        std::fs::write(
            root.join("loop-plugin/index.js"),
            r#"
import { Plugin } from "@opencode/plugin";
export default Plugin.define({
  id: "loop-plugin",
  async setup(ctx) {
    await ctx.session.hook("prompt", (event) => {
      event.prompt.text += " [prompt-hook]";
    });
    await ctx.session.hook("context", (event) => {
      event.system.push({ type: "text", text: "CTX-HOOK" });
      if (event.tools.plugin_echo) event.tools.plugin_echo.description = "Hooked echo";
    });
    await ctx.permission.hook("evaluate", (event) => {
      if (event.action === "forbidden") {
        event.effect = "deny";
        event.message = "plugin denied this tool";
      }
    });
    await ctx.tool.transform((editor) => {
      editor.add({
        name: "plugin_echo",
        description: "Echo",
        input: { type: "object", properties: { value: { type: "string" } }, required: ["value"] },
        execute: async (input, toolCtx) => "echo:" + input.value + ":" + toolCtx.sessionID,
      });
      editor.add({
        name: "blocked_tool",
        description: "Blocked",
        input: {},
        options: { permission: "forbidden" },
        execute: async () => "should not run",
      });
    });
    await ctx.tool.hook("execute.before", (event) => {
      if (event.tool === "plugin_echo" && event.input && event.input.value === "mutate") {
        event.input.value = "mutated";
      }
    });
  },
});
"#,
        )
        .unwrap();

        let provider = PluginLoopProvider {
            responses: Arc::new(Mutex::new(vec![vec![
                StreamEvent::ToolCallDelta {
                    index: 0,
                    id: Some("call_echo".to_string()),
                    name: Some("plugin_echo".to_string()),
                    args_delta: r#"{"value":"mutate"}"#.to_string(),
                },
                StreamEvent::ToolCallDelta {
                    index: 1,
                    id: Some("call_blocked".to_string()),
                    name: Some("blocked_tool".to_string()),
                    args_delta: "{}".to_string(),
                },
                StreamEvent::Done {
                    finish_reason: Some("tool-calls".to_string()),
                },
            ]])),
            requests: Arc::new(Mutex::new(Vec::new())),
        };
        let model: ModelInfo = serde_json::from_value(serde_json::json!({
            "id": "mock",
            "modelID": "mock",
            "providerID": "mock",
            "type": "chat",
            "name": "Mock",
            "settings": {},
            "headers": {},
            "capabilities": {},
            "variants": []
        }))
        .unwrap();
        let registry = Arc::new(Registry {
            providers: vec![Arc::new(provider.clone())],
            infos: Vec::new(),
            models: std::sync::RwLock::new(vec![model]),
        });
        let engine = Engine::new(
            registry,
            EventBus::new(),
            Arc::new(Db::in_memory().unwrap()),
            root.display().to_string(),
        );
        let info = engine
            .create_session_with(CreateSessionInput {
                location: Some(serde_json::json!({"directory": root.display().to_string()})),
                model: Some(serde_json::json!({"providerID": "mock", "id": "mock"})),
                permissions: Some(serde_json::json!([{"action":"*","resource":"*","effect":"allow"}])),
                ..Default::default()
            })
            .unwrap();
        let id = info["id"].as_str().unwrap().to_string();

        engine.run_prompt(&id, "hi".to_string()).await.expect("prompt loop");

        let requests = provider.requests.lock().unwrap_or_else(|err| err.into_inner());
        assert!(!requests.is_empty(), "provider was called");
        let (messages, tools) = &requests[0];
        assert_eq!(messages[0].role, "system", "messages: {messages:?}");
        assert_eq!(
            messages[0].content.as_ref().and_then(Value::as_str),
            Some("CTX-HOOK"),
            "context hook system part applied: {messages:?}"
        );
        let user_text = messages
            .iter()
            .find(|message| message.role == "user")
            .and_then(|message| message.content.as_ref())
            .and_then(Value::as_str)
            .unwrap_or("");
        assert_eq!(user_text, "hi [prompt-hook]");
        let echo_def = tools.iter().find(|tool| tool.name == "plugin_echo").expect("plugin tool offered");
        assert_eq!(echo_def.description, "Hooked echo");
        assert!(tools.iter().any(|tool| tool.name == "blocked_tool"));
        drop(requests);

        let messages = engine.messages(&id);
        let assistant = messages
            .iter()
            .find(|message| message.get("role").and_then(Value::as_str) == Some("assistant"))
            .expect("assistant message");
        let parts = assistant.get("content").and_then(Value::as_array).unwrap();
        let echo_part = parts
            .iter()
            .find(|part| part.get("name").and_then(Value::as_str) == Some("plugin_echo"))
            .expect("echo tool part");
        assert_eq!(echo_part.pointer("/state/status").and_then(Value::as_str), Some("completed"));
        let echo_text = echo_part.pointer("/state/content/0/text").and_then(Value::as_str).unwrap_or("");
        assert_eq!(echo_text, format!("echo:mutated:{id}"));
        let blocked_part = parts
            .iter()
            .find(|part| part.get("name").and_then(Value::as_str) == Some("blocked_tool"))
            .expect("blocked tool part");
        assert_eq!(blocked_part.pointer("/state/status").and_then(Value::as_str), Some("error"));
        assert_eq!(
            blocked_part.pointer("/state/error/message").and_then(Value::as_str),
            Some("plugin denied this tool")
        );
        let _ = std::fs::remove_dir_all(&root);
    }
}

#[cfg(test)]
mod handler_policy_parity_tests {
    use super::SessionDiffError;

    // Upstream `handler-policy.test.ts:8-19`: `missingSession`
    // (`handlers/session-error.ts:7-12`) maps a core session-not-found
    // failure to the wire `SessionNotFoundError{sessionID, message}`
    // with message `Session not found: {sessionID}`. The Rust seam is
    // `SessionDiffError::SessionNotFound::to_wire` (404). Note this pins
    // the diff-handler mapping only: HTTP handlers built on
    // `types::not_found(.., "sessionID", ..)` synthesize
    // `"sessionID not found: {id}"` instead (types.rs), a divergence
    // outside this module. The `failedMessageDecode` half is pinned
    // below against `types::message_decode_error_body` +
    // `log_message_decode_failure` (`handlers/session-error.ts:26-34`).
    // Wiring note: the one stored-message decode site in this module
    // (`db_messages_with_rowids`) logs via the helper but preserves its
    // infallible `Value::Null` fallback (its callers return plain
    // `Vec<Value>`), so no HTTP body is surfaced there yet; the corrupt-
    // row fallback is pinned in `mod tests`.
    #[test]
    fn missing_session_mapping_matches_upstream() {
        let session_id = "ses_handler_policy";
        let err = SessionDiffError::SessionNotFound(session_id.to_string());
        assert_eq!(err.http_status(), 404);
        assert_eq!(
            err.to_wire(),
            serde_json::json!({
                "_tag": "SessionNotFoundError",
                "sessionID": session_id,
                "message": format!("Session not found: {session_id}"),
            })
        );
        assert_eq!(err.to_string(), format!("Session not found: {session_id}"));
    }

    // Upstream `failedMessageDecode` (`handlers/session-error.ts:26-34`):
    // log `failed to decode session message` annotated
    // `{ref, sessionID, messageID}` and respond
    // `UnknownError{message: "Unexpected server error...", ref}` with
    // `ref` matching `^err_[0-9a-f]{8}$`. The body carries no
    // session/message ids (log annotation only).
    #[test]
    fn failed_message_decode_body_matches_upstream() {
        let ref_id = super::error_ref();
        assert_eq!(ref_id.len(), 12);
        assert!(ref_id.starts_with("err_"));
        assert!(
            ref_id[4..].chars().all(|c| c.is_ascii_hexdigit() && !c.is_ascii_uppercase()),
            "{ref_id}"
        );
        let body = super::message_decode_error_body(&ref_id, "ses_handler_policy", "msg_1");
        assert_eq!(
            body,
            serde_json::json!({
                "_tag": "UnknownError",
                "message": "Unexpected server error. Check server logs for details.",
                "ref": ref_id,
            })
        );
    }

    #[test]
    fn failed_message_decode_log_helper_is_noop_without_subscriber() {
        // No tracing subscriber is installed in unit tests; the call
        // must simply not panic (the wired site exercises it for real
        // when a subscriber is present).
        super::log_message_decode_failure(&super::error_ref(), "ses_handler_policy", "msg_1");
    }
}

#[cfg(test)]
mod local_mcp_session_tests {
    use super::*;
    use std::time::{SystemTime, UNIX_EPOCH};

    #[test]
    fn mcp_tool_mapping_defaults_schema_and_skips_malformed() {
        let raw = serde_json::json!({
            "name": "do.thing",
            "description": "Does a thing",
            "inputSchema": {"properties": {"q": {"type": "string"}}}
        });
        let (route, def) = mcp_tool_from_raw("my.server", &raw, McpToolSource::Local).expect("mapped");
        assert_eq!(route.mapped_name, "my_server_do_thing");
        assert_eq!(route.server, "my.server");
        assert_eq!(route.tool, "do.thing");
        assert_eq!(route.source, McpToolSource::Local);
        assert_eq!(def.name, "my_server_do_thing");
        assert_eq!(def.description, "Does a thing");
        assert_eq!(def.parameters["type"], serde_json::json!("object"));
        assert_eq!(def.parameters["properties"]["q"]["type"], serde_json::json!("string"));

        for bad in [
            serde_json::json!({"inputSchema": {"type": "object"}}),
            serde_json::json!({"name": "", "inputSchema": {"type": "object"}}),
            serde_json::json!({"name": "x"}),
            serde_json::json!({"name": "x", "inputSchema": []}),
            serde_json::json!("nope"),
        ] {
            assert!(mcp_tool_from_raw("s", &bad, McpToolSource::Local).is_none(), "{bad}");
        }
    }

    #[test]
    fn combined_mcp_routes_attached_shadow_local_and_base() {
        let local_tool = serde_json::json!({
            "name": "echo",
            "description": "local echo",
            "inputSchema": {"type": "object"}
        });
        let local_other = serde_json::json!({
            "name": "other",
            "description": "local other",
            "inputSchema": {"type": "object"}
        });
        let attached_tool = serde_json::json!({
            "name": "echo",
            "description": "attached echo",
            "inputSchema": {"type": "object"}
        });
        let local = vec![
            mcp_tool_from_raw("srv", &local_tool, McpToolSource::Local).unwrap(),
            mcp_tool_from_raw("srv", &local_other, McpToolSource::Local).unwrap(),
        ];
        let attached = vec![mcp_tool_from_raw("srv", &attached_tool, McpToolSource::Attached).unwrap()];
        let combined = combine_mcp_tool_routes(local, attached);
        assert_eq!(combined.len(), 2, "{combined:?}");
        let echo = combined.iter().find(|(r, _)| r.mapped_name == "srv_echo").expect("echo");
        assert_eq!(echo.0.source, McpToolSource::Attached, "attached shadows local");
        assert_eq!(echo.1.description, "attached echo");
        assert!(combined.iter().any(|(r, _)| r.mapped_name == "srv_other"));

        let base = vec![
            ToolDef {
                name: "srv_echo".to_string(),
                description: "builtin collision".to_string(),
                parameters: serde_json::json!({"type": "object"}),
            },
            ToolDef {
                name: "bash".to_string(),
                description: "shell".to_string(),
                parameters: serde_json::json!({"type": "object"}),
            },
        ];
        let merged = merge_attached_mcp_tool_defs(base, &combined);
        let names: Vec<&str> = merged.iter().map(|d| d.name.as_str()).collect();
        assert!(names.contains(&"bash"));
        assert!(names.contains(&"srv_other"));
        assert_eq!(names.iter().filter(|n| **n == "srv_echo").count(), 1);
        assert_eq!(merged.iter().find(|d| d.name == "srv_echo").unwrap().description, "attached echo");
    }

    #[test]
    fn mcp_tool_policy_denies_mapped_action() {
        let nanos = SystemTime::now().duration_since(UNIX_EPOCH).map_or(0, |d| d.as_nanos());
        let dir = std::env::temp_dir().join(format!("opencode-rust-session-mcp-policy-{}-{nanos}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(
            dir.join("opencode.json"),
            r#"{"policies":[{"action":"tool.use","resource":"srv_echo:*","effect":"deny"}]}"#,
        )
        .unwrap();
        let dir_str = dir.display().to_string();
        assert!(mcp_tool_action_denied(&dir_str, "srv_echo"));
        assert!(!mcp_tool_action_denied(&dir_str, "srv_other"));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn mcp_call_result_projection_covers_text_resource_and_error_fallbacks() {
        let text = serde_json::json!({
            "content": [
                {"type": "text", "text": "one"},
                {"type": "resource_link", "uri": "file:///x"},
                {"type": "resource", "resource": {"uri": "file:///y"}}
            ]
        });
        assert_eq!(attached_mcp_call_result(&text), (false, "one\nfile:///x\nfile:///y".to_string()));
        let err = serde_json::json!({"isError": true, "content": []});
        assert_eq!(attached_mcp_call_result(&err), (true, "MCP tool returned an error".to_string()));
        let structured = serde_json::json!({"structuredContent": {"ok": 1}});
        assert_eq!(attached_mcp_call_result(&structured), (false, "{\"ok\":1}".to_string()));
    }
}
