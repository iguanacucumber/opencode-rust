use anyhow::Context;
use rusqlite::{Connection, OptionalExtension, TransactionBehavior};
use serde_json::Value;
use std::collections::{BTreeMap, HashMap};
use std::ops::{Deref, DerefMut};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, MutexGuard};

const SESSION_COLUMNS: &str = "id, project_id, directory, agent, model_json, title, cost, tokens_json, time_created, time_updated, parent_id, location_json, metadata_json, permissions_json, time_archived, revert_json, idle_outcome, time_busy, time_idle, time_viewed, fork_session_id, fork_boundary, path, time_compacting, time_suspended, resume_attempts, slug, version, share_url, summary_additions, summary_deletions, summary_files, summary_diffs";

fn allocate_durable_seq_on(conn: &Connection, aggregate_id: &str) -> rusqlite::Result<i64> {
    let existing: Option<i64> = conn
        .query_row("SELECT seq FROM event_sequences WHERE aggregate_id = ?1", [aggregate_id], |r| {
            r.get(0)
        })
        .optional()?;
    let next = match existing {
        Some(seq) => seq + 1,
        None => {
            let recorded: Option<i64> = conn.query_row(
                "SELECT MAX(aggregate_seq) FROM events WHERE aggregate_id = ?1",
                [aggregate_id],
                |r| r.get(0),
            )?;
            recorded.unwrap_or(0) + 1
        }
    };
    conn.execute(
        "INSERT INTO event_sequences(aggregate_id, seq) VALUES(?1, ?2) \
         ON CONFLICT(aggregate_id) DO UPDATE SET seq = excluded.seq",
        rusqlite::params![aggregate_id, next],
    )?;
    Ok(next)
}

fn next_message_seq_on(conn: &Connection, session_id: &str) -> rusqlite::Result<i64> {
    conn.query_row(
        "SELECT COALESCE(MAX(COALESCE(seq, rowid)), 0) + 1 FROM messages WHERE session_id = ?1",
        [session_id],
        |r| r.get(0),
    )
}

fn now_ms() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0)
}

/// Row -> session JSON. Single mapping so `list_sessions` and `get_session` stay identical.
fn session_from_row(row: &rusqlite::Row<'_>) -> rusqlite::Result<Value> {
    let id: String = row.get(0)?;
    let project_id: Option<String> = row.get(1)?;
    let directory: Option<String> = row.get(2)?;
    let agent: Option<String> = row.get(3)?;
    let model: Option<Value> = row
        .get::<_, Option<String>>(4)?
        .and_then(|m| serde_json::from_str::<Value>(&m).ok());
    let title: Option<String> = row.get(5)?;
    let cost: f64 = row.get::<_, Option<f64>>(6)?.unwrap_or(0.0);
    let tokens: Value = row
        .get::<_, Option<String>>(7)?
        .and_then(|t| serde_json::from_str::<Value>(&t).ok())
        .unwrap_or_else(|| serde_json::json!({}));
    let created: i64 = row.get::<_, Option<i64>>(8)?.unwrap_or(0);
    let updated: i64 = row.get::<_, Option<i64>>(9)?.unwrap_or(0);
    let parent_id: Option<String> = row.get(10)?;
    let parse = |i: usize| -> Option<Value> {
        row.get::<_, Option<String>>(i)
            .ok()
            .flatten()
            .and_then(|m| serde_json::from_str::<Value>(&m).ok())
    };
    let time_archived: Option<i64> = row.get(14)?;
    let mut v = serde_json::json!({
        "id": id, "projectID": project_id.unwrap_or_else(|| "global".to_string()), "directory": directory, "agent": agent,
        "model": model, "cost": cost, "tokens": tokens,
        "time": {"created": created, "updated": updated}
    });
    if let Some(title) = title {
        v["title"] = Value::String(title);
    }
    if let Some(pid) = parent_id {
        v["parentID"] = Value::String(pid);
    }
    if let Some(loc) = parse(11) {
        v["location"] = loc;
    } else if let Some(dir) = directory.as_ref() {
        // Upstream `Session.Info.location` is required; rows predating the
        // location column still carry `directory`.
        v["location"] = serde_json::json!({"directory": dir});
    }
    if let Some(md) = parse(12) {
        v["metadata"] = md;
    }
    if let Some(perms) = parse(13) {
        v["permissions"] = perms;
    }
    if let Some(ta) = time_archived {
        v["time"]["archived"] = Value::from(ta);
    }
    // `revert` is an allowed `Session.Info` key; emit it only when set.
    if let Some(revert) = parse(15) {
        if !revert.is_null() {
            v["revert"] = revert;
        }
    }
    if let Some(outcome) = row.get::<_, Option<String>>(16)? {
        v["outcome"] = Value::String(outcome);
    }
    let busy: Option<i64> = row.get(17)?;
    let idle: Option<i64> = row.get(18)?;
    let viewed: Option<i64> = row.get(19)?;
    if let Some(busy) = busy {
        v["time"]["busy"] = Value::from(busy);
    }
    if let Some(idle) = idle {
        v["time"]["idle"] = Value::from(idle);
    }
    if let Some(viewed) = viewed {
        v["time"]["viewed"] = Value::from(viewed);
    }
    let fork_session_id: Option<String> = row.get(20)?;
    if let Some(fork_session_id) = fork_session_id {
        let boundary = parse(21).unwrap_or(Value::Null);
        v["fork"] = serde_json::json!({"sessionID": fork_session_id, "boundary": boundary});
    }
    if let Some(subpath) = row.get::<_, Option<String>>(22)? {
        v["subpath"] = Value::String(subpath);
    }
    if let Some(compacting) = row.get::<_, Option<i64>>(23)? {
        v["time"]["compacting"] = Value::from(compacting);
    }
    if let Some(slug) = row.get::<_, Option<String>>(26)? {
        v["slug"] = Value::String(slug);
    }
    if let Some(version) = row.get::<_, Option<String>>(27)? {
        v["version"] = Value::String(version);
    }
    if let Some(share_url) = row.get::<_, Option<String>>(28)? {
        v["shareURL"] = Value::String(share_url);
    }
    let additions: Option<i64> = row.get(29)?;
    let deletions: Option<i64> = row.get(30)?;
    let files: Option<i64> = row.get(31)?;
    let summary_diffs = parse(32);
    if additions.is_some() || deletions.is_some() || files.is_some() || summary_diffs.is_some() {
        let mut summary = serde_json::Map::new();
        if let Some(additions) = additions {
            summary.insert("additions".into(), Value::from(additions));
        }
        if let Some(deletions) = deletions {
            summary.insert("deletions".into(), Value::from(deletions));
        }
        if let Some(files) = files {
            summary.insert("files".into(), Value::from(files));
        }
        if let Some(diffs) = summary_diffs {
            summary.insert("diffs".into(), diffs);
        }
        v["summary"] = Value::Object(summary);
    }
    Ok(v)
}

/// Typed session-import failure. HTTP mapping (see docs/r3-import-notes.md):
/// `Conflict`/`MessageConflict` -> 409 `ConflictError` with
/// `resource = session_id` (the destination id), `ParentNotFound` -> 404
/// `SessionNotFoundError` with `sessionID = parent_id`, `Invalid` -> 400
/// `InvalidRequestError{kind: "Payload"}` (`message` carries a JSON pointer
/// such as `["messages"][0]`), `Storage` -> 500.
#[derive(Debug)]
pub enum ImportError {
    /// Destination `info.id` already exists (upstream `ImportConflictError`).
    Conflict { session_id: String },
    /// A settled message id repeats in the payload or is already stored
    /// under any session (upstream `MessageConflictError`).
    MessageConflict { session_id: String },
    /// `info.parentID` (including the destination's own id) is not stored.
    ParentNotFound { parent_id: String },
    /// Payload failed validation before anything was written.
    Invalid { message: String },
    /// SQLite/DB failure while checking or writing. `code` is the
    /// rusqlite primary result code (extended codes masked with
    /// `& 0xff`, e.g. `13` for `SQLITE_FULL`) when the underlying
    /// `rusqlite::Error` carried one (r43 typed preservation);
    /// `None` for non-rusqlite failures (e.g. a poisoned lock), where
    /// the HTTP mapping falls back to the message-text table.
    Storage { message: String, code: Option<i32> },
}

impl ImportError {
    /// HTTP status the handler should return for this variant.
    pub fn status_code(&self) -> u16 {
        match self {
            ImportError::Conflict { .. } | ImportError::MessageConflict { .. } => 409,
            ImportError::ParentNotFound { .. } => 404,
            ImportError::Invalid { .. } => 400,
            ImportError::Storage { .. } => 500,
        }
    }

    /// Primary SQLite code preserved on a `Storage` failure, if any
    /// (see the variant docs). `None` for non-storage variants.
    pub fn storage_error_code(&self) -> Option<i32> {
        match self {
            ImportError::Storage { code, .. } => *code,
            _ => None,
        }
    }

    /// Whether this is a permanent storage failure (r43 table:
    /// `13/8/11/26/14`, see `types::is_permanent_storage_code`).
    pub fn is_permanent_storage(&self) -> bool {
        self.storage_error_code().is_some_and(crate::types::is_permanent_storage_code)
    }
}

impl std::fmt::Display for ImportError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            ImportError::Conflict { session_id } => write!(f, "Session already exists: {session_id}"),
            ImportError::MessageConflict { session_id } => {
                write!(f, "Session messages already exist: {session_id}")
            }
            ImportError::ParentNotFound { parent_id } => write!(f, "session not found: {parent_id}"),
            ImportError::Invalid { message } => write!(f, "{message}"),
            ImportError::Storage { message, .. } => write!(f, "{message}"),
        }
    }
}

impl std::error::Error for ImportError {}

fn invalid(message: String) -> ImportError {
    ImportError::Invalid { message }
}

fn invalid_message(index: usize, reason: String) -> ImportError {
    invalid(format!("[\"messages\"][{index}]: {reason}"))
}

/// Primary-code mapping for the rusqlite codes with an upstream
/// storage-failure message (mirrors `types::storage_failure_message`'s
/// variant table); unmapped variants return `None`.
fn rusqlite_primary_code(code: rusqlite::ErrorCode) -> Option<i32> {
    use rusqlite::ErrorCode::*;
    Some(match code {
        DatabaseBusy => 5,
        DatabaseLocked => 6,
        ReadOnly => 8,
        SystemIoFailure => 10,
        DatabaseCorrupt => 11,
        DiskFull => 13,
        CannotOpen => 14,
        NotADatabase => 26,
        _ => return None,
    })
}

fn storage_error(error: rusqlite::Error) -> ImportError {
    let code = error.sqlite_error_code().and_then(rusqlite_primary_code);
    ImportError::Storage {
        message: error.to_string(),
        code,
    }
}

/// Primary SQLite code (masked with `& 0xff`) for an anyhow DB
/// failure, when it is one of the eight upstream storage-failure
/// codes; `None` otherwise. Typed check first: walk the anyhow
/// chain for a `rusqlite::Error` and translate its
/// `sqlite_error_code`. Falls back to rusqlite's canonical message
/// texts over the rendered chain (`{err:#}`) — `13 "database or
/// disk is full"`, `6 "database table is locked"`, `5 "database is
/// locked"`, `8 "attempt to write a readonly database"`, `10 "disk
/// I/O error"`, `11 "database disk image is malformed"`, `26 "file
/// is not a database"`, `14 "unable to open database file"` — which
/// is also what survives anyhow context wrapping / stringification
/// (e.g. a session chain rendered with `{err:#}`).
pub fn primary_storage_code(err: &anyhow::Error) -> Option<i32> {
    for cause in err.chain() {
        if let Some(re) = cause.downcast_ref::<rusqlite::Error>() {
            if let Some(code) = re.sqlite_error_code().and_then(rusqlite_primary_code) {
                return Some(code);
            }
        }
    }
    let text = format!("{err:#}");
    if text.contains("database or disk is full") {
        Some(13)
    } else if text.contains("database table is locked") {
        Some(6)
    } else if text.contains("database is locked") {
        Some(5)
    } else if text.contains("attempt to write a readonly database") {
        Some(8)
    } else if text.contains("disk I/O error") {
        Some(10)
    } else if text.contains("database disk image is malformed") {
        Some(11)
    } else if text.contains("file is not a database") {
        Some(26)
    } else if text.contains("unable to open database file") {
        Some(14)
    } else {
        None
    }
}

/// Whether `err` is a `SQLITE_FULL` failure (primary code 13,
/// extended codes masked with `& 0xff`, mirroring upstream
/// `storage-failure.ts`). Kept for the FULL-specific seams (the
/// async `push_message` RAM annotation); synchronous HTTP sites
/// propagate on [`is_permanent_storage_error`] instead (r43).
/// Additive helper from r28-2; the `ImportError::Storage` path now
/// also preserves the typed code (r43).
pub fn is_storage_full(err: &anyhow::Error) -> bool {
    primary_storage_code(err) == Some(13)
}

/// Whether `err` is a *permanent* storage failure (`13 FULL`,
/// `8 READONLY`, `11 CORRUPT`, `26 NOTADB`, `14 CANTOPEN`; see
/// `types::is_permanent_storage_code`). Transient failures
/// (`5 BUSY`, `6 LOCKED`, `10 IOERR`) are deliberately excluded:
/// memory-first sites swallow+log those (r43 propagation table,
/// `session::storage_permanent_error`).
pub fn is_permanent_storage_error(err: &anyhow::Error) -> bool {
    primary_storage_code(err).is_some_and(crate::types::is_permanent_storage_code)
}

/// Upstream `isSettled`: an assistant without `time.completed`, and a
/// `shell`/`compaction` still `running`, are dropped by import and export.
fn is_settled(message: &Value) -> bool {
    match message.get("type").and_then(|v| v.as_str()) {
        Some("assistant") => message.pointer("/time/completed").is_some(),
        Some("shell") | Some("compaction") => message.get("status").and_then(|v| v.as_str()) != Some("running"),
        _ => true,
    }
}

fn rename_field(map: &mut serde_json::Map<String, Value>, from: &str, to: &str) {
    if let Some(moved) = map.remove(from) {
        if !map.contains_key(to) {
            map.insert(to.to_string(), moved);
        }
    }
}

/// Port of upstream `SessionLegacy.messages` (pre-v2.1 transcripts):
/// `providerState`/`state` -> `native`, a tool's `providerResultState`
/// merged into `native`, compaction `recent` -> `metadata.recent`, and
/// compaction `providerContext` -> `native.messages`. Current names win.
fn upgrade_legacy_message(message: &Value) -> Value {
    let Some(obj) = message.as_object() else {
        return message.clone();
    };
    let mut obj = obj.clone();
    match obj.get("type").and_then(|v| v.as_str()) {
        Some("assistant") => {
            rename_field(&mut obj, "providerState", "native");
            if let Some(content) = obj.get_mut("content").and_then(|v| v.as_array_mut()) {
                for part in content {
                    upgrade_legacy_part(part);
                }
            }
        }
        Some("compaction") => {
            rename_field(&mut obj, "providerState", "native");
            legacy_recent(&mut obj);
            legacy_provider_context(&mut obj);
        }
        _ => {}
    }
    Value::Object(obj)
}

fn upgrade_legacy_part(part: &mut Value) {
    let Some(obj) = part.as_object_mut() else {
        return;
    };
    match obj.get("type").and_then(|v| v.as_str()) {
        Some("text") | Some("reasoning") => rename_field(obj, "state", "native"),
        Some("tool") => {
            rename_field(obj, "providerState", "native");
            // A tool part's own `state` is its lifecycle status, not native
            // data; the result data merges into the single `native`.
            let Some(result) = obj.remove("providerResultState") else {
                return;
            };
            if let Some(result) = result.as_object() {
                let mut native = obj.get("native").and_then(|v| v.as_object()).cloned().unwrap_or_default();
                for (key, value) in result {
                    native.insert(key.clone(), value.clone());
                }
                obj.insert("native".to_string(), Value::Object(native));
            }
        }
        _ => {}
    }
}

fn legacy_recent(obj: &mut serde_json::Map<String, Value>) {
    let Some(text) = obj.remove("recent") else {
        return;
    };
    if let Some(text) = text.as_str().filter(|text| !text.is_empty()) {
        let mut metadata = obj.get("metadata").and_then(|v| v.as_object()).cloned().unwrap_or_default();
        // Upstream: `{recent: text, ...metadata}` — stored metadata wins.
        if !metadata.contains_key("recent") {
            metadata.insert("recent".to_string(), Value::String(text.to_string()));
        }
        obj.insert("metadata".to_string(), Value::Object(metadata));
    }
}

fn legacy_provider_context(obj: &mut serde_json::Map<String, Value>) {
    let Some(context) = obj.remove("providerContext") else {
        return;
    };
    let Some(context) = context.as_object() else {
        return;
    };
    let mut native = serde_json::Map::new();
    if let Some(messages) = context.get("messages") {
        let messages = match messages {
            Value::Array(items) => Value::Array(items.iter().map(upgrade_legacy_media_message).collect()),
            other => other.clone(),
        };
        native.insert("messages".to_string(), messages);
    }
    // The window replaces any stored `native` beside it.
    obj.insert("native".to_string(), Value::Object(native));
}

fn upgrade_legacy_media_message(message: &Value) -> Value {
    let Some(obj) = message.as_object() else {
        return message.clone();
    };
    let mut obj = obj.clone();
    if let Some(content) = obj.get_mut("content").and_then(|v| v.as_array_mut()) {
        for part in content {
            let Some(part_obj) = part.as_object() else {
                continue;
            };
            let is_legacy_media = part_obj.get("type").and_then(|v| v.as_str()) == Some("media")
                && !part_obj.contains_key("media")
                && part_obj.get("data").is_some_and(|v| v.is_string());
            if !is_legacy_media {
                continue;
            }
            let data = part_obj.get("data").cloned().unwrap_or(Value::Null);
            let media_type = part_obj.get("mediaType").cloned();
            let mut upgraded = part_obj.clone();
            upgraded.remove("mediaType");
            upgraded.remove("data");
            let mut source = serde_json::Map::new();
            source.insert("type".to_string(), Value::String("base64".to_string()));
            source.insert("data".to_string(), data);
            if let Some(media_type) = media_type {
                source.insert("mediaType".to_string(), media_type);
            }
            let mut media = serde_json::Map::new();
            media.insert("source".to_string(), Value::Object(source));
            upgraded.insert("media".to_string(), Value::Object(media));
            *part = Value::Object(upgraded);
        }
    }
    Value::Object(obj)
}

fn location_directory(value: &Value) -> Option<&str> {
    value
        .as_object()
        .and_then(|obj| obj.get("directory"))
        .and_then(|v| v.as_str())
        .filter(|dir| !dir.is_empty())
}

fn check_string(obj: &serde_json::Map<String, Value>, field: &str, index: usize) -> Result<(), ImportError> {
    if obj.get(field).is_some_and(|v| v.is_string()) {
        Ok(())
    } else {
        Err(invalid_message(index, format!("missing string `{field}`")))
    }
}

fn check_model(obj: &serde_json::Map<String, Value>, field: &str, index: usize) -> Result<(), ImportError> {
    let Some(model) = obj.get(field).and_then(|v| v.as_object()) else {
        return Err(invalid_message(index, format!("missing object `{field}`")));
    };
    if model.get("id").is_some_and(|v| v.is_string()) && model.get("providerID").is_some_and(|v| v.is_string()) {
        Ok(())
    } else {
        Err(invalid_message(index, format!("`{field}` must carry string `id` and `providerID`")))
    }
}

/// Validate one upgraded message against the required fields of its
/// upstream `Session.Message.Info` variant. Content parts are checked one
/// level deep; unknown extra fields are kept verbatim.
fn validate_import_message(message: &Value, index: usize) -> Result<(), ImportError> {
    let Some(obj) = message.as_object() else {
        return Err(invalid_message(index, "message must be an object".to_string()));
    };
    let id = obj.get("id").and_then(|v| v.as_str()).filter(|id| !id.is_empty());
    let Some(id) = id.filter(|id| id.starts_with("msg_")) else {
        return Err(invalid_message(index, "missing `id` starting with `msg_`".to_string()));
    };
    let ty = obj.get("type").and_then(|v| v.as_str()).filter(|ty| !ty.is_empty());
    let Some(ty) = ty else {
        return Err(invalid_message(index, format!("message `{id}` missing string `type`")));
    };
    const TYPES: &[&str] = &[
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
    if !TYPES.contains(&ty) {
        return Err(invalid_message(index, format!("unknown message type `{ty}`")));
    }
    let created = obj.get("time").and_then(|t| t.as_object()).and_then(|t| t.get("created"));
    if !created.is_some_and(|v| v.is_number()) {
        return Err(invalid_message(index, "missing numeric `time.created`".to_string()));
    }
    match ty {
        "user" | "synthetic" | "system" => check_string(obj, "text", index),
        "skill" => {
            check_string(obj, "skill", index)?;
            check_string(obj, "name", index)?;
            check_string(obj, "text", index)
        }
        "agent-switched" => check_string(obj, "agent", index),
        "model-switched" => check_model(obj, "model", index),
        "location-switched" => {
            if obj.get("location").is_some_and(location_directory_is_valid) {
                Ok(())
            } else {
                Err(invalid_message(index, "missing `location.directory`".to_string()))
            }
        }
        "shell" => {
            check_string(obj, "shellID", index)?;
            check_string(obj, "command", index)?;
            check_string(obj, "status", index)
        }
        "assistant" => {
            check_string(obj, "agent", index)?;
            check_model(obj, "model", index)?;
            let Some(content) = obj.get("content").and_then(|v| v.as_array()) else {
                return Err(invalid_message(index, "missing array `content`".to_string()));
            };
            for (part_index, part) in content.iter().enumerate() {
                validate_assistant_part(part, index, part_index)?;
            }
            Ok(())
        }
        "compaction" => {
            let status = obj.get("status").and_then(|v| v.as_str());
            if !matches!(status, Some("running" | "completed" | "failed")) {
                return Err(invalid_message(index, "missing compaction `status`".to_string()));
            }
            let reason = obj.get("reason").and_then(|v| v.as_str());
            if !matches!(reason, Some("auto" | "manual")) {
                return Err(invalid_message(index, "missing compaction `reason`".to_string()));
            }
            check_string(obj, "summary", index)
        }
        "idle" => {
            let outcome = obj.get("outcome").and_then(|v| v.as_str());
            if matches!(outcome, Some("succeeded" | "failed" | "interrupted")) {
                Ok(())
            } else {
                Err(invalid_message(index, "missing idle `outcome`".to_string()))
            }
        }
        _ => Ok(()),
    }
}

fn location_directory_is_valid(value: &Value) -> bool {
    location_directory(value).is_some()
}

fn validate_assistant_part(part: &Value, index: usize, part_index: usize) -> Result<(), ImportError> {
    let reason = |detail: String| invalid_message(index, format!("content[{part_index}]: {detail}"));
    let Some(obj) = part.as_object() else {
        return Err(reason("part must be an object".to_string()));
    };
    match obj.get("type").and_then(|v| v.as_str()) {
        Some("text" | "reasoning") => {
            if obj.get("text").is_some_and(|v| v.is_string()) {
                Ok(())
            } else {
                Err(reason("missing string `text`".to_string()))
            }
        }
        Some("tool") => {
            if !obj.get("id").is_some_and(|v| v.is_string()) || !obj.get("name").is_some_and(|v| v.is_string()) {
                return Err(reason("tool part missing string `id`/`name`".to_string()));
            }
            let state_ok = obj
                .get("state")
                .and_then(|v| v.as_object())
                .is_some_and(|state| state.get("status").is_some_and(|v| v.is_string()));
            if !state_ok {
                return Err(reason("tool part missing `state.status`".to_string()));
            }
            Ok(())
        }
        other => Err(reason(format!("unknown content part type `{}`", other.unwrap_or("")))),
    }
}

/// Upstream `redact` (transfer.ts): whitespace-only values pass through,
/// anything else becomes `[redacted:<kind>:<id>]`.
fn redact_value(kind: &str, id: &str, value: &str) -> String {
    if value.trim().is_empty() {
        value.to_string()
    } else {
        format!("[redacted:{kind}:{id}]")
    }
}

fn redact_text_field(map: &mut serde_json::Map<String, Value>, field: &str, kind: &str, id: &str) {
    if let Some(Value::String(current)) = map.get_mut(field) {
        let redacted = redact_value(kind, id, current.as_str());
        *current = redacted;
    }
}

/// Replace a non-empty object with `{"redacted": "<kind>:<id>"}` (upstream
/// `metadata` helper); absent / non-object / empty values pass through.
fn redact_metadata_field(map: &mut serde_json::Map<String, Value>, field: &str, kind: &str, id: &str) {
    let replace = matches!(map.get(field), Some(Value::Object(obj)) if !obj.is_empty());
    if replace {
        map.insert(field.to_string(), serde_json::json!({"redacted": format!("{kind}:{id}")}));
    }
}

/// Replace a present non-null `native` value with `{redacted: <redacted>}`
/// (upstream sets `native` to that object when it was set).
fn redact_native_field(map: &mut serde_json::Map<String, Value>, redacted: &str) {
    if map.get("native").is_some_and(|v| !v.is_null()) {
        map.insert("native".to_string(), serde_json::json!({"redacted": redacted}));
    }
}

fn redact_mention_text(map: &mut serde_json::Map<String, Value>, kind: &str, id: &str) {
    if let Some(mention) = map.get_mut("mention").and_then(|v| v.as_object_mut()) {
        redact_text_field(mention, "text", kind, id);
    }
}

fn sanitize_tool_content(content: &mut Value, message_id: &str) {
    let Some(obj) = content.as_object_mut() else {
        return;
    };
    let ty = obj.get("type").and_then(|v| v.as_str()).unwrap_or("").to_string();
    if ty == "text" {
        redact_text_field(obj, "text", "tool-output", message_id);
    } else {
        redact_text_field(obj, "uri", "tool-file-uri", message_id);
        redact_text_field(obj, "name", "tool-file-name", message_id);
    }
}

fn sanitize_tool_state(state: &mut Value, message_id: &str) {
    let Some(obj) = state.as_object_mut() else {
        return;
    };
    let status = obj.get("status").and_then(|v| v.as_str()).unwrap_or("").to_string();
    match status.as_str() {
        "streaming" => redact_text_field(obj, "input", "tool-input", message_id),
        "running" => {
            obj.insert(
                "input".to_string(),
                serde_json::json!({"redacted": format!("tool-input:{message_id}")}),
            );
            obj.insert(
                "metadata".to_string(),
                serde_json::json!({"redacted": format!("tool-metadata:{message_id}")}),
            );
        }
        _ => {
            obj.insert(
                "input".to_string(),
                serde_json::json!({"redacted": format!("tool-input:{message_id}")}),
            );
            if let Some(content) = obj.get_mut("content").and_then(|v| v.as_array_mut()) {
                for item in content {
                    sanitize_tool_content(item, message_id);
                }
            }
            if obj.get("metadata").is_some_and(|v| !v.is_null()) {
                obj.insert(
                    "metadata".to_string(),
                    serde_json::json!({"redacted": format!("tool-metadata:{message_id}")}),
                );
            }
        }
    }
}

fn sanitize_assistant_part(part: &mut Value, message_id: &str) {
    let Some(obj) = part.as_object_mut() else {
        return;
    };
    let ty = obj.get("type").and_then(|v| v.as_str()).unwrap_or("").to_string();
    match ty.as_str() {
        "text" => {
            redact_text_field(obj, "text", "text", message_id);
            redact_native_field(obj, &format!("text-native:{message_id}"));
        }
        "reasoning" => {
            redact_text_field(obj, "text", "reasoning", message_id);
            redact_native_field(obj, &format!("reasoning-native:{message_id}"));
        }
        _ => {
            redact_native_field(obj, &format!("tool-native:{message_id}"));
            if let Some(state) = obj.get_mut("state") {
                sanitize_tool_state(state, message_id);
            }
        }
    }
}

/// Port of upstream `sanitizeMessage`: schemaless-defensive — fields with
/// unexpected types are left as stored, missing fields stay missing.
fn sanitize_message(message: &mut Value) {
    let Some(obj) = message.as_object_mut() else {
        return;
    };
    let id = obj.get("id").and_then(|v| v.as_str()).unwrap_or("").to_string();
    let ty = obj.get("type").and_then(|v| v.as_str()).unwrap_or("").to_string();
    redact_metadata_field(obj, "metadata", "message-metadata", &id);
    match ty.as_str() {
        "user" => {
            redact_text_field(obj, "text", "text", &id);
            if let Some(files) = obj.get_mut("files").and_then(|v| v.as_array_mut()) {
                for (index, file) in files.iter_mut().enumerate() {
                    let Some(file) = file.as_object_mut() else {
                        continue;
                    };
                    let index = index.to_string();
                    file.insert("data".to_string(), Value::String(String::new()));
                    file.insert("source".to_string(), serde_json::json!({"type": "inline"}));
                    redact_text_field(file, "name", "file-name", &index);
                    redact_text_field(file, "description", "file-description", &index);
                    redact_mention_text(file, "file-mention", &index);
                }
            }
            if let Some(agents) = obj.get_mut("agents").and_then(|v| v.as_array_mut()) {
                for (index, agent) in agents.iter_mut().enumerate() {
                    let Some(agent) = agent.as_object_mut() else {
                        continue;
                    };
                    let index = index.to_string();
                    redact_text_field(agent, "name", "agent-name", &index);
                    redact_mention_text(agent, "agent-mention", &index);
                }
            }
            if let Some(skills) = obj.get_mut("skills").and_then(|v| v.as_array_mut()) {
                for (index, skill) in skills.iter_mut().enumerate() {
                    let Some(skill) = skill.as_object_mut() else {
                        continue;
                    };
                    let index = index.to_string();
                    redact_text_field(skill, "name", "skill-name", &index);
                    redact_text_field(skill, "text", "skill", &index);
                    redact_mention_text(skill, "skill-mention", &index);
                }
            }
        }
        "synthetic" => {
            redact_text_field(obj, "text", "synthetic", &id);
            redact_text_field(obj, "description", "synthetic-description", &id);
        }
        "system" => redact_text_field(obj, "text", "system", &id),
        "skill" => redact_text_field(obj, "text", "skill", &id),
        "shell" => {
            redact_text_field(obj, "command", "shell-command", &id);
            if let Some(output) = obj.get_mut("output").and_then(|v| v.as_object_mut()) {
                redact_text_field(output, "output", "shell-output", &id);
            }
        }
        "assistant" => {
            if let Some(content) = obj.get_mut("content").and_then(|v| v.as_array_mut()) {
                for part in content {
                    sanitize_assistant_part(part, &id);
                }
            }
        }
        "compaction" => {
            let status = obj.get("status").and_then(|v| v.as_str()).unwrap_or("").to_string();
            if status != "failed" {
                redact_text_field(obj, "summary", "compaction-summary", &id);
                if status == "completed" {
                    redact_metadata_field(obj, "native", "compaction-native", &id);
                }
            }
        }
        _ => {}
    }
}

fn sanitize_info(info: &mut Value) {
    let Some(obj) = info.as_object_mut() else {
        return;
    };
    let id = obj.get("id").and_then(|v| v.as_str()).unwrap_or("").to_string();
    redact_text_field(obj, "title", "session-title", &id);
    redact_metadata_field(obj, "metadata", "session-metadata", &id);
    if let Some(location) = obj.get_mut("location").and_then(|v| v.as_object_mut()) {
        if let Some(Value::String(directory)) = location.get_mut("directory") {
            let redacted = redact_value("session-directory", &id, directory.as_str());
            *directory = format!("/{redacted}");
        }
    }
    if let Some(files) = obj
        .get_mut("revert")
        .and_then(|v| v.as_object_mut())
        .and_then(|revert| revert.get_mut("files"))
        .and_then(|v| v.as_array_mut())
    {
        for (index, file) in files.iter_mut().enumerate() {
            let Some(file) = file.as_object_mut() else {
                continue;
            };
            let index = index.to_string();
            redact_text_field(file, "file", "revert-file", &index);
            redact_text_field(file, "patch", "revert-patch", &index);
        }
    }
}

/// Port of upstream `sanitize` (transfer.ts): redact titles, message text,
/// file data, paths and metadata in an `{info, messages}` export in place.
fn sanitize_export(data: &mut Value) {
    let Some(obj) = data.as_object_mut() else {
        return;
    };
    if let Some(info) = obj.get_mut("info") {
        sanitize_info(info);
    }
    if let Some(messages) = obj.get_mut("messages").and_then(|v| v.as_array_mut()) {
        for message in messages {
            sanitize_message(message);
        }
    }
}

#[derive(Default)]
struct PreparedSessionJson {
    model: Option<String>,
    tokens: Option<String>,
    location: Option<String>,
    metadata: Option<String>,
    permissions: Option<String>,
    revert: Option<String>,
    fork_boundary: Option<String>,
    summary_diffs: Option<String>,
}

fn prepare_session_json(s: &Value) -> PreparedSessionJson {
    PreparedSessionJson {
        model: s.get("model").map(|v| v.to_string()),
        tokens: s.get("tokens").map(|v| v.to_string()),
        location: s.get("location").map(|v| v.to_string()),
        metadata: s.get("metadata").map(|v| v.to_string()),
        permissions: s.get("permissions").map(|v| v.to_string()),
        revert: s.get("revert").filter(|v| !v.is_null()).map(|v| v.to_string()),
        fork_boundary: s.pointer("/fork/boundary").map(|v| v.to_string()),
        summary_diffs: s.get("summary").and_then(|v| v.get("diffs")).map(|v| v.to_string()),
    }
}

fn session_upsert_on(conn: &Connection, s: &Value) -> rusqlite::Result<usize> {
    let prepared = prepare_session_json(s);
    session_upsert_prepared_on(conn, s, &prepared)
}

fn session_upsert_prepared_on(conn: &Connection, s: &Value, prepared: &PreparedSessionJson) -> rusqlite::Result<usize> {
    let mut stmt = conn.prepare_cached(
        "INSERT INTO sessions(id,project_id,directory,agent,model_json,title,cost,tokens_json,time_created,time_updated,parent_id,location_json,metadata_json,permissions_json,time_archived,revert_json,workspace_id,idle_outcome,time_busy,time_idle,time_viewed,fork_session_id,fork_boundary,path,time_compacting,time_suspended,resume_attempts,slug,version,share_url,summary_additions,summary_deletions,summary_files,summary_diffs)
         VALUES(?1,?2,?3,?4,?5,?6,?7,?8,?9,?10,?11,?12,?13,?14,?15,?16,?17,?18,?19,?20,?21,?22,?23,?24,?25,?26,COALESCE(?27,0),?28,?29,?30,?31,?32,?33,?34)
         ON CONFLICT(id) DO UPDATE SET directory=COALESCE(excluded.directory, sessions.directory), agent=excluded.agent, model_json=excluded.model_json, title=excluded.title, cost=excluded.cost, tokens_json=excluded.tokens_json, time_updated=excluded.time_updated, parent_id=excluded.parent_id, location_json=excluded.location_json, metadata_json=excluded.metadata_json, permissions_json=excluded.permissions_json, time_archived=excluded.time_archived, revert_json=COALESCE(excluded.revert_json, sessions.revert_json), workspace_id=excluded.workspace_id, idle_outcome=excluded.idle_outcome, time_busy=excluded.time_busy, time_idle=excluded.time_idle, time_viewed=excluded.time_viewed, fork_session_id=excluded.fork_session_id, fork_boundary=excluded.fork_boundary, path=excluded.path, time_compacting=COALESCE(excluded.time_compacting, sessions.time_compacting), slug=COALESCE(excluded.slug, sessions.slug), version=COALESCE(excluded.version, sessions.version), share_url=COALESCE(excluded.share_url, sessions.share_url), summary_additions=COALESCE(excluded.summary_additions, sessions.summary_additions), summary_deletions=COALESCE(excluded.summary_deletions, sessions.summary_deletions), summary_files=COALESCE(excluded.summary_files, sessions.summary_files), summary_diffs=COALESCE(excluded.summary_diffs, sessions.summary_diffs)",
    )?;
    stmt.execute(rusqlite::params![
        s.get("id").and_then(|v| v.as_str()),
        s.get("projectID").and_then(|v| v.as_str()),
        s.get("directory")
            .and_then(|v| v.as_str())
            .or_else(|| s.pointer("/location/directory").and_then(|v| v.as_str())),
        s.get("agent").and_then(|v| v.as_str()),
        prepared.model.as_deref(),
        s.get("title").and_then(|v| v.as_str()),
        s.get("cost").and_then(|v| v.as_f64()).unwrap_or(0.0),
        prepared.tokens.as_deref(),
        s.pointer("/time/created").and_then(|v| v.as_i64()).unwrap_or(0),
        s.pointer("/time/updated").and_then(|v| v.as_i64()).unwrap_or(0),
        s.get("parentID").and_then(|v| v.as_str()),
        prepared.location.as_deref(),
        prepared.metadata.as_deref(),
        prepared.permissions.as_deref(),
        s.pointer("/time/archived").and_then(|v| v.as_i64()),
        // Absent/null `revert` leaves any stored revert state intact
        // (COALESCE above); clearing is `Db::set_revert(None)`.
        prepared.revert.as_deref(),
        s.pointer("/location/workspaceID").and_then(|v| v.as_str()),
        s.get("outcome").and_then(|v| v.as_str()),
        s.pointer("/time/busy").and_then(|v| v.as_i64()),
        s.pointer("/time/idle").and_then(|v| v.as_i64()),
        s.pointer("/time/viewed").and_then(|v| v.as_i64()),
        s.pointer("/fork/sessionID").and_then(|v| v.as_str()),
        prepared.fork_boundary.as_deref(),
        s.get("subpath").and_then(|v| v.as_str()),
        s.pointer("/time/compacting").and_then(|v| v.as_i64()),
        // Claim/attempt columns are owned by the dedicated execution-claim
        // SQL methods and must never be overwritten by session projections.
        // `resume_attempts` is NULL on insert (COALESCE to 0) and the conflict
        // clause leaves it untouched, so recovery retries are never reset.
        Option::<i64>::None,
        Option::<i64>::None,
        s.get("slug").and_then(|v| v.as_str()),
        s.get("version").and_then(|v| v.as_str()),
        s.get("shareURL").and_then(|v| v.as_str()),
        s.get("summary").and_then(|v| v.pointer("/additions")).and_then(|v| v.as_i64()),
        s.get("summary").and_then(|v| v.pointer("/deletions")).and_then(|v| v.as_i64()),
        s.get("summary").and_then(|v| v.pointer("/files")).and_then(|v| v.as_i64()),
        prepared.summary_diffs.as_deref(),
    ])
}

fn message_insert_on(conn: &Connection, session_id: &str, msg: &Value) -> rusqlite::Result<usize> {
    let data_json = msg.to_string();
    message_insert_json_on(conn, session_id, msg, &data_json)
}

fn message_insert_json_on(conn: &Connection, session_id: &str, msg: &Value, data_json: &str) -> rusqlite::Result<usize> {
    let created = msg.pointer("/time/created").and_then(|v| v.as_i64()).unwrap_or(0);
    // `seq` is persisted when the JSON carries it (values round-tripped
    // from the compat view); otherwise the engine assigns it here:
    // `max(effective seq) + 1` per session, evaluated inside the INSERT
    // statement itself so the read-max/write sequence is atomic against
    // other connections (mirrors the compat trigger's assignment).
    // Effective seq is `COALESCE(seq, rowid)` so not-yet-backfilled
    // pre-change rows count at their view value. This keeps every
    // Rust-written row non-NULL in `seq`, which is what lets the durable
    // listings `ORDER BY seq` on `idx_messages_session_seq` instead of
    // sorting by `rowid` in a temp B-tree. `time_updated` falls back to
    // `time_created` when the JSON carries no `time.updated`.
    let seq = msg.get("seq").and_then(|v| v.as_i64());
    let updated = msg.pointer("/time/updated").and_then(|v| v.as_i64()).unwrap_or(created);
    let mut stmt = conn.prepare_cached(
        "INSERT OR REPLACE INTO messages(id,session_id,data_json,time_created,seq,time_updated) \
         VALUES(?1,?2,?3,?4,COALESCE(?5,(SELECT COALESCE(MAX(COALESCE(seq,rowid)),0)+1 FROM messages WHERE session_id=?2)),?6)",
    )?;
    stmt.execute(rusqlite::params![
        msg.get("id").and_then(|v| v.as_str()),
        session_id,
        data_json,
        created,
        seq,
        updated
    ])
}

const BLOB_CATALOG_COLUMNS: &str = "id, hash, mime, size, created, metadata_json";

/// Extended catalog columns (r10 durability): legacy 0-5 above stay first so
/// `blob_catalog_from_row` indices are unchanged; 6-9 are the wire fields
/// that used to exist only in the in-memory blob list and vanished on
/// restart (`name`, `session_id`, `type`, `updated`).
const BLOB_CATALOG_WIRE_COLUMNS: &str = "id, hash, mime, size, created, metadata_json, name, session_id, type, updated";

/// Row -> blob catalog JSON: `{id, hash, mime, size, time:{created}}`, plus
/// `metadata` only when a non-null metadata value is stored.
fn blob_catalog_from_row(row: &rusqlite::Row<'_>) -> rusqlite::Result<Value> {
    let id: Option<String> = row.get(0)?;
    let hash: Option<String> = row.get(1)?;
    let mime: Option<String> = row.get(2)?;
    let size: i64 = row.get::<_, Option<i64>>(3)?.unwrap_or(0);
    let created: i64 = row.get::<_, Option<i64>>(4)?.unwrap_or(0);
    let mut v = serde_json::json!({
        "id": id.unwrap_or_default(), "hash": hash.unwrap_or_default(),
        "mime": mime.unwrap_or_default(), "size": size, "time": {"created": created}
    });
    if let Some(metadata) = row
        .get::<_, Option<String>>(5)?
        .and_then(|s| serde_json::from_str::<Value>(&s).ok())
        .filter(|v| !v.is_null())
    {
        v["metadata"] = metadata;
    }
    Ok(v)
}

/// `Blob.Info.type` from the mime prefix, mirroring `routes_misc`
/// (`image/`->image, `video/`->video, `audio/`->audio, else file). Used for
/// rows written before the `type` column existed (or written via the old
/// `put_catalog`, which never stored a type).
fn blob_type_for_mime(mime: &str) -> &'static str {
    if mime.starts_with("image/") {
        "image"
    } else if mime.starts_with("video/") {
        "video"
    } else if mime.starts_with("audio/") {
        "audio"
    } else {
        "file"
    }
}

/// One persisted `session_asset` row (upstream `SessionAssetTable`).
#[derive(Debug, Clone, PartialEq)]
pub struct SessionAssetRow {
    pub id: String,
    pub session_id: String,
    pub message_id: String,
    pub seq: i64,
    pub position: i64,
    pub call_id: Option<String>,
    pub source: String,
    pub kind: String,
    pub mime: String,
    pub name: Option<String>,
    pub key: String,
    pub blob_id: Option<String>,
    pub path: Option<String>,
    pub environment_id: Option<String>,
    pub bytes: Option<i64>,
    pub width: Option<i64>,
    pub height: Option<i64>,
    pub duration_ms: Option<i64>,
    pub text: Option<String>,
    pub time_created: i64,
    pub time_updated: i64,
}

#[derive(Debug, Clone, PartialEq)]
pub struct SessionAssetBlob {
    pub id: String,
    pub bytes: i64,
}

#[derive(Debug, Clone, Default)]
pub struct SessionAssetDiff {
    pub added: Vec<SessionAssetRow>,
    pub updated: Vec<SessionAssetRow>,
    pub removed: Vec<SessionAssetRow>,
}

const SESSION_ASSET_COLUMNS: &str = "id, session_id, message_id, seq, position, call_id, source, type, mime, name, key, blob_id, path, environment_id, bytes, width, height, duration_ms, text, time_created, time_updated";

fn session_asset_row_from_row(row: &rusqlite::Row<'_>) -> rusqlite::Result<SessionAssetRow> {
    Ok(SessionAssetRow {
        id: row.get(0)?,
        session_id: row.get(1)?,
        message_id: row.get(2)?,
        seq: row.get(3)?,
        position: row.get(4)?,
        call_id: row.get(5)?,
        source: row.get(6)?,
        kind: row.get(7)?,
        mime: row.get(8)?,
        name: row.get(9)?,
        key: row.get(10)?,
        blob_id: row.get(11)?,
        path: row.get(12)?,
        environment_id: row.get(13)?,
        bytes: row.get(14)?,
        width: row.get(15)?,
        height: row.get(16)?,
        duration_ms: row.get(17)?,
        text: row.get(18)?,
        time_created: row.get(19)?,
        time_updated: row.get(20)?,
    })
}

fn load_session_asset_rows_on(conn: &Connection, session_id: &str) -> rusqlite::Result<Vec<SessionAssetRow>> {
    let sql = format!("SELECT {SESSION_ASSET_COLUMNS} FROM session_asset WHERE session_id = ?1 ORDER BY seq ASC, position ASC");
    let mut stmt = conn.prepare(&sql)?;
    let rows = stmt.query_map([session_id], session_asset_row_from_row)?;
    rows.collect()
}

fn same_asset_row(current: &SessionAssetRow, next: &SessionAssetRow) -> bool {
    current.seq == next.seq
        && current.position == next.position
        && current.call_id == next.call_id
        && current.source == next.source
        && current.kind == next.kind
        && current.mime == next.mime
        && current.name == next.name
        && current.key == next.key
        && current.blob_id == next.blob_id
        && current.path == next.path
        && current.bytes == next.bytes
        && current.width == next.width
        && current.height == next.height
        && current.duration_ms == next.duration_ms
        && current.text == next.text
        && current.environment_id == next.environment_id
        && current.time_created == next.time_created
}

/// Decoded blob list cursor anchor (upstream `BlobStore.ListAnchor`). The
/// handlers encode/decode the opaque base64url string; storage uses the
/// fields for keyset pagination and carries the filter in the cursor.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BlobListAnchor {
    pub session_id: Option<String>,
    pub mime: Option<String>,
    pub time: i64,
    pub id: String,
    /// `true` when `direction == "previous"` (rows newer than the anchor).
    pub previous: bool,
}

/// Row (selected with `BLOB_CATALOG_WIRE_COLUMNS`) -> full `Blob.Info` wire
/// Value, durable across restart: base `{id, type, mime, bytes, size,
/// time:{created, updated}}`, where `bytes` is the upstream field name and
/// `size` is the same byte count under the legacy catalog name (an integer,
/// NOT upstream `Blob.Size{width,height}` — a handler echoing this Value as
/// HTTP `Blob.Info` verbatim must drop/rename `hash` and `size`). `hash`
/// only when a non-empty hash is stored; `name`/`sessionID` only when
/// stored (NULL = absent, never emitted as null); `metadata` only when a
/// non-null value is stored; `type` falls back to the mime prefix and
/// `time.updated` falls back to `time.created` for legacy rows.
fn blob_catalog_wire_from_row(row: &rusqlite::Row<'_>) -> rusqlite::Result<Value> {
    let id: Option<String> = row.get(0)?;
    let hash: Option<String> = row.get(1)?;
    let mime: Option<String> = row.get(2)?;
    let size: i64 = row.get::<_, Option<i64>>(3)?.unwrap_or(0);
    let created: i64 = row.get::<_, Option<i64>>(4)?.unwrap_or(0);
    let name: Option<String> = row.get(6)?;
    let session_id: Option<String> = row.get(7)?;
    let stored_type: Option<String> = row.get(8)?;
    let updated: i64 = row.get::<_, Option<i64>>(9)?.unwrap_or(created);
    let mime_str = mime.as_deref().unwrap_or_default();
    let blob_type = stored_type
        .filter(|t| !t.is_empty())
        .unwrap_or_else(|| blob_type_for_mime(mime_str).to_string());
    let mut v = serde_json::json!({
        "id": id.unwrap_or_default(), "type": blob_type, "mime": mime_str,
        "bytes": size, "size": size, "time": {"created": created, "updated": updated}
    });
    let Some(obj) = v.as_object_mut() else {
        return Ok(v);
    };
    if let Some(hash) = hash.filter(|h| !h.is_empty()) {
        obj.insert("hash".to_string(), Value::String(hash));
    }
    if let Some(name) = name {
        obj.insert("name".to_string(), Value::String(name));
    }
    if let Some(session_id) = session_id {
        obj.insert("sessionID".to_string(), Value::String(session_id));
    }
    if let Some(metadata) = row
        .get::<_, Option<String>>(5)?
        .and_then(|s| serde_json::from_str::<Value>(&s).ok())
        .filter(|v| !v.is_null())
    {
        obj.insert("metadata".to_string(), metadata);
    }
    Ok(v)
}

/// Add an additive column, tolerating only SQLite's duplicate-column error
/// (fresh DBs already carry the column). Any other storage failure aborts
/// open instead of leaving a half-migrated schema.
fn add_column_if_missing(conn: &Connection, table: &str, column_def: &str) -> anyhow::Result<()> {
    if let Err(error) = conn.execute(&format!("ALTER TABLE {table} ADD COLUMN {column_def}"), []) {
        if !error.to_string().to_ascii_lowercase().contains("duplicate column name") {
            return Err(anyhow::Error::new(error).context(format!("migrate {table}: add column {column_def}")));
        }
    }
    Ok(())
}

/// Additive `messages` migration (G4): real `seq` + `time_updated` columns
/// so the compat view stops discarding the values upstream-shaped inserts
/// provide. Duplicate-column errors are ignored (fresh DBs already carry
/// the columns in their CREATE TABLE). Existing rows are backfilled with
/// exactly what the old view derived (`seq = rowid`,
/// `time_updated = time_created`), and the per-session unique index is
/// created after the backfill (rowids are globally unique, so the
/// backfill itself can never violate it). Every statement is best-effort:
/// a pathological pre-existing DB (e.g. a hand-edited stored `seq` equal
/// to a later NULL-`seq` row's rowid in the same session) must still open
/// — such rows keep NULL `seq` and the view's `COALESCE(seq, rowid)`
/// yields the same value the backfill would have written. Rows written
/// by the Rust path no longer stay NULL between opens: `message_insert_on`
/// assigns `seq = max(effective seq) + 1` per session at insert time, so
/// the backfill here now only fires for pre-change rows and direct-table
/// writers. The durable listings order by the stored `seq` (NULLs last,
/// for any such residue), and the insert trigger's duplicate check
/// compares against that same coalesced value.
fn migrate_messages(conn: &Connection) -> anyhow::Result<()> {
    for col in ["seq INTEGER", "time_updated INTEGER"] {
        add_column_if_missing(conn, "messages", col)?;
    }
    conn.execute("UPDATE messages SET seq = rowid WHERE seq IS NULL", [])?;
    conn.execute("UPDATE messages SET time_updated = time_created WHERE time_updated IS NULL", [])?;
    if let Err(error) = conn.execute(
        "CREATE UNIQUE INDEX IF NOT EXISTS idx_messages_session_seq ON messages(session_id, seq)",
        [],
    ) {
        // Preserve the documented tolerance for a hand-edited legacy DB whose
        // stored seq collides with a later row's rowid; unrelated failures
        // still abort open.
        if !error.to_string().to_ascii_lowercase().contains("unique constraint failed") {
            return Err(anyhow::Error::new(error).context("migrate messages: unique seq index"));
        }
        tracing::warn!(%error, "legacy messages seq conflict; keeping rows with NULL seq for view coalescing");
    }
    Ok(())
}

/// Upstream-schema compatibility views (`blob`, `session_message`) with
/// INSTEAD OF INSERT triggers, so external tools/tests writing the
/// upstream table shapes land in our `blobs`/`messages` tables.
///
/// The views/triggers are dropped and recreated on every open (rather
/// than `IF NOT EXISTS`): a DB created by an older binary carries the old
/// definitions, and `CREATE ... IF NOT EXISTS` would keep the lossy
/// `session_message` view/trigger forever. Recreation is cheap and runs
/// at open, before any seeding. Errors are swallowed per statement, as
/// before (e.g. a real upstream *table* squatting on the `blob`/
/// `session_message` name makes DROP VIEW fail; the CREATEs then no-op).
///
/// The `session_message` trigger (G4) persists `NEW.seq`/`NEW.time_updated`
/// into the real `messages` columns (auto-assigning `seq = max(seq)+1`
/// per session when omitted, `time_updated = time_created` when omitted)
/// and rejects, via `RAISE(ABORT)` (a constraint error, statement rolled
/// back): inserts whose `session_id` has no `sessions` row (upstream:
/// FK to `session`), and inserts reusing a `(session_id, seq)` already
/// held by a *different* message (upstream: unique index
/// `session_message_session_seq_idx`). The duplicate check uses the
/// view's effective seq (`COALESCE(seq, rowid)`) so it also catches
/// collisions with not-yet-backfilled Rust-written rows; re-inserting
/// the *same* message id with its own seq stays allowed (`INSERT OR
/// REPLACE` update semantics, as before). The unique index on
/// `messages(session_id, seq)` (see [`migrate_messages`]) is the
/// backstop for writers that bypass the view.
fn compat_views(conn: &Connection) {
    for stmt in [
        "DROP TRIGGER IF EXISTS session_message_insert_compat",
        "DROP TRIGGER IF EXISTS session_message_delete_compat",
        "DROP TRIGGER IF EXISTS blob_insert_compat",
        "DROP TRIGGER IF EXISTS session_v2_update_compat",
        "DROP TRIGGER IF EXISTS session_part_delete_compat",
        "DROP VIEW IF EXISTS session_message",
        "DROP VIEW IF EXISTS session_v2",
        "DROP VIEW IF EXISTS session_part",
        "DROP VIEW IF EXISTS blob",
        "CREATE VIEW blob AS SELECT hash, mime, length(data) AS bytes, data, created AS time_created FROM blobs",
        "CREATE TRIGGER blob_insert_compat INSTEAD OF INSERT ON blob BEGIN
           INSERT OR REPLACE INTO blobs(hash, mime, data, created) VALUES(NEW.hash, NEW.mime, NEW.data, NEW.time_created);
         END",
        "CREATE VIEW session_message AS SELECT id, session_id, json_extract(data_json, '$.type') AS type, COALESCE(seq, rowid) AS seq, time_created, COALESCE(time_updated, time_created) AS time_updated, data_json AS data FROM messages",
        "CREATE TRIGGER session_message_insert_compat INSTEAD OF INSERT ON session_message BEGIN
           SELECT RAISE(ABORT, 'FOREIGN KEY constraint failed: session_message.session_id references sessions.id')
             WHERE NOT EXISTS (SELECT 1 FROM sessions WHERE id = NEW.session_id);
           SELECT RAISE(ABORT, 'UNIQUE constraint failed: session_message.session_id, session_message.seq')
             WHERE NEW.seq IS NOT NULL
               AND EXISTS (SELECT 1 FROM messages WHERE session_id = NEW.session_id AND id IS NOT NEW.id AND COALESCE(seq, rowid) = NEW.seq);
           INSERT OR REPLACE INTO messages(id, session_id, data_json, time_created, seq, time_updated)
             VALUES(NEW.id, NEW.session_id, json_set(NEW.data, '$.id', NEW.id, '$.type', NEW.type), NEW.time_created,
                    COALESCE(NEW.seq, (SELECT COALESCE(MAX(COALESCE(seq, rowid)), 0) + 1 FROM messages WHERE session_id = NEW.session_id)),
                    COALESCE(NEW.time_updated, NEW.time_created));
         END",
        "CREATE TRIGGER session_message_delete_compat INSTEAD OF DELETE ON session_message BEGIN
           DELETE FROM messages WHERE id = OLD.id;
         END",
        "CREATE VIEW session_v2 AS SELECT
           id, project_id, workspace_id, parent_id, fork_session_id, fork_boundary, slug, directory, path,
           title, version, share_url, summary_additions, summary_deletions, summary_files, summary_diffs,
           metadata_json AS metadata, cost,
           COALESCE(CAST(json_extract(tokens_json, '$.input') AS INTEGER), 0) AS tokens_input,
           COALESCE(CAST(json_extract(tokens_json, '$.output') AS INTEGER), 0) AS tokens_output,
           COALESCE(CAST(json_extract(tokens_json, '$.reasoning') AS INTEGER), 0) AS tokens_reasoning,
           COALESCE(CAST(json_extract(tokens_json, '$.cache.read') AS INTEGER), 0) AS tokens_cache_read,
           COALESCE(CAST(json_extract(tokens_json, '$.cache.write') AS INTEGER), 0) AS tokens_cache_write,
           revert_json AS revert, permissions_json AS permission, agent, model_json AS model,
           time_created, time_updated, time_busy, time_idle, time_viewed, idle_outcome,
           time_compacting, time_archived, time_suspended, resume_attempts, doorbell
         FROM sessions",
        "CREATE TRIGGER session_v2_update_compat INSTEAD OF UPDATE ON session_v2 BEGIN
           UPDATE sessions SET
             project_id = CASE WHEN NEW.project_id IS NOT OLD.project_id THEN NEW.project_id ELSE project_id END,
             workspace_id = CASE WHEN NEW.workspace_id IS NOT OLD.workspace_id THEN NEW.workspace_id ELSE workspace_id END,
             parent_id = CASE WHEN NEW.parent_id IS NOT OLD.parent_id THEN NEW.parent_id ELSE parent_id END,
             fork_session_id = CASE WHEN NEW.fork_session_id IS NOT OLD.fork_session_id THEN NEW.fork_session_id ELSE fork_session_id END,
             fork_boundary = CASE WHEN NEW.fork_boundary IS NOT OLD.fork_boundary THEN NEW.fork_boundary ELSE fork_boundary END,
             slug = CASE WHEN NEW.slug IS NOT OLD.slug THEN NEW.slug ELSE slug END,
             directory = CASE WHEN NEW.directory IS NOT OLD.directory THEN NEW.directory ELSE directory END,
             path = CASE WHEN NEW.path IS NOT OLD.path THEN NEW.path ELSE path END,
             title = CASE WHEN NEW.title IS NOT OLD.title THEN NEW.title ELSE title END,
             version = CASE WHEN NEW.version IS NOT OLD.version THEN NEW.version ELSE version END,
             share_url = CASE WHEN NEW.share_url IS NOT OLD.share_url THEN NEW.share_url ELSE share_url END,
             summary_additions = CASE WHEN NEW.summary_additions IS NOT OLD.summary_additions THEN NEW.summary_additions ELSE summary_additions END,
             summary_deletions = CASE WHEN NEW.summary_deletions IS NOT OLD.summary_deletions THEN NEW.summary_deletions ELSE summary_deletions END,
             summary_files = CASE WHEN NEW.summary_files IS NOT OLD.summary_files THEN NEW.summary_files ELSE summary_files END,
             summary_diffs = CASE WHEN NEW.summary_diffs IS NOT OLD.summary_diffs THEN NEW.summary_diffs ELSE summary_diffs END,
             metadata_json = CASE WHEN NEW.metadata IS NOT OLD.metadata THEN NEW.metadata ELSE metadata_json END,
             cost = CASE WHEN NEW.cost IS NOT OLD.cost THEN NEW.cost ELSE cost END,
             tokens_json = CASE WHEN NEW.tokens_input IS NOT OLD.tokens_input OR NEW.tokens_output IS NOT OLD.tokens_output OR NEW.tokens_reasoning IS NOT OLD.tokens_reasoning OR NEW.tokens_cache_read IS NOT OLD.tokens_cache_read OR NEW.tokens_cache_write IS NOT OLD.tokens_cache_write
               THEN json_set(COALESCE(tokens_json, '{}'), '$.input', COALESCE(NEW.tokens_input, 0), '$.output', COALESCE(NEW.tokens_output, 0), '$.reasoning', COALESCE(NEW.tokens_reasoning, 0), '$.cache.read', COALESCE(NEW.tokens_cache_read, 0), '$.cache.write', COALESCE(NEW.tokens_cache_write, 0))
               ELSE tokens_json END,
             revert_json = CASE WHEN NEW.revert IS NOT OLD.revert THEN NEW.revert ELSE revert_json END,
             permissions_json = CASE WHEN NEW.permission IS NOT OLD.permission THEN NEW.permission ELSE permissions_json END,
             agent = CASE WHEN NEW.agent IS NOT OLD.agent THEN NEW.agent ELSE agent END,
             model_json = CASE WHEN NEW.model IS NOT OLD.model THEN NEW.model ELSE model_json END,
             time_created = CASE WHEN NEW.time_created IS NOT OLD.time_created THEN NEW.time_created ELSE time_created END,
             time_updated = CASE WHEN NEW.time_updated IS NOT OLD.time_updated THEN NEW.time_updated ELSE time_updated END,
             time_busy = CASE WHEN NEW.time_busy IS NOT OLD.time_busy THEN NEW.time_busy ELSE time_busy END,
             time_idle = CASE WHEN NEW.time_idle IS NOT OLD.time_idle THEN NEW.time_idle ELSE time_idle END,
             time_viewed = CASE WHEN NEW.time_viewed IS NOT OLD.time_viewed THEN NEW.time_viewed ELSE time_viewed END,
             idle_outcome = CASE WHEN NEW.idle_outcome IS NOT OLD.idle_outcome THEN NEW.idle_outcome ELSE idle_outcome END,
             time_compacting = CASE WHEN NEW.time_compacting IS NOT OLD.time_compacting THEN NEW.time_compacting ELSE time_compacting END,
             time_archived = CASE WHEN NEW.time_archived IS NOT OLD.time_archived THEN NEW.time_archived ELSE time_archived END,
             time_suspended = CASE WHEN NEW.time_suspended IS NOT OLD.time_suspended THEN NEW.time_suspended ELSE time_suspended END,
             resume_attempts = CASE WHEN NEW.resume_attempts IS NOT OLD.resume_attempts THEN NEW.resume_attempts ELSE resume_attempts END,
             doorbell = CASE WHEN NEW.doorbell IS NOT OLD.doorbell THEN NEW.doorbell ELSE doorbell END
           WHERE id = OLD.id;
         END",
        "CREATE VIEW session_part AS SELECT NULL AS message_id, NULL AS session_id, NULL AS type, NULL AS data WHERE 0",
        "CREATE TRIGGER session_part_delete_compat INSTEAD OF DELETE ON session_part BEGIN
           SELECT 1;
         END",
    ] {
        let _ = conn.execute_batch(stmt);
    }
}

/// Add the r10 `blob_catalog` columns to a pre-existing DB (duplicate-column
/// errors ignored, same guard pattern as the `sessions` ALTERs in `open`).
/// Legacy rows keep NULLs; the wire mapper derives `type` from `mime` and
/// `updated` from `created` for them.
fn migrate_blob_catalog(conn: &Connection) -> anyhow::Result<()> {
    for col in ["name TEXT", "session_id TEXT", "type TEXT", "updated INTEGER"] {
        add_column_if_missing(conn, "blob_catalog", col)?;
    }
    Ok(())
}

/// Current schema version, stamped into both `PRAGMA user_version` and the
/// `schema_meta` `version` row (kept in sync by [`stamp_schema_version`]).
/// Bump stepwise when a future migration changes shape; never downgrade.
const SCHEMA_VERSION: i64 = 1;

/// Explicit per-connection pragmas (G10/G12), applied at every open instead
/// of relying on SQLite defaults:
///
/// - `journal_mode=WAL` (file DBs only; verified by read-back — an
///   `execute_batch` alone silently leaves `delete` on filesystems without
///   WAL support, so a non-`wal` result is an error, not a silent fallback).
/// - `synchronous=NORMAL`, matching upstream (`database.ts`): in WAL this
///   survives process crash/kill, but an OS/power failure can lose the most
///   recent uncheckpointed commits — accepted tradeoff vs SQLite's FULL
///   default for the many small writes this DB takes; do not "fix" to FULL
///   without measuring.
/// - `busy_timeout=5000` (per-connection; covers external writers — the
///   single `Mutex<Connection>` cannot contend with itself).
/// - `foreign_keys=OFF` is intentional: no FKs are declared anywhere in
///   this schema, and `delete_session`'s manual cascade is the only
///   cleanup. Enabling it would be a no-op today and would only bite if
///   FKs were added without also adding cascades.
fn apply_pragmas(conn: &Connection, file_backed: bool) -> anyhow::Result<()> {
    if file_backed {
        conn.execute_batch("PRAGMA journal_mode=WAL;")?;
        let mode: String = conn.query_row("PRAGMA journal_mode", [], |r| r.get(0))?;
        anyhow::ensure!(
            mode.eq_ignore_ascii_case("wal"),
            "journal_mode=WAL requested but got {mode:?} (filesystem without WAL support?)"
        );
    }
    conn.execute_batch("PRAGMA busy_timeout=5000; PRAGMA synchronous=NORMAL; PRAGMA foreign_keys=OFF;")?;
    Ok(())
}

/// Test-support seam for deterministic `SQLITE_FULL` black-box legs
/// (upstream `defect-response.test.ts:55` seeds `PRAGMA max_page_count`
/// on the server's own connection; a spawned server's connection is
/// unreachable from tests, so the cap is supplied via env instead):
/// when `OPENCODE_RUST_MAX_PAGE_COUNT` parses to a positive integer,
/// apply `PRAGMA max_page_count=<n>` on this connection. Applied at
/// the end of [`Db::open`] (file DBs only — `in_memory` never calls
/// this), after schema creation/migrations, so a capped restart of an
/// existing DB still opens cleanly and only subsequent writes that
/// need a new page fail with `SQLITE_FULL` (SQLite never shrinks the
/// limit below the current size). Unset, unparsable, zero or negative
/// values are a no-op: default behaviour is byte-identical.
fn apply_env_max_page_count(conn: &Connection) -> anyhow::Result<()> {
    let Some(limit) = crate::types::env_var_compat("OPENCODE_RUST_MAX_PAGE_COUNT")
        .ok()
        .and_then(|value| value.trim().parse::<i64>().ok())
        .filter(|limit| *limit > 0)
    else {
        return Ok(());
    };
    conn.execute_batch(&format!("PRAGMA max_page_count={limit};"))?;
    Ok(())
}

/// Upstream-compatible `credential` table (see upstream
/// `credential/sql.ts` and migration `20260611192811_lush_chimera`).
/// Created on every open for new and pre-existing DBs; `value` stores the
/// JSON encoding of a `Credential.Value` (`key`/`oauth`/`external`).
const CREDENTIAL_COLUMNS: &str = "id, integration_id, label, value, active, time_created, time_updated";

fn ensure_credential_schema(conn: &Connection) -> anyhow::Result<()> {
    conn.execute_batch(
        "CREATE TABLE IF NOT EXISTS credential (
           id TEXT PRIMARY KEY,
           integration_id TEXT,
           label TEXT NOT NULL,
           value TEXT NOT NULL,
           connector_id TEXT,
           method_id TEXT,
           active INTEGER,
           time_created INTEGER NOT NULL,
           time_updated INTEGER NOT NULL);
         CREATE INDEX IF NOT EXISTS idx_credential_integration ON credential(integration_id);",
    )?;
    Ok(())
}

/// Typed error returned by [`Db::create_credential`] when a requested
/// credential id already exists (upstream HTTP maps this to 409
/// `ConflictError` with `resource = id`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CredentialConflict {
    pub id: String,
}

impl std::fmt::Display for CredentialConflict {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "Credential already exists: {}", self.id)
    }
}

impl std::error::Error for CredentialConflict {}

/// Decode a stored credential value, applying upstream `CredentialLegacy`
/// migration for old key-shaped rows: `configuration` form answers are
/// merged into `metadata` (configuration wins) and removed.
fn normalize_credential_value(raw: Value) -> Value {
    let Value::Object(mut obj) = raw else {
        return raw;
    };
    if obj.get("type").and_then(Value::as_str) == Some("key") {
        if let Some(configuration) = obj.remove("configuration") {
            let mut metadata = obj.get("metadata").and_then(Value::as_object).cloned().unwrap_or_default();
            if let Some(configuration) = configuration.as_object() {
                for (key, value) in configuration {
                    metadata.insert(key.clone(), value.clone());
                }
            }
            obj.insert("metadata".to_owned(), Value::Object(metadata));
        }
    }
    Value::Object(obj)
}

#[derive(Debug, Clone)]
struct CredentialRow {
    id: String,
    integration_id: Option<String>,
    label: String,
    value: Value,
}

fn credential_row_from_sql(row: &rusqlite::Row<'_>) -> rusqlite::Result<CredentialRow> {
    let id: String = row.get(0)?;
    let integration_id: Option<String> = row.get(1)?;
    let label: Option<String> = row.get(2)?;
    let raw_value: Option<String> = row.get(3)?;
    let value = raw_value
        .and_then(|raw| serde_json::from_str::<Value>(&raw).ok())
        .map(normalize_credential_value)
        .unwrap_or(Value::Null);
    Ok(CredentialRow {
        id,
        integration_id,
        label: label.unwrap_or_default(),
        value,
    })
}

impl CredentialRow {
    fn usable(&self) -> bool {
        self.integration_id.as_deref().is_some_and(|id| !id.is_empty())
    }

    /// Wire `Credential.Entry`: `{id, integrationID, label, active, value}`.
    fn entry(&self, active: bool) -> Value {
        serde_json::json!({
            "id": self.id,
            "integrationID": self.integration_id.clone().unwrap_or_default(),
            "label": self.label,
            "active": active,
            "value": self.value,
        })
    }
}

/// Turn ordered rows into wire entries, marking the effective selected row
/// of each integration active (the last row in upstream `asc(active),
/// asc(time_created), asc(id)` order). This matches upstream route
/// `entries()` and also gives legacy rows with NULL `active` the same
/// effective selection as upstream `currentActive`.
fn credential_entries_from_rows(rows: Vec<CredentialRow>) -> Vec<Value> {
    let mut selected: HashMap<String, String> = HashMap::new();
    for row in &rows {
        if let Some(integration_id) = row.integration_id.as_deref().filter(|id| !id.is_empty()) {
            selected.insert(integration_id.to_owned(), row.id.clone());
        }
    }
    rows.iter()
        .map(|row| {
            let active = row
                .integration_id
                .as_deref()
                .filter(|id| !id.is_empty())
                .is_some_and(|id| selected.get(id).is_some_and(|selected_id| selected_id == &row.id));
            row.entry(active)
        })
        .collect()
}

/// Indexes for the hot lookups that previously scanned (G8), created
/// `IF NOT EXISTS` so both fresh and pre-existing DBs converge:
///
/// - `messages(session_id, time_created, id)`: the time-ordered listing
///   (`list_messages`/`list_messages_page`) in index order, no temp B-tree
///   for the `id` tiebreak. The durable listings order by `seq` instead of
///   `rowid` (not an indexable column) and are served by the compat
///   region's `idx_messages_session_seq` on `(session_id, seq)`: every
///   sanctioned writer stores a non-NULL `seq` (the compat trigger assigns
///   `max+1` when omitted, `message_insert_on` does the same for the Rust
///   path, and [`migrate_messages`] backfills pre-change rows to their
///   `rowid`), so the durable order needs no temp B-tree.
/// - `events(session_id, seq)`: per-session event listing (`ORDER BY seq`);
///   plus `events(session_id, time_created)` for time-window queries.
/// - `blob_catalog(hash)`: the `hash -> id` subqueries in
///   `delete_catalog`/`blob_referenced`/`refs_for_hash` (r8 spec, never
///   added). Note `blob_catalog` has no `blob_id` column — blob-id lookups
///   on `blob_refs` are already covered by its `(blob_id, …)` PK.
/// - `inbox_items(session_id, consumed, time_created)`: pending-inbox
///   listing filtered by session + unconsumed, oldest first.
fn create_indexes(conn: &Connection) -> anyhow::Result<()> {
    conn.execute_batch(
        "CREATE INDEX IF NOT EXISTS idx_messages_session_time_id ON messages(session_id, time_created, id);
         CREATE INDEX IF NOT EXISTS idx_events_session_seq ON events(session_id, seq);
         CREATE INDEX IF NOT EXISTS idx_events_session_time ON events(session_id, time_created);
         CREATE INDEX IF NOT EXISTS idx_events_aggregate_seq ON events(aggregate_id, aggregate_seq);
         CREATE INDEX IF NOT EXISTS idx_blob_catalog_hash ON blob_catalog(hash);
         CREATE INDEX IF NOT EXISTS idx_session_asset_session_seq ON session_asset(session_id, seq, position);
         CREATE INDEX IF NOT EXISTS idx_session_asset_session_key ON session_asset(session_id, key);
         CREATE INDEX IF NOT EXISTS idx_session_asset_blob ON session_asset(blob_id);
         CREATE INDEX IF NOT EXISTS idx_inbox_session_consumed ON inbox_items(session_id, consumed, time_created);",
    )?;
    Ok(())
}

/// Stamp the schema version (G9): create `schema_meta(key, value)` if
/// absent (pre-versioning DBs), then set its `version` row and
/// `PRAGMA user_version` to [`SCHEMA_VERSION`] — but only upward: a higher
/// existing version is preserved verbatim in both places, never downgraded.
/// Additive metadata only; no table shapes change here.
fn stamp_schema_version(conn: &Connection) -> anyhow::Result<()> {
    conn.execute_batch("CREATE TABLE IF NOT EXISTS schema_meta (key TEXT PRIMARY KEY, value TEXT NOT NULL);")?;
    let user_version: i64 = conn.query_row("PRAGMA user_version", [], |r| r.get(0))?;
    let effective = user_version.max(SCHEMA_VERSION);
    let stored: Option<String> = conn
        .query_row("SELECT value FROM schema_meta WHERE key = 'version'", [], |r| r.get(0))
        .optional()?;
    let stored_version: i64 = stored.and_then(|v| v.parse().ok()).unwrap_or(0);
    if stored_version < effective {
        conn.execute(
            "INSERT INTO schema_meta(key, value) VALUES('version', ?1) \
             ON CONFLICT(key) DO UPDATE SET value = excluded.value",
            [effective.to_string()],
        )?;
    }
    if user_version < SCHEMA_VERSION {
        conn.execute_batch(&format!("PRAGMA user_version={SCHEMA_VERSION};"))?;
    }
    Ok(())
}

/// Additive space-store schema (upstream `20261123115523_space` table shape
/// plus the Rust store's explicit head and key-order tables). `space` holds
/// live rows (`value IS NOT NULL`) and tombstones (`value IS NULL`), keyed by
/// `(space, key)` with revision order indexes. The empty space name `""` holds
/// metadata rows (`epoch`, `floor:<space>`) like upstream `SpaceRows`, which no
/// client can name. `space_state` keeps each known space's head (including
/// spaces that only have order rows), and `space_order` keeps first-appearance
/// key order. Idempotent so fresh and pre-existing DBs converge at open.
fn ensure_space_schema(conn: &Connection) -> anyhow::Result<()> {
    conn.execute_batch(
        "CREATE TABLE IF NOT EXISTS space (
           space TEXT NOT NULL,
           key TEXT NOT NULL,
           value TEXT,
           revision INTEGER NOT NULL,
           CONSTRAINT space_pk PRIMARY KEY(space, key)
         );
         CREATE INDEX IF NOT EXISTS space_revision_idx ON space(space, revision);
         CREATE INDEX IF NOT EXISTS space_live_idx ON space(space, revision) WHERE value IS NOT NULL;
         CREATE INDEX IF NOT EXISTS space_tombstone_idx ON space(space, revision, value) WHERE value IS NULL;
         CREATE TABLE IF NOT EXISTS space_state (
           space TEXT PRIMARY KEY,
           head INTEGER NOT NULL
         );
         CREATE TABLE IF NOT EXISTS space_order (
           space TEXT NOT NULL,
           key TEXT NOT NULL,
           position INTEGER NOT NULL,
           PRIMARY KEY(space, key)
         );
         CREATE INDEX IF NOT EXISTS space_order_position_idx ON space_order(space, position);",
    )?;
    Ok(())
}

/// Durable snapshot of one space used by the space store's load/save methods.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct SpaceStored {
    pub name: String,
    pub head: u64,
    pub floor: u64,
    pub order: Vec<String>,
    pub live: Vec<(String, String, u64)>,
    pub dead: Vec<(String, u64)>,
}

/// Rewrite the rows for the given spaces inside an open transaction. Callers
/// hold the DB lock and provide the transaction; each space's prior `space`
/// entries, `space_state` head, `space_order` rows, and floor meta row are
/// replaced in one atomic commit (or the whole batch rolls back on error).
fn write_space_rows(tx: &rusqlite::Transaction<'_>, spaces: &[SpaceStored]) -> rusqlite::Result<()> {
    for sp in spaces {
        tx.execute("DELETE FROM space WHERE space = ?1", [&sp.name])?;
        tx.execute("DELETE FROM space_order WHERE space = ?1", [&sp.name])?;
        tx.execute(
            "INSERT INTO space_state(space, head) VALUES(?1, ?2) \
             ON CONFLICT(space) DO UPDATE SET head = excluded.head",
            rusqlite::params![&sp.name, sp.head as i64],
        )?;
        if sp.floor > 0 {
            tx.execute(
                "INSERT INTO space(space, key, value, revision) VALUES('', ?1, ?2, 0) \
                 ON CONFLICT(space, key) DO UPDATE SET value = excluded.value",
                rusqlite::params![format!("floor:{}", sp.name), sp.floor.to_string()],
            )?;
        }
        {
            let mut live = tx.prepare("INSERT INTO space(space, key, value, revision) VALUES(?1, ?2, ?3, ?4)")?;
            for (key, value, revision) in &sp.live {
                live.execute(rusqlite::params![&sp.name, key, value, *revision as i64])?;
            }
        }
        {
            let mut dead = tx.prepare("INSERT INTO space(space, key, value, revision) VALUES(?1, ?2, NULL, ?3)")?;
            for (key, revision) in &sp.dead {
                dead.execute(rusqlite::params![&sp.name, key, *revision as i64])?;
            }
        }
        {
            let mut order = tx.prepare("INSERT INTO space_order(space, key, position) VALUES(?1, ?2, ?3)")?;
            for (position, key) in sp.order.iter().enumerate() {
                order.execute(rusqlite::params![&sp.name, key, position as i64])?;
            }
        }
    }
    Ok(())
}

/// Connection handle used by [`Db`]: either a plain mutex-guarded SQLite
/// connection (default standalone profile) or a workerd Durable-Object-backed
/// SQL connection whose guard persists snapshots to DO storage on drop.
pub enum DbConn {
    Plain(Mutex<Connection>),
    Workerd(Arc<crate::workerd::DurableObjectSql>),
}

impl DbConn {
    pub fn lock(&self) -> Result<DbConnGuard<'_>, ()> {
        match self {
            Self::Plain(mutex) => {
                let conn = mutex.lock().map_err(|_| ())?;
                let before = conn.total_changes();
                Ok(DbConnGuard {
                    conn,
                    durable: None,
                    before_changes: before,
                })
            }
            Self::Workerd(sql) => {
                let conn = sql.lock_connection();
                let before = conn.total_changes();
                Ok(DbConnGuard {
                    conn,
                    durable: Some(sql),
                    before_changes: before,
                })
            }
        }
    }

    pub(crate) fn lock_unpoisoned(&self) -> DbConnGuard<'_> {
        match self {
            Self::Plain(mutex) => {
                let conn = mutex.lock().unwrap_or_else(|err| err.into_inner());
                let before = conn.total_changes();
                DbConnGuard {
                    conn,
                    durable: None,
                    before_changes: before,
                }
            }
            Self::Workerd(sql) => {
                let conn = sql.lock_connection();
                let before = conn.total_changes();
                DbConnGuard {
                    conn,
                    durable: Some(sql),
                    before_changes: before,
                }
            }
        }
    }
}

/// Guard to a [`Db`] connection. For workerd Durable-Object SQL, dropping the
/// guard flushes the serialized snapshot to DO storage when rows changed.
pub struct DbConnGuard<'a> {
    conn: MutexGuard<'a, Connection>,
    durable: Option<&'a Arc<crate::workerd::DurableObjectSql>>,
    before_changes: u64,
}

impl Deref for DbConnGuard<'_> {
    type Target = Connection;

    fn deref(&self) -> &Self::Target {
        &self.conn
    }
}

impl DerefMut for DbConnGuard<'_> {
    fn deref_mut(&mut self) -> &mut Self::Target {
        &mut self.conn
    }
}

impl Drop for DbConnGuard<'_> {
    fn drop(&mut self) {
        if let Some(sql) = self.durable {
            sql.persist_if_changed(&mut self.conn, self.before_changes);
        }
    }
}

/// Base schema + additive migrations shared by file, in-memory and workerd
/// Durable Object SQL opens.
fn ensure_schema(conn: &Connection) -> anyhow::Result<()> {
    conn.execute_batch(
        "CREATE TABLE IF NOT EXISTS sessions (
           id TEXT PRIMARY KEY, project_id TEXT, directory TEXT, agent TEXT,
           model_json TEXT, title TEXT, cost REAL DEFAULT 0, tokens_json TEXT DEFAULT '{}',
           time_created INTEGER, time_updated INTEGER, archived INTEGER DEFAULT 0, parent_id TEXT, location_json TEXT, metadata_json TEXT, permissions_json TEXT, time_archived INTEGER, revert_json TEXT, workspace_id TEXT, doorbell INTEGER DEFAULT 0 NOT NULL,
           idle_outcome TEXT, time_busy INTEGER, time_idle INTEGER, time_viewed INTEGER, fork_session_id TEXT, fork_boundary TEXT, path TEXT, time_compacting INTEGER, time_suspended INTEGER, resume_attempts INTEGER NOT NULL DEFAULT 0, slug TEXT, version TEXT, share_url TEXT, summary_additions INTEGER, summary_deletions INTEGER, summary_files INTEGER, summary_diffs TEXT);
         CREATE TABLE IF NOT EXISTS messages (
           id TEXT PRIMARY KEY, session_id TEXT NOT NULL, data_json TEXT NOT NULL, time_created INTEGER, seq INTEGER, time_updated INTEGER);
         CREATE INDEX IF NOT EXISTS idx_messages_session ON messages(session_id, time_created);
         CREATE TABLE IF NOT EXISTS tool_blob (
           hash TEXT PRIMARY KEY, value TEXT NOT NULL);
         CREATE TABLE IF NOT EXISTS tool_state (
           session_id TEXT PRIMARY KEY, model TEXT NOT NULL, epoch_start INTEGER NOT NULL,
           baseline TEXT NOT NULL, changes TEXT NOT NULL);
         CREATE TABLE IF NOT EXISTS inbox_items (
           id TEXT PRIMARY KEY, session_id TEXT NOT NULL, kind TEXT, payload_json TEXT, delivery TEXT, time_created INTEGER, consumed INTEGER DEFAULT 0, enqueued_seq INTEGER DEFAULT 0, wake_on_restart INTEGER NOT NULL DEFAULT 0);
         CREATE INDEX IF NOT EXISTS idx_inbox_session ON inbox_items(session_id, time_created);
         CREATE TABLE IF NOT EXISTS events (
           seq INTEGER PRIMARY KEY AUTOINCREMENT, session_id TEXT, type TEXT, data_json TEXT, time_created INTEGER, aggregate_id TEXT, aggregate_seq INTEGER);
         CREATE TABLE IF NOT EXISTS event_sequences (
           aggregate_id TEXT PRIMARY KEY, seq INTEGER NOT NULL);
         CREATE TABLE IF NOT EXISTS blobs (
           hash TEXT PRIMARY KEY, mime TEXT, data BLOB, created INTEGER);
         CREATE TABLE IF NOT EXISTS blob_catalog (
           id TEXT PRIMARY KEY, hash TEXT, mime TEXT, size INTEGER, created INTEGER, metadata_json TEXT, name TEXT, session_id TEXT, type TEXT, updated INTEGER);
         CREATE TABLE IF NOT EXISTS blob_refs (
           blob_id TEXT, session_id TEXT, message_id TEXT, PRIMARY KEY(blob_id, session_id, message_id));
         CREATE TABLE IF NOT EXISTS automations (
           id TEXT PRIMARY KEY, data_json TEXT, updated INTEGER);
         CREATE TABLE IF NOT EXISTS automation (
           id TEXT PRIMARY KEY,
           project_id TEXT NOT NULL,
           session_id TEXT,
           directory TEXT NOT NULL,
           name TEXT NOT NULL,
           trigger TEXT NOT NULL,
           tz TEXT NOT NULL,
           action TEXT NOT NULL,
           status TEXT NOT NULL DEFAULT 'active',
           next_due_at INTEGER,
           expires_at INTEGER,
           run_count INTEGER NOT NULL DEFAULT 0,
           failures INTEGER NOT NULL DEFAULT 0,
           last_run_at INTEGER,
           last_message_id TEXT,
           last_outcome TEXT,
           last_output TEXT,
           timeout TEXT,
           retry_at INTEGER,
           state TEXT,
           event_position TEXT,
           time_created INTEGER NOT NULL,
           time_updated INTEGER NOT NULL);
         CREATE INDEX IF NOT EXISTS automation_project_idx ON automation(project_id);
         CREATE INDEX IF NOT EXISTS automation_session_idx ON automation(session_id);
         CREATE INDEX IF NOT EXISTS automation_active_idx ON automation(next_due_at)
           WHERE status = 'active';
         CREATE TABLE IF NOT EXISTS automation_leader (
           name TEXT PRIMARY KEY, owner TEXT NOT NULL, expires INTEGER NOT NULL);
         CREATE TABLE IF NOT EXISTS pty_state (
           id TEXT PRIMARY KEY, data_json TEXT, updated INTEGER);
         CREATE TABLE IF NOT EXISTS video_jobs (
           id TEXT PRIMARY KEY, data_json TEXT NOT NULL, time_created INTEGER, time_updated INTEGER);
         CREATE TABLE IF NOT EXISTS session_asset (
           id TEXT PRIMARY KEY,
           session_id TEXT NOT NULL,
           message_id TEXT NOT NULL,
           seq INTEGER NOT NULL,
           position INTEGER NOT NULL,
           call_id TEXT,
           source TEXT NOT NULL,
           type TEXT NOT NULL,
           mime TEXT NOT NULL,
           name TEXT,
           key TEXT NOT NULL,
           blob_id TEXT,
           path TEXT,
           environment_id TEXT,
           bytes INTEGER,
           width INTEGER,
           height INTEGER,
           duration_ms INTEGER,
           text TEXT,
           time_created INTEGER NOT NULL,
           time_updated INTEGER NOT NULL);
         CREATE TABLE IF NOT EXISTS kv (
           key TEXT PRIMARY KEY,
           value TEXT NOT NULL,
           time_created INTEGER NOT NULL,
           time_updated INTEGER NOT NULL);
         CREATE TABLE IF NOT EXISTS job (
           notification_id TEXT PRIMARY KEY,
           id TEXT NOT NULL,
           session_id TEXT NOT NULL,
           child_session_id TEXT,
           kind TEXT NOT NULL,
           title TEXT,
           status TEXT NOT NULL,
           output TEXT,
           error TEXT,
           recovery TEXT NOT NULL,
           time_created INTEGER NOT NULL,
           time_updated INTEGER NOT NULL);
         CREATE INDEX IF NOT EXISTS job_session_idx ON job(session_id);
         CREATE INDEX IF NOT EXISTS job_child_session_idx ON job(child_session_id);
         CREATE INDEX IF NOT EXISTS job_id_idx ON job(id);
         CREATE TABLE IF NOT EXISTS blob_v2 (
           id TEXT PRIMARY KEY,
           session_id TEXT,
           hash TEXT NOT NULL,
           mime TEXT NOT NULL,
           bytes INTEGER NOT NULL,
           name TEXT,
           width INTEGER,
           height INTEGER,
           duration_ms INTEGER,
           metadata TEXT,
           time_created INTEGER NOT NULL,
           time_updated INTEGER NOT NULL);
         CREATE INDEX IF NOT EXISTS blob_v2_hash_idx ON blob_v2(hash);
         CREATE INDEX IF NOT EXISTS blob_v2_session_hash_idx ON blob_v2(session_id, hash);
         CREATE INDEX IF NOT EXISTS blob_v2_session_idx ON blob_v2(session_id, time_created) WHERE session_id IS NOT NULL;",
    )?;
    // DBs created before `archived` existed: add the column (no-op if present).
    add_column_if_missing(conn, "sessions", "archived INTEGER DEFAULT 0")?;
    add_column_if_missing(conn, "sessions", "doorbell INTEGER DEFAULT 0 NOT NULL")?;
    conn.execute(
        "CREATE INDEX IF NOT EXISTS session_v2_doorbell_idx ON sessions(id) WHERE doorbell = 1",
        [],
    )?;
    for col in [
        "project_id TEXT",
        "directory TEXT",
        "agent TEXT",
        "model_json TEXT",
        "cost REAL DEFAULT 0",
        "tokens_json TEXT DEFAULT '{}'",
        "time_created INTEGER",
        "time_updated INTEGER",
        "parent_id TEXT",
        "location_json TEXT",
        "metadata_json TEXT",
        "permissions_json TEXT",
        "time_archived INTEGER",
        "revert_json TEXT",
        "workspace_id TEXT",
        "idle_outcome TEXT",
        "time_busy INTEGER",
        "time_idle INTEGER",
        "time_viewed INTEGER",
        "fork_session_id TEXT",
        "fork_boundary TEXT",
        "path TEXT",
        "time_compacting INTEGER",
        "time_suspended INTEGER",
        "resume_attempts INTEGER NOT NULL DEFAULT 0",
        "slug TEXT",
        "version TEXT",
        "share_url TEXT",
        "summary_additions INTEGER",
        "summary_deletions INTEGER",
        "summary_files INTEGER",
        "summary_diffs TEXT",
    ] {
        add_column_if_missing(conn, "sessions", col)?;
    }
    // DBs created before revert inbox truncation: track the enqueue sequence
    // so `session.revert.committed` can drop pending items from the boundary
    // onward (upstream `SessionInbox.enqueued_seq`). Legacy rows keep 0.
    add_column_if_missing(conn, "inbox_items", "enqueued_seq INTEGER DEFAULT 0")?;
    add_column_if_missing(conn, "inbox_items", "wake_on_restart INTEGER NOT NULL DEFAULT 0")?;
    // v2.6.6 `20261218030000_session_doorbell`: transfer legacy
    // `wake_on_restart` inbox marks onto the session doorbell (pinning the
    // session sort order) and clear the marks.
    conn.execute(
        "UPDATE sessions SET doorbell = 1, time_updated = time_updated
         WHERE id IN (SELECT session_id FROM inbox_items WHERE wake_on_restart = 1)",
        [],
    )?;
    conn.execute("UPDATE inbox_items SET wake_on_restart = 0 WHERE wake_on_restart = 1", [])?;
    // Durable event per-aggregate sequences (upstream bus.ts event_sequences):
    // events keep their global autoincrement `seq` for storage ordering, and
    // carry the per-aggregate `aggregate_seq` used by `/api/event` durable
    // envelopes and `/log`. Backfill pre-existing rows once per session.
    for col in ["aggregate_id TEXT", "aggregate_seq INTEGER"] {
        add_column_if_missing(conn, "events", col)?;
    }
    conn.execute(
        "CREATE TABLE IF NOT EXISTS event_sequences (aggregate_id TEXT PRIMARY KEY, seq INTEGER NOT NULL)",
        [],
    )?;
    conn.execute_batch(
        "WITH ordered AS (
             SELECT seq, ROW_NUMBER() OVER (PARTITION BY session_id ORDER BY seq) AS rn
             FROM events WHERE session_id IS NOT NULL AND aggregate_seq IS NULL
         )
         UPDATE events SET aggregate_id = COALESCE(aggregate_id, session_id),
                           aggregate_seq = (SELECT rn FROM ordered WHERE ordered.seq = events.seq)
         WHERE seq IN (SELECT seq FROM ordered);
         INSERT INTO event_sequences(aggregate_id, seq)
             SELECT aggregate_id, MAX(aggregate_seq) FROM events
             WHERE aggregate_id IS NOT NULL AND aggregate_seq IS NOT NULL
             GROUP BY aggregate_id
             ON CONFLICT(aggregate_id) DO UPDATE SET seq = MAX(event_sequences.seq, excluded.seq);",
    )?;
    // DBs created before the r10 blob wire columns: add them (no-op if
    // present, incl. fresh DBs whose CREATE above already has them).
    migrate_blob_catalog(conn)?;
    // DBs created before the G4 `seq`/`time_updated` columns: add +
    // backfill them (must precede `compat_views`, whose view/trigger
    // reference the new columns).
    migrate_messages(conn)?;
    compat_views(conn);
    ensure_credential_schema(conn)?;
    create_indexes(conn)?;
    ensure_space_schema(conn)?;
    stamp_schema_version(conn)?;
    Ok(())
}

/// Own SQLite DB (not upstream's). Sessions/messages/events persistence.
struct PendingEventRow {
    seq: i64,
    session_id: Option<String>,
    ty: String,
    data_json: String,
    created: i64,
    aggregate_id: Option<String>,
    aggregate_seq: Option<i64>,
}

#[derive(Default)]
struct EventBuffer {
    rows: Vec<PendingEventRow>,
    next_seq: Option<i64>,
}

pub struct Db {
    pub conn: DbConn,
    path: Option<PathBuf>,
    /// In-memory high-water durable event sequence per aggregate. The
    /// persisted `event_sequences` row is updated with every durable event
    /// insert, so steady-state allocation avoids a read/update transaction
    /// per emitted event.
    durable_seq_cache: std::sync::Mutex<std::collections::HashMap<String, i64>>,
    /// Coalesced event-log writes. Events are an auxiliary durable projection;
    /// batching them avoids one SQLite transaction per emitted delta while
    /// preserving exact explicit sequence numbers and ordering. Reads flush
    /// first so `/log` and test queries observe every queued event.
    event_buffer: std::sync::Mutex<EventBuffer>,
    /// Serializes event-log flushes so batches commit in sequence order.
    event_flush: std::sync::Mutex<()>,
}

/// Result of [`Db::delete_catalog_if_unreferenced`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DeleteCatalogOutcome {
    /// No catalog row named `id` (HTTP 404).
    NotFound,
    /// A session still references the blob (by catalog id or bare content
    /// hash); nothing was changed (HTTP 409).
    InUse,
    /// Row removed; contains the hash when its shared bytes were released.
    Deleted(Option<String>),
}

/// Decode rows from the upstream `automation` table into Rust's in-memory
/// automation JSON shape (`AutomationTable` in upstream `automation/sql.ts`).
/// Invalid rows are skipped, matching upstream `AutomationLifecycle.decode`
/// and `Automation.list` filtering.
fn upstream_automation_rows(conn: &Connection) -> anyhow::Result<Vec<Value>> {
    let mut stmt = conn.prepare(
        "SELECT id, project_id, session_id, directory, name, trigger, tz, action, status, next_due_at, \
             expires_at, run_count, failures, last_run_at, last_message_id, last_outcome, last_output, \
             timeout, retry_at, state, event_position, time_created, time_updated \
         FROM automation ORDER BY time_created ASC, id ASC",
    )?;
    let rows = stmt.query_map([], |row| {
        Ok((
            row.get::<_, String>(0)?,
            row.get::<_, String>(1)?,
            row.get::<_, Option<String>>(2)?,
            row.get::<_, String>(3)?,
            row.get::<_, String>(4)?,
            row.get::<_, String>(5)?,
            row.get::<_, String>(6)?,
            row.get::<_, String>(7)?,
            row.get::<_, String>(8)?,
            row.get::<_, Option<i64>>(9)?,
            row.get::<_, Option<i64>>(10)?,
            row.get::<_, i64>(11)?,
            row.get::<_, i64>(12)?,
            row.get::<_, Option<i64>>(13)?,
            row.get::<_, Option<String>>(14)?,
            row.get::<_, Option<String>>(15)?,
            row.get::<_, Option<String>>(16)?,
            row.get::<_, Option<String>>(17)?,
            row.get::<_, Option<i64>>(18)?,
            row.get::<_, Option<String>>(19)?,
            row.get::<_, Option<String>>(20)?,
            row.get::<_, i64>(21)?,
            row.get::<_, i64>(22)?,
        ))
    })?;
    let mut out = Vec::new();
    for row in rows {
        let (
            id,
            project_id,
            session_id,
            directory,
            name,
            trigger_text,
            tz,
            action_text,
            status,
            next_due_at,
            expires_at,
            run_count,
            failures,
            last_run_at,
            last_message_id,
            last_outcome,
            last_output,
            timeout,
            retry_at,
            state_text,
            event_position_text,
            time_created,
            time_updated,
        ) = row?;
        if !matches!(status.as_str(), "active" | "paused" | "done") {
            continue;
        }
        let Ok(trigger) = serde_json::from_str::<Value>(&trigger_text) else {
            continue;
        };
        if !trigger.is_object() {
            continue;
        }
        let Ok(action) = serde_json::from_str::<Value>(&action_text) else {
            continue;
        };
        if !action.is_object() {
            continue;
        }
        let state = match state_text {
            None => Value::Null,
            Some(text) => match serde_json::from_str::<Value>(&text) {
                Ok(value) => value,
                Err(_) => continue,
            },
        };
        let trigger_type = trigger.get("type").and_then(Value::as_str).unwrap_or("");
        if trigger_type == "event" {
            let Some(position_text) = event_position_text.as_deref() else {
                continue;
            };
            let Ok(position) = serde_json::from_str::<Value>(position_text) else {
                continue;
            };
            if !position.get("agent").is_some_and(Value::is_string) {
                continue;
            }
        } else if status != "done" && next_due_at.is_none() {
            continue;
        }
        let mut value = serde_json::json!({
            "id": id,
            "projectID": project_id,
            "directory": directory,
            "name": name,
            "trigger": trigger,
            "tz": tz,
            "action": action,
            "status": status,
            "runCount": run_count,
            "_failures": failures,
            "state": state,
            "time": {"created": time_created, "updated": time_updated},
        });
        let obj = value.as_object_mut().expect("automation record object");
        if let Some(session_id) = session_id {
            obj.insert("sessionID".to_string(), serde_json::json!(session_id));
        }
        if let Some(next_due_at) = next_due_at {
            obj.insert("nextDueAt".to_string(), serde_json::json!(next_due_at));
        }
        if let Some(expires_at) = expires_at {
            obj.insert("expires".to_string(), serde_json::json!(expires_at));
        }
        if let Some(last_run_at) = last_run_at {
            obj.insert("lastRunAt".to_string(), serde_json::json!(last_run_at));
        }
        if let Some(last_message_id) = last_message_id {
            obj.insert("_lastMessageID".to_string(), serde_json::json!(last_message_id));
        }
        if let Some(last_outcome) = last_outcome {
            obj.insert("lastOutcome".to_string(), serde_json::json!(last_outcome));
        }
        if let Some(last_output) = last_output {
            obj.insert("lastOutput".to_string(), serde_json::json!(last_output));
        }
        if let Some(timeout) = timeout {
            obj.insert("timeout".to_string(), serde_json::json!(timeout));
        }
        if let Some(retry_at) = retry_at {
            obj.insert("_retryAt".to_string(), serde_json::json!(retry_at));
        }
        if trigger_type == "event" {
            let position = event_position_text
                .as_deref()
                .and_then(|text| serde_json::from_str::<Value>(text).ok())
                .unwrap_or(Value::Null);
            let cursor = position.get("cursor").cloned().unwrap_or(Value::Null);
            obj.insert(
                "_eventPosition".to_string(),
                serde_json::json!({
                    "agent": position.get("agent").cloned().unwrap_or(Value::Null),
                    "cursor": cursor,
                    "seen": [],
                }),
            );
        }
        out.push(value);
    }
    Ok(out)
}

/// Row of the upstream durable background-job table (`job`).
#[derive(Debug, Clone, PartialEq)]
pub struct JobRow {
    pub notification_id: String,
    pub id: String,
    pub session_id: String,
    pub child_session_id: Option<String>,
    pub kind: String,
    pub title: Option<String>,
    pub status: String,
    pub output: Option<String>,
    pub error: Option<String>,
    pub recovery: Value,
    pub time_created: i64,
    pub time_updated: i64,
}

impl Drop for Db {
    fn drop(&mut self) {
        let _ = self.flush_events();
    }
}

impl Db {
    pub fn open(path: &Path) -> anyhow::Result<Self> {
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent).ok();
        }
        let conn = Connection::open(path).context("open sqlite")?;
        apply_pragmas(&conn, true)?;
        ensure_schema(&conn)?;
        // Test-support `SQLITE_FULL` seam (see apply_env_max_page_count):
        // last step of file-DB open, after every migration above.
        apply_env_max_page_count(&conn)?;
        Ok(Self {
            conn: DbConn::Plain(Mutex::new(conn)),
            path: Some(path.to_path_buf()),
            durable_seq_cache: std::sync::Mutex::new(std::collections::HashMap::new()),
            event_buffer: std::sync::Mutex::new(EventBuffer::default()),
            event_flush: std::sync::Mutex::new(()),
        })
    }

    pub fn in_memory() -> anyhow::Result<Self> {
        let conn = Connection::open_in_memory()?;
        apply_pragmas(&conn, false)?;
        ensure_schema(&conn)?;
        Ok(Self {
            conn: DbConn::Plain(Mutex::new(conn)),
            path: None,
            durable_seq_cache: std::sync::Mutex::new(std::collections::HashMap::new()),
            event_buffer: std::sync::Mutex::new(EventBuffer::default()),
            event_flush: std::sync::Mutex::new(()),
        })
    }

    /// Open a session/credential/space DB whose SQLite snapshot is stored in
    /// workerd Durable Object storage instead of a standalone DB file.
    pub fn open_workerd(storage: crate::workerd::DurableObjectStorage) -> anyhow::Result<Self> {
        let sql = Arc::new(crate::workerd::DurableObjectSql::open(storage).map_err(anyhow::Error::from)?);
        {
            let mut conn = sql.lock_connection();
            apply_pragmas(&conn, false)?;
            ensure_schema(&conn)?;
            sql.persist_now(&mut conn).map_err(anyhow::Error::from)?;
        }
        Ok(Self {
            conn: DbConn::Workerd(sql),
            path: None,
            durable_seq_cache: std::sync::Mutex::new(std::collections::HashMap::new()),
            event_buffer: std::sync::Mutex::new(EventBuffer::default()),
            event_flush: std::sync::Mutex::new(()),
        })
    }

    /// Return the workerd Durable Object SQL handle when this DB is backed by
    /// DO storage.
    #[must_use]
    pub fn workerd_sql(&self) -> Option<Arc<crate::workerd::DurableObjectSql>> {
        match &self.conn {
            DbConn::Workerd(sql) => Some(sql.clone()),
            DbConn::Plain(_) => None,
        }
    }

    pub fn upsert_session(&self, s: &Value) -> anyhow::Result<()> {
        let prepared = prepare_session_json(s);
        let c = self.conn.lock().unwrap();
        session_upsert_prepared_on(&c, s, &prepared)?;
        Ok(())
    }

    pub fn list_sessions(&self) -> anyhow::Result<Vec<Value>> {
        let c = self.conn.lock().unwrap();
        let sql = format!("SELECT {SESSION_COLUMNS} FROM sessions WHERE COALESCE(archived, 0) = 0 ORDER BY time_created DESC");
        let mut stmt = c.prepare(&sql)?;
        let rows = stmt.query_map([], session_from_row)?;
        Ok(rows.collect::<rusqlite::Result<Vec<_>>>()?)
    }

    pub fn list_sessions_including_archived(&self) -> anyhow::Result<Vec<Value>> {
        let c = self.conn.lock().unwrap();
        let sql = format!("SELECT {SESSION_COLUMNS} FROM sessions ORDER BY time_created DESC");
        let mut stmt = c.prepare(&sql)?;
        let rows = stmt.query_map([], session_from_row)?;
        Ok(rows.collect::<rusqlite::Result<Vec<_>>>()?)
    }

    /// One active (non-archived) session row by id, matching the predicate
    /// `list_sessions` uses, without reading/parsing every session.
    pub fn get_active_session(&self, id: &str) -> anyhow::Result<Option<Value>> {
        let c = self.conn.lock().unwrap();
        let sql = format!("SELECT {SESSION_COLUMNS} FROM sessions WHERE id = ?1 AND COALESCE(archived, 0) = 0");
        let mut stmt = c.prepare(&sql)?;
        let mut rows = stmt.query_map([id], session_from_row)?;
        Ok(rows.next().transpose()?)
    }

    /// Same JSON shape as `list_sessions` entries. Archived sessions are still
    /// returned here; only listing hides them.
    pub fn get_session(&self, id: &str) -> anyhow::Result<Option<Value>> {
        let c = self.conn.lock().unwrap();
        let sql = format!("SELECT {SESSION_COLUMNS} FROM sessions WHERE id = ?1");
        let mut stmt = c.prepare(&sql)?;
        let mut rows = stmt.query_map([id], session_from_row)?;
        Ok(rows.next().transpose()?)
    }

    /// Export a session as `{info, messages}` (upstream `SessionTransfer.Data`):
    /// `info` is the `Session.Info` shape from `session_from_row`, messages are
    /// ASC settled messages only. `Ok(None)` when absent.
    pub fn export_session(&self, id: &str) -> anyhow::Result<Option<Value>> {
        self.export_session_sanitized(id, false)
    }

    /// Export like [`Db::export_session`]; with `sanitize = true`, applies
    /// upstream `sanitize`/`sanitizeMessage` redaction to the returned copy
    /// only (stored rows are never modified). `Ok(None)` when absent.
    pub fn export_session_sanitized(&self, id: &str, sanitize: bool) -> anyhow::Result<Option<Value>> {
        let Some(mut info) = self.get_session(id)? else {
            return Ok(None);
        };
        if let Some(metadata) = info.get("metadata").cloned() {
            match crate::session::side::public_metadata(&metadata) {
                Some(public) => {
                    info["metadata"] = public;
                }
                None => {
                    if let Some(object) = info.as_object_mut() {
                        object.remove("metadata");
                    }
                }
            }
        }
        let mut messages = self.list_messages(id)?;
        messages.retain(is_settled);
        let mut data = serde_json::json!({"info": info, "messages": messages});
        if sanitize {
            sanitize_export(&mut data);
        }
        Ok(Some(data))
    }

    /// Import an exported session (`{info, messages}`), returning its id.
    /// Legacy `anyhow` wrapper kept for existing callers: the error is the
    /// [`ImportError`] itself, recoverable via `downcast_ref::<ImportError>()`.
    /// Prefer [`Db::import_session_at`] (or `import_session_typed`) so the
    /// handler can map 409/404/400 without downcasting.
    pub fn import_session(&self, data: &Value) -> anyhow::Result<String> {
        self.import_session_at(data, None).map_err(anyhow::Error::from)
    }

    /// Typed form of [`Db::import_session`]: same payload, no location override.
    pub fn import_session_typed(&self, data: &Value) -> Result<String, ImportError> {
        self.import_session_at(data, None)
    }

    /// Import `{info, messages}` at `location`, mirroring upstream
    /// `SessionTransfer.import` ordering:
    ///
    /// 1. Validate `info` and every message (after the pre-v2.1 legacy
    ///    upgrade) — failure is [`ImportError::Invalid`] carrying a
    ///    `["messages"][i]` / `["info"]` pointer. Nothing is written.
    /// 2. Drop unsettled messages (assistant without `time.completed`,
    ///    running shell/compaction); they neither store nor conflict.
    /// 3. Destination id already stored -> [`ImportError::Conflict`];
    ///    a settled message id repeated in the payload or already stored
    ///    under any session -> [`ImportError::MessageConflict`].
    /// 4. `info.parentID` not stored (a self-parent included, the
    ///    destination does not exist yet) -> [`ImportError::ParentNotFound`].
    /// 5. Write session + settled messages under one lock. The effective
    ///    location is `location` when given, else `info.location`; it also
    ///    sets the legacy `directory` field. `time.updated` is restamped
    ///    to the import time; `time.created` and all other `info` fields
    ///    are kept verbatim. A rejected import creates nothing.
    pub fn import_session_at(&self, data: &Value, location: Option<&Value>) -> Result<String, ImportError> {
        let Some(info_value) = data.get("info").filter(|info| info.is_object()) else {
            return Err(invalid("[\"info\"]: import payload missing object `info`".to_string()));
        };
        let Some(id) = info_value
            .get("id")
            .and_then(|v| v.as_str())
            .filter(|id| !id.is_empty())
            .map(|id| id.to_string())
        else {
            return Err(invalid(
                "[\"info\"][\"id\"]: import `info` missing non-empty string `id`".to_string(),
            ));
        };
        let parent_id = match info_value.get("parentID") {
            None | Some(Value::Null) => None,
            Some(Value::String(parent)) if !parent.is_empty() => Some(parent.clone()),
            Some(_) => {
                return Err(invalid(
                    "[\"info\"][\"parentID\"]: import `parentID` must be a non-empty string".to_string(),
                ));
            }
        };
        if let Some(info_location) = info_value.get("location") {
            if location_directory(info_location).is_none() {
                return Err(invalid(
                    "[\"info\"][\"location\"]: import `location.directory` must be a string".to_string(),
                ));
            }
        }
        if let Some(location) = location {
            if location_directory(location).is_none() {
                return Err(invalid("[\"location\"]: import `location.directory` must be a string".to_string()));
            }
        }
        let raw_messages: Vec<Value> = match data.get("messages") {
            None => Vec::new(),
            Some(Value::Array(messages)) => messages.clone(),
            Some(_) => return Err(invalid("[\"messages\"]: import `messages` must be an array".to_string())),
        };
        let mut settled: Vec<Value> = Vec::new();
        for (index, message) in raw_messages.iter().enumerate() {
            let upgraded = upgrade_legacy_message(message);
            validate_import_message(&upgraded, index)?;
            if is_settled(&upgraded) {
                settled.push(upgraded);
            }
        }

        let mut info = info_value.clone();
        // Upstream SessionEvent.Created projection forces the hidden side
        // marker off; imported sessions are never side threads.
        let imported_metadata = crate::session::side::write_stored(info.get("metadata"), false);
        match imported_metadata {
            Some(metadata) => info["metadata"] = metadata,
            None => {
                if let Some(object) = info.as_object_mut() {
                    object.remove("metadata");
                }
            }
        }
        if let Some(location) = location {
            info["location"] = location.clone();
            if let Some(directory) = location_directory(location) {
                info["directory"] = Value::String(directory.to_string());
            }
        }
        if let Some(time) = info.get_mut("time").and_then(|t| t.as_object_mut()) {
            time.insert("updated".to_string(), Value::from(now_ms()));
        }

        let mut conn = self.conn.lock().map_err(|_| ImportError::Storage {
            message: "db lock poisoned".to_string(),
            code: None,
        })?;
        let existing: Option<String> = conn
            .query_row("SELECT id FROM sessions WHERE id = ?1", [&id], |r| r.get(0))
            .optional()
            .map_err(storage_error)?;
        if existing.is_some() {
            return Err(ImportError::Conflict { session_id: id });
        }
        let mut seen = std::collections::HashSet::new();
        for message in &settled {
            let message_id = message.get("id").and_then(|v| v.as_str()).unwrap_or_default();
            if !seen.insert(message_id.to_string()) {
                return Err(ImportError::MessageConflict { session_id: id });
            }
        }
        // `messages.id` is the global primary key: ids already stored
        // under another session would be stolen by INSERT OR REPLACE.
        for message_id in &seen {
            let owner: Option<String> = conn
                .query_row("SELECT session_id FROM messages WHERE id = ?1", [message_id.as_str()], |r| {
                    r.get::<_, String>(0)
                })
                .optional()
                .map_err(storage_error)?;
            if owner.is_some() {
                return Err(ImportError::MessageConflict { session_id: id });
            }
        }
        if let Some(parent_id) = &parent_id {
            let parent: Option<String> = conn
                .query_row("SELECT id FROM sessions WHERE id = ?1", [parent_id.as_str()], |r| r.get(0))
                .optional()
                .map_err(storage_error)?;
            if parent.is_none() {
                return Err(ImportError::ParentNotFound {
                    parent_id: parent_id.clone(),
                });
            }
        }
        // Writes are one transaction: a mid-loop failure creates nothing.
        let tx = conn.transaction().map_err(storage_error)?;
        session_upsert_on(&tx, &info).map_err(storage_error)?;
        for message in &settled {
            message_insert_on(&tx, &id, message).map_err(storage_error)?;
        }
        tx.commit().map_err(storage_error)?;
        Ok(id)
    }

    pub fn set_archived(&self, id: &str, archived: bool) -> anyhow::Result<()> {
        let c = self.conn.lock().unwrap();
        c.execute(
            "UPDATE sessions SET archived = ?1 WHERE id = ?2",
            rusqlite::params![i64::from(archived), id],
        )?;
        Ok(())
    }

    /// Record the durable execution claim at turn start (upstream
    /// `SessionStore.claim`): set `time_suspended` only while null and keep
    /// `time_updated` pinned so claiming is not user activity.
    pub fn claim_session_execution(&self, session_id: &str, at: i64) -> anyhow::Result<()> {
        let c = self.conn.lock().unwrap();
        c.prepare_cached("UPDATE sessions SET time_suspended = ?1 WHERE id = ?2 AND time_suspended IS NULL")?
            .execute(rusqlite::params![at, session_id])?;
        Ok(())
    }

    /// Release the execution claim and reset resume accounting (upstream
    /// `SessionStore.release`); the doorbell is left alone.
    pub fn release_session_execution(&self, session_id: &str) -> anyhow::Result<()> {
        let c = self.conn.lock().unwrap();
        c.prepare_cached("UPDATE sessions SET time_suspended = NULL, resume_attempts = 0 WHERE id = ?1")?
            .execute([session_id])?;
        Ok(())
    }

    /// Sessions whose execution claim survived from a previous process.
    pub fn list_suspended_sessions(&self) -> anyhow::Result<Vec<String>> {
        let c = self.conn.lock().unwrap();
        let mut stmt = c.prepare("SELECT id FROM sessions WHERE time_suspended IS NOT NULL ORDER BY time_updated ASC, id ASC")?;
        let rows = stmt.query_map([], |row| row.get::<_, String>(0))?;
        let mut out = Vec::new();
        for row in rows {
            out.push(row?);
        }
        Ok(out)
    }

    /// Durably count one resume attempt, returning the new total (`None` when
    /// the session row does not exist). `time_updated` is pinned.
    pub fn count_session_resume(&self, session_id: &str) -> anyhow::Result<Option<i64>> {
        let c = self.conn.lock().unwrap();
        let value: Option<i64> = c
            .query_row(
                "UPDATE sessions SET resume_attempts = COALESCE(resume_attempts, 0) + 1 WHERE id = ?1 RETURNING resume_attempts",
                [session_id],
                |row| row.get(0),
            )
            .optional()?;
        Ok(value)
    }

    /// Ring or silence the durable session doorbell (upstream
    /// `SessionDoorbell`). Kept in sync with inbox admission/consumption so
    /// shared-schema readers observe the same column state.
    pub fn set_doorbell(&self, session_id: &str, ringing: bool) -> anyhow::Result<()> {
        let c = self.conn.lock().unwrap();
        c.prepare_cached("UPDATE sessions SET doorbell = ?1 WHERE id = ?2")?
            .execute(rusqlite::params![i64::from(ringing), session_id])?;
        Ok(())
    }

    /// Ids of sessions whose durable doorbell is ringing and is not muted by
    /// a staged revert or claimed execution (upstream `listRinging`).
    pub fn list_ringing_sessions(&self) -> anyhow::Result<Vec<String>> {
        let c = self.conn.lock().unwrap();
        let mut stmt = c.prepare(
            "SELECT id FROM sessions
             WHERE doorbell = 1 AND time_suspended IS NULL
               AND (revert_json IS NULL OR revert_json = 'null')
             ORDER BY time_updated ASC, id ASC",
        )?;
        let rows = stmt.query_map([], |row| row.get::<_, String>(0))?;
        let mut out = Vec::new();
        for row in rows {
            out.push(row?);
        }
        Ok(out)
    }

    /// Whether a session's durable doorbell is ringing.
    pub fn doorbell(&self, session_id: &str) -> anyhow::Result<bool> {
        let c = self.conn.lock().unwrap();
        let value: Option<i64> = c
            .query_row("SELECT doorbell FROM sessions WHERE id = ?1", [session_id], |row| row.get(0))
            .optional()?;
        Ok(value.unwrap_or(0) != 0)
    }

    /// Set or clear a session's revert state (`Session.Info.revert`).
    /// `None` (or a null value) clears it, so `session_from_row` omits the
    /// key entirely; a missing session is a no-op like `set_archived`.
    pub fn set_revert(&self, session_id: &str, revert: Option<&Value>) -> anyhow::Result<()> {
        let stored = revert.filter(|v| !v.is_null()).map(|v| v.to_string());
        let c = self.conn.lock().unwrap();
        c.execute(
            "UPDATE sessions SET revert_json = ?1 WHERE id = ?2",
            rusqlite::params![stored, session_id],
        )?;
        Ok(())
    }

    /// Insert (or replace, resetting `consumed`) one inbox item from its
    /// wire shape: `id`, `sessionID`, `type` (-> `kind`), `payload`,
    /// `delivery`, `time.created` (defaults to now when absent).
    pub fn insert_inbox(&self, item: &Value) -> anyhow::Result<()> {
        let seq = {
            let c = self.conn.lock().unwrap();
            let session_id = item
                .get("sessionID")
                .or_else(|| item.get("session_id"))
                .and_then(|v| v.as_str())
                .filter(|session_id| !session_id.is_empty())
                .ok_or_else(|| anyhow::anyhow!("inbox item missing string `sessionID`"))?;
            next_message_seq_on(&c, session_id).unwrap_or(0)
        };
        self.insert_inbox_with_seq(item, seq)
    }

    /// Like [`Db::insert_inbox`], storing the caller-assigned `enqueued_seq`
    /// used by revert commit to drop pending items from the boundary onward.
    pub fn insert_inbox_with_seq(&self, item: &Value, enqueued_seq: i64) -> anyhow::Result<()> {
        let id = item
            .get("id")
            .and_then(|v| v.as_str())
            .filter(|id| !id.is_empty())
            .ok_or_else(|| anyhow::anyhow!("inbox item missing string `id`"))?;
        let session_id = item
            .get("sessionID")
            .or_else(|| item.get("session_id"))
            .and_then(|v| v.as_str())
            .filter(|session_id| !session_id.is_empty())
            .ok_or_else(|| anyhow::anyhow!("inbox item missing string `sessionID`"))?;
        let kind = item.get("type").or_else(|| item.get("kind")).and_then(|v| v.as_str());
        let payload = item.get("payload").map(|v| v.to_string());
        let delivery = item.get("delivery").and_then(|v| v.as_str());
        let created = item
            .pointer("/time/created")
            .and_then(|v| v.as_i64())
            .or_else(|| item.get("time_created").and_then(|v| v.as_i64()))
            .or_else(|| item.get("created").and_then(|v| v.as_i64()))
            .unwrap_or_else(now_ms);
        let c = self.conn.lock().unwrap();
        c.execute(
            "INSERT OR REPLACE INTO inbox_items(id, session_id, kind, payload_json, delivery, time_created, consumed, enqueued_seq) VALUES(?1,?2,?3,?4,?5,?6,0,?7)",
            rusqlite::params![id, session_id, kind, payload, delivery, created, enqueued_seq],
        )?;
        Ok(())
    }

    /// Next per-session message sequence (`max(effective seq) + 1`, the same
    /// allocation `message_insert_on` and the compat trigger use).
    pub fn next_message_seq(&self, session_id: &str) -> anyhow::Result<i64> {
        let c = self.conn.lock().unwrap();
        Ok(next_message_seq_on(&c, session_id)?)
    }

    /// Pending (unconsumed) inbox items for `session_id`, oldest first.
    /// Wire shape: `{"id", "sessionID", "type", "payload", "delivery",
    /// "time": {"created"}}` (`type` is the stored `kind`).
    pub fn list_inbox(&self, session_id: &str) -> anyhow::Result<Vec<Value>> {
        Ok(self.list_inbox_with_seq(session_id)?.into_iter().map(|(item, _)| item).collect())
    }

    /// [`Db::list_inbox`] paired with each stored `enqueued_seq` so `Engine`
    /// can hydrate pending items with their revert-truncation position.
    pub fn list_inbox_with_seq(&self, session_id: &str) -> anyhow::Result<Vec<(Value, i64)>> {
        let raw = {
            let c = self.conn.lock().unwrap();
            let mut stmt = c.prepare_cached(
                "SELECT id, session_id, kind, payload_json, delivery, time_created, enqueued_seq FROM inbox_items \
             WHERE session_id = ?1 AND COALESCE(consumed, 0) = 0 ORDER BY time_created ASC, rowid ASC",
            )?;
            let rows = stmt.query_map([session_id], |r| {
                Ok((
                    r.get::<_, Option<String>>(0)?,
                    r.get::<_, Option<String>>(1)?,
                    r.get::<_, Option<String>>(2)?,
                    r.get::<_, Option<String>>(3)?,
                    r.get::<_, Option<String>>(4)?,
                    r.get::<_, Option<i64>>(5)?.unwrap_or(0),
                    r.get::<_, Option<i64>>(6)?.unwrap_or(0),
                ))
            })?;
            rows.collect::<rusqlite::Result<Vec<_>>>()?
        };
        Ok(raw
            .into_iter()
            .map(|(id, session_id, kind, payload_json, delivery, created, enqueued_seq)| {
                let payload: Value = payload_json
                    .and_then(|s| serde_json::from_str::<Value>(&s).ok())
                    .unwrap_or(Value::Null);
                (
                    serde_json::json!({
                        "id": id, "sessionID": session_id, "type": kind, "payload": payload,
                        "delivery": delivery, "time": {"created": created}
                    }),
                    enqueued_seq,
                )
            })
            .collect())
    }

    /// Whether a pending (unconsumed) inbox item with `id` exists in any session.
    pub fn inbox_pending(&self, id: &str) -> anyhow::Result<bool> {
        let c = self.conn.lock().unwrap();
        let found: i64 = c.query_row(
            "SELECT EXISTS(SELECT 1 FROM inbox_items WHERE id = ?1 AND COALESCE(consumed, 0) = 0)",
            [id],
            |row| row.get(0),
        )?;
        Ok(found != 0)
    }

    /// Session owning a pending inbox row, used by automation boot rewake.
    pub fn inbox_pending_session(&self, id: &str) -> anyhow::Result<Option<String>> {
        let c = self.conn.lock().unwrap();
        c.query_row(
            "SELECT session_id FROM inbox_items WHERE id = ?1 AND COALESCE(consumed, 0) = 0 LIMIT 1",
            [id],
            |row| row.get(0),
        )
        .optional()
        .map_err(Into::into)
    }

    /// `(session_id, kind)` of an inbox row with this id, pending or consumed.
    pub fn inbox_row_meta(&self, id: &str) -> anyhow::Result<Option<(String, String)>> {
        let c = self.conn.lock().unwrap();
        c.query_row(
            "SELECT session_id, COALESCE(kind, '') FROM inbox_items WHERE id = ?1 LIMIT 1",
            [id],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .optional()
        .map_err(Into::into)
    }

    /// Full stored inbox item wire shape by id, including consumed rows
    /// (used for idempotent retry detection). `None` when absent.
    pub fn get_inbox_item(&self, id: &str) -> anyhow::Result<Option<Value>> {
        let c = self.conn.lock().unwrap();
        let row = c
            .query_row(
                "SELECT id, session_id, kind, payload_json, delivery, time_created FROM inbox_items WHERE id = ?1 LIMIT 1",
                [id],
                |r| {
                    Ok((
                        r.get::<_, Option<String>>(0)?,
                        r.get::<_, Option<String>>(1)?,
                        r.get::<_, Option<String>>(2)?,
                        r.get::<_, Option<String>>(3)?,
                        r.get::<_, Option<String>>(4)?,
                        r.get::<_, Option<i64>>(5)?.unwrap_or(0),
                    ))
                },
            )
            .optional()?;
        Ok(row.map(|(id, session_id, kind, payload_json, delivery, created)| {
            let payload: Value = payload_json
                .and_then(|s| serde_json::from_str::<Value>(&s).ok())
                .unwrap_or(Value::Null);
            serde_json::json!({
                "id": id,
                "sessionID": session_id,
                "type": kind,
                "payload": payload,
                "delivery": delivery,
                "time": {"created": created}
            })
        }))
    }

    /// One persisted message row by id, with its session id.
    pub fn message_by_id(&self, id: &str) -> anyhow::Result<Option<(String, Value)>> {
        let row: Option<(String, String)> = {
            let c = self.conn.lock().unwrap();
            let mut stmt = c.prepare_cached("SELECT session_id, data_json FROM messages WHERE id = ?1 LIMIT 1")?;
            stmt.query_row([id], |row| Ok((row.get(0)?, row.get(1)?))).optional()?
        };
        let Some((session_id, text)) = row else {
            return Ok(None);
        };
        let mut value: Value = serde_json::from_str(&text).unwrap_or(Value::Null);
        if let Some(obj) = value.as_object_mut() {
            obj.entry("id".to_string()).or_insert_with(|| serde_json::json!(id));
        }
        Ok(Some((session_id, value)))
    }

    /// Delete pending inbox rows enqueued at/after `seq` (revert commit).
    pub fn delete_inbox_from_seq(&self, session_id: &str, seq: i64) -> anyhow::Result<()> {
        let c = self.conn.lock().unwrap();
        c.execute(
            "DELETE FROM inbox_items WHERE session_id = ?1 AND enqueued_seq >= ?2",
            rusqlite::params![session_id, seq],
        )?;
        Ok(())
    }

    /// Delete an inbox item by id; `Ok(true)` iff a row was removed.
    pub fn delete_inbox(&self, id: &str) -> anyhow::Result<bool> {
        let c = self.conn.lock().unwrap();
        let n = c.execute("DELETE FROM inbox_items WHERE id = ?1", [id])?;
        Ok(n > 0)
    }

    /// Mark an inbox item consumed, so `list_inbox` no longer returns it.
    /// Unknown ids are a no-op.
    pub fn mark_inbox_consumed(&self, id: &str) -> anyhow::Result<()> {
        let c = self.conn.lock().unwrap();
        c.execute("UPDATE inbox_items SET consumed = 1 WHERE id = ?1", [id])?;
        Ok(())
    }

    /// Set one inbox item's `delivery` in place (pending rows only in
    /// practice: consumed rows are invisible to `list_inbox` either way).
    /// Unknown ids are a no-op.
    pub fn set_inbox_delivery(&self, id: &str, delivery: &str) -> anyhow::Result<()> {
        let c = self.conn.lock().unwrap();
        c.execute(
            "UPDATE inbox_items SET delivery = ?1 WHERE id = ?2",
            rusqlite::params![delivery, id],
        )?;
        Ok(())
    }

    /// Delete every inbox item for `session_id` (pending and consumed).
    pub fn delete_inbox_for_session(&self, session_id: &str) -> anyhow::Result<()> {
        let c = self.conn.lock().unwrap();
        c.execute("DELETE FROM inbox_items WHERE session_id = ?1", [session_id])?;
        Ok(())
    }

    /// Delete a session and its dependent rows in one transaction, so a
    /// failure (or crash) mid-cascade leaves either all rows or none.
    /// No foreign keys are declared anywhere in this schema (and
    /// `PRAGMA foreign_keys` is never enabled), so this manual cascade is
    /// the only cleanup: sessions, messages, inbox items, blob refs and
    /// events for the session. Blob release (upstream `releaseSession`,
    /// core `session/blob.ts:467-503`): hashes this session's refs named
    /// (bare-hash or catalog-id keying, resolved via `blob_catalog`) lose
    /// their content-addressed `blobs` row in the same transaction iff no
    /// ref under either keying and no catalog row names the hash anymore
    /// — a blob shared with another session (or a surviving catalog row)
    /// is retained and stays readable from there. Catalog rows are not
    /// deleted here: upstream keeps a deleted session's catalog blobs
    /// listed by id (`server/handlers/blob.ts:30`); `delete_catalog` /
    /// the blob DELETE endpoint owns catalog-row removal.
    pub fn delete_session(&self, id: &str) -> anyhow::Result<()> {
        self.flush_events()?;
        let mut conn = self.conn.lock().unwrap();
        let tx = conn.transaction()?;
        // Hashes kept alive only by this session's refs, resolved before
        // the refs go (catalog-id refs resolve to their row's hash).
        let mut hashes: Vec<String> = Vec::new();
        {
            let mut stmt = tx.prepare("SELECT DISTINCT blob_id FROM blob_refs WHERE session_id=?1")?;
            let blob_ids: Vec<Option<String>> = stmt.query_map([id], |r| r.get(0))?.collect::<rusqlite::Result<Vec<_>>>()?;
            drop(stmt);
            for blob_id in blob_ids.into_iter().flatten() {
                let catalog_hash: Option<Option<String>> = tx
                    .query_row("SELECT hash FROM blob_catalog WHERE id=?1", [&blob_id], |r| r.get(0))
                    .optional()?;
                hashes.push(catalog_hash.flatten().unwrap_or(blob_id));
            }
        }
        hashes.sort();
        hashes.dedup();
        tx.execute("DELETE FROM sessions WHERE id=?1", [id])?;
        tx.execute("DELETE FROM tool_state WHERE session_id=?1", [id])?;
        tx.execute("DELETE FROM messages WHERE session_id=?1", [id])?;
        tx.execute("DELETE FROM session_asset WHERE session_id=?1", [id])?;
        tx.execute("DELETE FROM inbox_items WHERE session_id=?1", [id])?;
        tx.execute("DELETE FROM blob_refs WHERE session_id=?1", [id])?;
        tx.execute("DELETE FROM events WHERE session_id=?1", [id])?;
        for hash in &hashes {
            let remaining_refs: i64 = tx.query_row(
                "SELECT COUNT(*) FROM blob_refs \
                 WHERE blob_id = ?1 OR blob_id IN (SELECT id FROM blob_catalog WHERE hash = ?1)",
                [hash],
                |r| r.get(0),
            )?;
            let remaining_catalog: i64 = tx.query_row("SELECT COUNT(*) FROM blob_catalog WHERE hash = ?1", [hash], |r| r.get(0))?;
            if remaining_refs == 0 && remaining_catalog == 0 {
                tx.execute("DELETE FROM blobs WHERE hash=?1", [hash])?;
            }
        }
        tx.commit()?;
        Ok(())
    }

    pub fn insert_message(&self, session_id: &str, msg: &Value) -> anyhow::Result<()> {
        let data_json = msg.to_string();
        let c = self.conn.lock().unwrap();
        message_insert_json_on(&c, session_id, msg, &data_json)?;
        Ok(())
    }

    /// Insert a message at an explicit durable sequence (forks preserve the
    /// source history's seq). The internal `seq` value is not stored in the
    /// message JSON payload.
    pub fn insert_message_at_seq(&self, session_id: &str, msg: &Value, seq: i64) -> anyhow::Result<()> {
        let mut clean = msg.clone();
        if let Some(object) = clean.as_object_mut() {
            object.remove("seq");
        }
        let data_json = clean.to_string();
        let created = clean.pointer("/time/created").and_then(Value::as_i64).unwrap_or(0);
        let updated = clean.pointer("/time/updated").and_then(Value::as_i64).unwrap_or(created);
        let c = self.conn.lock().unwrap();
        c.prepare_cached(
            "INSERT OR REPLACE INTO messages(id,session_id,data_json,time_created,seq,time_updated) \
             VALUES(?1,?2,?3,?4,?5,?6)",
        )?
        .execute(rusqlite::params![
            clean.get("id").and_then(Value::as_str),
            session_id,
            data_json,
            created,
            seq,
            updated,
        ])?;
        Ok(())
    }

    /// First message row after `after_rowid` whose compact JSON contains a
    /// tool-result data URI. Used by the lazy inline-media migration to scan
    /// old sessions one row at a time instead of loading the whole transcript.
    pub fn first_message_row_with_data_uri(&self, session_id: &str, after_rowid: i64) -> anyhow::Result<Option<(i64, String, String)>> {
        let c = self.conn.lock().unwrap();
        let row = c
            .query_row(
                "SELECT rowid, id, data_json FROM messages \
                 WHERE session_id = ?1 AND rowid > ?2 AND data_json LIKE '%\"uri\":\"data:%' \
                 ORDER BY rowid ASC LIMIT 1",
                rusqlite::params![session_id, after_rowid],
                |r| Ok((r.get::<_, i64>(0)?, r.get::<_, String>(1)?, r.get::<_, String>(2)?)),
            )
            .optional()?;
        Ok(row)
    }

    /// Replace a message row's JSON without changing its id, seq, or
    /// timestamps. Used by lazy media externalization backfill.
    pub fn update_message_data_json(&self, session_id: &str, message_id: &str, msg: &Value) -> anyhow::Result<()> {
        let c = self.conn.lock().unwrap();
        c.execute(
            "UPDATE messages SET data_json = ?1 WHERE id = ?2 AND session_id = ?3",
            rusqlite::params![msg.to_string(), message_id, session_id],
        )?;
        Ok(())
    }

    pub fn list_messages(&self, session_id: &str) -> anyhow::Result<Vec<Value>> {
        let rows = {
            let c = self.conn.lock().unwrap();
            let mut stmt = c.prepare_cached("SELECT id, data_json FROM messages WHERE session_id=?1 ORDER BY time_created, id")?;
            let rows = stmt.query_map([session_id], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?)))?;
            rows.collect::<rusqlite::Result<Vec<_>>>()?
        };
        Ok(rows
            .into_iter()
            .map(|(id, s)| {
                let mut v: Value = serde_json::from_str(&s).unwrap_or(Value::Null);
                if v.get("id").is_none() {
                    if let Some(o) = v.as_object_mut() {
                        o.insert("id".to_string(), Value::String(id));
                    }
                }
                v
            })
            .collect())
    }

    /// Messages in durable order (`seq`), regardless of `time_created`.
    /// Unlike `list_messages` (time-ordered), this preserves the order
    /// rows were inserted: every sanctioned writer stores a non-NULL
    /// `seq` assigned monotonically per session (see `message_insert_on`,
    /// the compat trigger, and the `migrate_messages` backfill), so the
    /// order is served by `idx_messages_session_seq` with no temp B-tree
    /// (`rowid` itself is not indexable). Residual NULL-`seq` rows
    /// (migration backfill blocked by a unique collision, or direct-table
    /// writes) sort last, by `rowid` among themselves.
    /// Whether the session has any stored user message. One SQLite
    /// `EXISTS` probe (no transcript parse) for the auto-title gate.
    pub fn session_has_user_message(&self, session_id: &str) -> bool {
        let Ok(c) = self.conn.lock() else {
            return false;
        };
        let found: rusqlite::Result<i64> = c.query_row(
            "SELECT 1 FROM messages WHERE session_id = ?1 AND json_extract(data_json, '$.type') = 'user' LIMIT 1",
            [session_id],
            |row| row.get(0),
        );
        found.is_ok()
    }

    /// Latest durable message of one JSON `type` for a session, parsed
    /// directly from one SQL-filtered row. Avoids loading/parsing the whole
    /// transcript just to find the newest idle/compaction/status message.
    pub fn latest_message_of_type(&self, session_id: &str, message_type: &str) -> Option<Value> {
        let c = self.conn.lock().ok()?;
        // Non-NULL seq rows are ordered by `idx_messages_session_seq`
        // backwards so the first matching row is found without scanning or
        // JSON-decoding older (potentially huge) messages. Legacy NULL-seq
        // rows sort last in the original ordering, so only query them when no
        // sequenced row matched.
        let mut stmt = c
            .prepare_cached(
                "SELECT data_json FROM messages WHERE session_id = ?1 AND seq IS NOT NULL \
                 AND json_extract(data_json, '$.type') = ?2 \
                 ORDER BY seq DESC, rowid DESC LIMIT 1",
            )
            .ok()?;
        let text: Option<String> = stmt
            .query_row(rusqlite::params![session_id, message_type], |row| row.get(0))
            .optional()
            .ok()?;
        let text = match text {
            Some(text) => Some(text),
            None => {
                let mut legacy = c
                    .prepare_cached(
                        "SELECT data_json FROM messages WHERE session_id = ?1 AND seq IS NULL \
                         AND json_extract(data_json, '$.type') = ?2 ORDER BY rowid DESC LIMIT 1",
                    )
                    .ok()?;
                legacy
                    .query_row(rusqlite::params![session_id, message_type], |row| row.get(0))
                    .optional()
                    .ok()?
            }
        };
        text.and_then(|text| serde_json::from_str(&text).ok())
    }

    pub fn list_messages_durable(&self, session_id: &str) -> anyhow::Result<Vec<Value>> {
        let raw = {
            let c = self.conn.lock().unwrap();
            let mut stmt = c.prepare_cached("SELECT data_json FROM messages WHERE session_id=?1 ORDER BY seq NULLS LAST, rowid")?;
            let rows = stmt.query_map([session_id], |r| r.get::<_, String>(0))?;
            rows.collect::<rusqlite::Result<Vec<_>>>()?
        };
        Ok(raw
            .into_iter()
            .map(|s| serde_json::from_str::<Value>(&s).unwrap_or(Value::Null))
            .collect())
    }

    /// Fresh session placement/revert inputs for the session asset index:
    /// `(directory, workspaceID, staged revert messageID)`. Reads the
    /// durable row directly (not the RAM session cache), matching upstream
    /// `SessionAsset.placement`/`revertSeq`.
    pub fn session_asset_context(&self, session_id: &str) -> anyhow::Result<Option<(String, Option<String>, Option<String>)>> {
        let c = self.conn.lock().unwrap();
        let row: Option<(Option<String>, Option<String>, Option<String>)> = c
            .query_row(
                "SELECT directory, workspace_id, revert_json FROM sessions WHERE id = ?1",
                [session_id],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
            )
            .optional()?;
        Ok(row.map(|(directory, workspace_id, revert_json)| {
            let revert_message_id = revert_json
                .as_deref()
                .and_then(|text| serde_json::from_str::<Value>(text).ok())
                .and_then(|value| value.get("messageID").and_then(Value::as_str).map(str::to_owned));
            (directory.unwrap_or_default(), workspace_id, revert_message_id)
        }))
    }

    /// Messages in durable (`seq`) order with their effective seq and
    /// message time, for asset extraction. Uses SQLite's stored JSON blob
    /// directly; no rendered/redacted message projection.
    pub fn session_asset_messages(&self, session_id: &str) -> anyhow::Result<Vec<(String, i64, i64, Value)>> {
        let c = self.conn.lock().unwrap();
        let mut stmt = c.prepare(
            "SELECT id, COALESCE(seq, rowid), \
                    COALESCE(time_created, json_extract(data_json, '$.time.created'), 0), data_json \
             FROM messages WHERE session_id = ?1 ORDER BY seq NULLS LAST, rowid",
        )?;
        let rows = stmt.query_map([session_id], |r| {
            let id: String = r.get(0)?;
            let seq: i64 = r.get(1)?;
            let created: i64 = r.get(2)?;
            let text: String = r.get(3)?;
            Ok((id, seq, created, serde_json::from_str::<Value>(&text).unwrap_or(Value::Null)))
        })?;
        Ok(rows.collect::<rusqlite::Result<Vec<_>>>()?)
    }

    /// Stored referenced blobs for asset rows. Each returned blob has a
    /// durable catalog id; a hash-only stored/ref'd blob (the media-path
    /// keying) gets a deterministic catalog row lazily so `blobID` is
    /// resolvable through `/api/experimental/blob/:id/content`.
    pub fn resolve_session_asset_blobs(&self, hashes: &[String], session_id: &str) -> anyhow::Result<HashMap<String, SessionAssetBlob>> {
        let mut out = HashMap::new();
        if hashes.is_empty() {
            return Ok(out);
        }
        let mut conn = self.conn.lock().unwrap();
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        for hash in hashes {
            let stored: Option<(Option<i64>, Option<String>)> = tx
                .query_row("SELECT length(data), mime FROM blobs WHERE hash = ?1", [hash], |r| {
                    Ok((r.get(0)?, r.get(1)?))
                })
                .optional()?;
            let Some((data_len, mime)) = stored else {
                continue;
            };
            let referenced: Option<i64> = tx
                .query_row(
                    "SELECT 1 FROM blob_refs WHERE blob_id = ?1 \
                     OR blob_id IN (SELECT id FROM blob_catalog WHERE hash = ?1) LIMIT 1",
                    [hash],
                    |r| r.get(0),
                )
                .optional()?;
            if referenced.is_none() {
                continue;
            }
            let existing: Option<(String, Option<i64>)> = tx
                .query_row(
                    "SELECT id, size FROM blob_catalog WHERE hash = ?1 \
                     ORDER BY CASE WHEN session_id = ?2 THEN 0 ELSE 1 END, created ASC, rowid ASC LIMIT 1",
                    rusqlite::params![hash, session_id],
                    |r| Ok((r.get(0)?, r.get(1)?)),
                )
                .optional()?;
            let (id, bytes) = if let Some((id, size)) = existing {
                (id, size.unwrap_or(data_len.unwrap_or(0)))
            } else {
                let fallback_hash = sha256_hex(hash.as_bytes());
                let id = if hash.len() >= 26 {
                    format!("blob_{}{}", &hash[..12], &hash[12..26])
                } else {
                    format!("blob_{}{}", &fallback_hash[..12], &fallback_hash[12..26])
                };
                let mime = mime.unwrap_or_else(|| "application/octet-stream".to_string());
                let size = data_len.unwrap_or(0);
                let now = now_ms();
                tx.execute(
                    "INSERT OR IGNORE INTO blob_catalog(id, hash, mime, size, created, metadata_json, name, session_id, type, updated) \
                     VALUES(?1, ?2, ?3, ?4, ?5, NULL, NULL, ?6, ?7, ?8)",
                    rusqlite::params![id, hash, mime, size, now, session_id, blob_type_for_mime(&mime), now],
                )?;
                let chosen: Option<(String, Option<i64>)> = tx
                    .query_row(
                        "SELECT id, size FROM blob_catalog WHERE hash = ?1 \
                         ORDER BY CASE WHEN session_id = ?2 THEN 0 ELSE 1 END, created ASC, rowid ASC LIMIT 1",
                        rusqlite::params![hash, session_id],
                        |r| Ok((r.get(0)?, r.get(1)?)),
                    )
                    .optional()?;
                match chosen {
                    Some((chosen_id, chosen_size)) => (chosen_id, chosen_size.unwrap_or(size)),
                    None => (id, size),
                }
            };
            out.insert(hash.clone(), SessionAssetBlob { id, bytes });
        }
        tx.commit()?;
        Ok(out)
    }

    /// Persisted asset rows for a session, oldest first by seq/position.
    pub fn list_session_asset_rows(&self, session_id: &str) -> anyhow::Result<Vec<SessionAssetRow>> {
        let c = self.conn.lock().unwrap();
        Ok(load_session_asset_rows_on(&c, session_id)?)
    }

    /// Atomic index update matching upstream `asset.ts write`: rows that
    /// are gone are removed unless their file path could not be checked,
    /// unchanged rows keep `time_updated`, new/changed rows stamp now.
    pub fn write_session_asset_rows(
        &self,
        session_id: &str,
        mut next: Vec<SessionAssetRow>,
        unchecked: &std::collections::HashSet<String>,
    ) -> anyhow::Result<SessionAssetDiff> {
        let mut conn = self.conn.lock().unwrap();
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let session_exists: Option<i64> = tx
            .query_row("SELECT 1 FROM sessions WHERE id = ?1", [session_id], |r| r.get(0))
            .optional()?;
        if session_exists.is_none() {
            return Ok(SessionAssetDiff::default());
        }
        let existing = load_session_asset_rows_on(&tx, session_id)?;
        let mut existing_by_id: HashMap<String, SessionAssetRow> = existing.iter().cloned().map(|row| (row.id.clone(), row)).collect();
        let wanted: std::collections::HashSet<String> = next.iter().map(|row| row.id.clone()).collect();
        let mut diff = SessionAssetDiff::default();
        for row in existing {
            if !wanted.contains(&row.id) && !(row.path.is_some() && unchecked.contains(&row.message_id)) {
                tx.execute("DELETE FROM session_asset WHERE id = ?1", [&row.id])?;
                existing_by_id.remove(&row.id);
                diff.removed.push(row);
            }
        }
        for row in next.iter_mut() {
            row.session_id = session_id.to_string();
            let same = existing_by_id.get(&row.id).is_some_and(|current| same_asset_row(current, row));
            if same {
                continue;
            }
            let preserve_path = existing_by_id
                .get(&row.id)
                .is_some_and(|current| current.path.is_some() && row.path.is_none() && unchecked.contains(&row.message_id));
            if preserve_path {
                continue;
            }
            let now = now_ms();
            row.time_updated = now;
            if existing_by_id.contains_key(&row.id) {
                tx.execute(
                    "UPDATE session_asset SET session_id=?2, message_id=?3, seq=?4, position=?5, call_id=?6, \
                     source=?7, type=?8, mime=?9, name=?10, key=?11, blob_id=?12, path=?13, environment_id=?14, \
                     bytes=?15, width=?16, height=?17, duration_ms=?18, text=?19, time_created=?20, time_updated=?21 \
                     WHERE id=?1",
                    rusqlite::params![
                        row.id,
                        row.session_id,
                        row.message_id,
                        row.seq,
                        row.position,
                        row.call_id,
                        row.source,
                        row.kind,
                        row.mime,
                        row.name,
                        row.key,
                        row.blob_id,
                        row.path,
                        row.environment_id,
                        row.bytes,
                        row.width,
                        row.height,
                        row.duration_ms,
                        row.text,
                        row.time_created,
                        row.time_updated
                    ],
                )?;
                diff.updated.push(row.clone());
            } else {
                tx.execute(
                    "INSERT INTO session_asset(id, session_id, message_id, seq, position, call_id, source, type, mime, \
                     name, key, blob_id, path, environment_id, bytes, width, height, duration_ms, text, time_created, time_updated) \
                     VALUES(?1,?2,?3,?4,?5,?6,?7,?8,?9,?10,?11,?12,?13,?14,?15,?16,?17,?18,?19,?20,?21)",
                    rusqlite::params![
                        row.id,
                        row.session_id,
                        row.message_id,
                        row.seq,
                        row.position,
                        row.call_id,
                        row.source,
                        row.kind,
                        row.mime,
                        row.name,
                        row.key,
                        row.blob_id,
                        row.path,
                        row.environment_id,
                        row.bytes,
                        row.width,
                        row.height,
                        row.duration_ms,
                        row.text,
                        row.time_created,
                        row.time_updated
                    ],
                )?;
                diff.added.push(row.clone());
            }
        }
        tx.commit()?;
        Ok(diff)
    }

    /// Durable insertion sequence (effective `seq`: the stored `seq`, or
    /// `rowid` for a residual NULL-`seq` row — the compat view's
    /// `COALESCE(seq, rowid)`) of `message_id` within `session_id`, or
    /// `None` if no such message is stored under that session. This is
    /// the cursor currency of [`Db::list_messages_durable_page`].
    pub fn message_seq(&self, session_id: &str, message_id: &str) -> anyhow::Result<Option<i64>> {
        let c = self.conn.lock().unwrap();
        let mut stmt = c.prepare_cached("SELECT COALESCE(seq, rowid) FROM messages WHERE session_id = ?1 AND id = ?2")?;
        let seq: Option<i64> = stmt.query_row(rusqlite::params![session_id, message_id], |r| r.get(0)).optional()?;
        Ok(seq)
    }

    /// All message ids of a session mapped to their effective durable seq.
    pub fn message_seqs(&self, session_id: &str) -> anyhow::Result<HashMap<String, i64>> {
        let c = self.conn.lock().unwrap();
        let mut stmt = c.prepare_cached("SELECT id, COALESCE(seq, rowid) FROM messages WHERE session_id = ?1")?;
        let rows = stmt.query_map([session_id], |r| Ok((r.get::<_, String>(0)?, r.get::<_, i64>(1)?)))?;
        let mut out = HashMap::new();
        for row in rows {
            let (id, seq) = row?;
            out.insert(id, seq);
        }
        Ok(out)
    }

    /// Read the persisted tool-update state row:
    /// `(model, epoch_start, baseline_json, changes_json)`.
    pub fn load_tool_state(&self, session_id: &str) -> anyhow::Result<Option<(String, i64, String, String)>> {
        let c = self.conn.lock().unwrap();
        let row = c
            .query_row(
                "SELECT model, epoch_start, baseline, changes FROM tool_state WHERE session_id = ?1",
                [session_id],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)),
            )
            .optional()?;
        Ok(row)
    }

    pub fn load_tool_blobs(&self, hashes: &[String]) -> anyhow::Result<HashMap<String, String>> {
        let c = self.conn.lock().unwrap();
        let mut stmt = c.prepare_cached("SELECT value FROM tool_blob WHERE hash = ?1")?;
        let mut out = HashMap::new();
        for hash in hashes {
            let value: Option<String> = stmt.query_row([hash], |r| r.get(0)).optional()?;
            if let Some(value) = value {
                out.insert(hash.clone(), value);
            }
        }
        Ok(out)
    }

    pub fn save_tool_state(
        &self,
        session_id: &str,
        model: &str,
        epoch_start: i64,
        baseline: &str,
        changes: &str,
        blobs: &[(String, String)],
    ) -> anyhow::Result<()> {
        let mut conn = self.conn.lock().unwrap();
        let tx = conn.transaction()?;
        {
            let mut insert_blob = tx.prepare("INSERT OR IGNORE INTO tool_blob(hash, value) VALUES(?1, ?2)")?;
            for (hash, value) in blobs {
                insert_blob.execute(rusqlite::params![hash, value])?;
            }
        }
        tx.execute(
            "INSERT INTO tool_state(session_id, model, epoch_start, baseline, changes) VALUES(?1, ?2, ?3, ?4, ?5) \
             ON CONFLICT(session_id) DO UPDATE SET model = excluded.model, epoch_start = excluded.epoch_start, \
             baseline = excluded.baseline, changes = excluded.changes",
            rusqlite::params![session_id, model, epoch_start, baseline, changes],
        )?;
        tx.commit()?;
        Ok(())
    }

    pub fn update_tool_state_changes(&self, session_id: &str, changes: &str) -> anyhow::Result<()> {
        let c = self.conn.lock().unwrap();
        c.execute(
            "UPDATE tool_state SET changes = ?1 WHERE session_id = ?2",
            rusqlite::params![changes, session_id],
        )?;
        Ok(())
    }

    pub fn delete_tool_state(&self, session_id: &str) -> anyhow::Result<()> {
        let c = self.conn.lock().unwrap();
        c.execute("DELETE FROM tool_state WHERE session_id = ?1", [session_id])?;
        Ok(())
    }

    pub fn clear_tool_state_if_model_changed(&self, session_id: &str, model: &str) -> anyhow::Result<()> {
        let c = self.conn.lock().unwrap();
        c.execute(
            "DELETE FROM tool_state WHERE session_id = ?1 AND model != ?2",
            rusqlite::params![session_id, model],
        )?;
        Ok(())
    }

    /// Durable insertion sequence of `message_id` within `session_id` —
    /// alias of [`Db::message_seq`]: since the durable listings order by
    /// `seq`, the value returned (and used by cursor callers such as
    /// `Engine::diff_since`) is the effective seq, not the raw `rowid`;
    /// the name is retained for existing callers. `None` if no such
    /// message is stored under that session.
    pub fn message_rowid_by_id(&self, session_id: &str, message_id: &str) -> anyhow::Result<Option<i64>> {
        self.message_seq(session_id, message_id)
    }

    /// One page of messages in durable order (`seq` ASC), pushed into SQL
    /// (`ORDER BY seq LIMIT ?` on `idx_messages_session_seq`) so a page
    /// costs O(page), not O(transcript) — unlike `list_messages_durable`,
    /// which loads every row.
    ///
    /// Cursors are exclusive effective `seq`s (see [`Db::message_seq`]):
    /// - `after_seq` alone (or both cursors): the first `limit` rows with
    ///   `seq > after_seq` (and `seq < before_seq` when also given),
    ///   ASC — a forward walk chaining `after_seq` off each page's last row.
    /// - `before_seq` alone: the latest `limit` rows with
    ///   `seq < before_seq`, returned ASC — the page immediately
    ///   preceding the cursor, mirroring [`Db::list_messages_page`].
    /// - Neither: the first `limit` rows. `limit = 0`, an unknown session, or
    ///   a cursor at/past the boundary yields an empty page.
    ///
    /// Cursor comparisons are on the stored `seq`, so residual
    /// NULL-`seq` rows (see `list_messages_durable`) are not reachable
    /// through a cursor; they appear only in the unbounded listing, last.
    pub fn list_messages_durable_page(
        &self,
        session_id: &str,
        limit: usize,
        before_seq: Option<i64>,
        after_seq: Option<i64>,
    ) -> anyhow::Result<Vec<Value>> {
        let limit = i64::try_from(limit).unwrap_or(i64::MAX);
        let (raw, reverse) = {
            let c = self.conn.lock().unwrap();
            // Backward page: fetch the `limit` rows nearest the cursor in DESC
            // seq order, then flip back to ASC presentation (as
            // `list_messages_page` does for its `before` cursor).
            if after_seq.is_none() {
                if let Some(before) = before_seq {
                    let mut stmt = c.prepare_cached(
                    "SELECT data_json FROM messages WHERE session_id = ?1 AND seq < ?2 ORDER BY seq DESC NULLS LAST, rowid DESC LIMIT ?3",
                )?;
                    let rows = stmt.query_map(rusqlite::params![session_id, before, limit], |r| r.get::<_, String>(0))?;
                    (rows.collect::<rusqlite::Result<Vec<_>>>()?, true)
                } else {
                    let mut stmt = c.prepare_cached(
                        "SELECT data_json FROM messages \
                         WHERE session_id = ?1 \
                         AND (?2 IS NULL OR seq > ?2) \
                         AND (?3 IS NULL OR seq < ?3) \
                         ORDER BY seq ASC NULLS LAST, rowid LIMIT ?4",
                    )?;
                    let rows = stmt.query_map(rusqlite::params![session_id, after_seq, before_seq, limit], |r| {
                        r.get::<_, String>(0)
                    })?;
                    (rows.collect::<rusqlite::Result<Vec<_>>>()?, false)
                }
            } else {
                let mut stmt = c.prepare_cached(
                    "SELECT data_json FROM messages \
             WHERE session_id = ?1 \
             AND (?2 IS NULL OR seq > ?2) \
             AND (?3 IS NULL OR seq < ?3) \
             ORDER BY seq ASC NULLS LAST, rowid LIMIT ?4",
                )?;
                let rows = stmt.query_map(rusqlite::params![session_id, after_seq, before_seq, limit], |r| {
                    r.get::<_, String>(0)
                })?;
                (rows.collect::<rusqlite::Result<Vec<_>>>()?, false)
            }
        };
        let mut out: Vec<Value> = raw
            .into_iter()
            .map(|s| serde_json::from_str::<Value>(&s).unwrap_or(Value::Null))
            .collect();
        if reverse {
            out.reverse();
        }
        Ok(out)
    }

    /// Number of stored messages in `session_id` (0 for an unknown session),
    /// via SQL `COUNT(*)` — no transcript load.
    pub fn count_messages(&self, session_id: &str) -> anyhow::Result<i64> {
        let c = self.conn.lock().unwrap();
        let mut stmt = c.prepare_cached("SELECT COUNT(*) FROM messages WHERE session_id = ?1")?;
        Ok(stmt.query_row([session_id], |r| r.get(0))?)
    }

    /// Ordered message ids only (`(time_created, id)`, the [`Db::list_messages`]
    /// order) without reading/parsing any `data_json` payload. Used by
    /// `Engine::messages` to detect that every persisted id is already in the
    /// RAM cache and skip a full transcript reload.
    pub fn message_ids(&self, session_id: &str) -> anyhow::Result<Vec<String>> {
        let c = self.conn.lock().unwrap();
        let mut stmt = c.prepare("SELECT id FROM messages WHERE session_id = ?1 ORDER BY time_created, id")?;
        let rows = stmt.query_map([session_id], |r| r.get::<_, String>(0))?;
        Ok(rows.collect::<rusqlite::Result<Vec<_>>>()?)
    }

    /// Whether one message id exists in `session_id` (targeted EXISTS probe).
    pub fn message_exists(&self, session_id: &str, id: &str) -> anyhow::Result<bool> {
        let c = self.conn.lock().unwrap();
        let mut stmt = c.prepare_cached("SELECT EXISTS(SELECT 1 FROM messages WHERE session_id = ?1 AND id = ?2)")?;
        let found: i64 = stmt.query_row(rusqlite::params![session_id, id], |r| r.get(0))?;
        Ok(found != 0)
    }

    /// Direct child session ids of `parent_id` without loading/parsing full
    /// session projections.
    pub fn child_session_ids(&self, parent_id: &str) -> anyhow::Result<Vec<String>> {
        let c = self.conn.lock().unwrap();
        let mut stmt = c.prepare_cached("SELECT id FROM sessions WHERE parent_id = ?1 ORDER BY rowid ASC")?;
        let rows = stmt.query_map([parent_id], |r| r.get::<_, String>(0))?;
        rows.collect::<rusqlite::Result<Vec<_>>>().map_err(Into::into)
    }

    /// Ordered message ids in durable insertion (`rowid`) order without
    /// decoding payloads. Used to prove the loaded RAM transcript matches the
    /// durable sequence before reusing it for read-only projections.
    pub fn message_ids_rowid(&self, session_id: &str) -> anyhow::Result<Vec<String>> {
        let c = self.conn.lock().unwrap();
        let mut stmt = c.prepare_cached("SELECT id FROM messages WHERE session_id = ?1 ORDER BY rowid ASC")?;
        let rows = stmt.query_map([session_id], |r| r.get::<_, String>(0))?;
        Ok(rows.collect::<rusqlite::Result<Vec<_>>>()?)
    }

    /// Whether any stored row still has a residual NULL `seq` (direct-table
    /// writers). Durable pagination orders by `seq` only when every row has
    /// one; otherwise callers fall back to the rowid-based full path so
    /// NULL-`seq` rows stay ordered exactly as before.
    pub fn has_null_message_seq(&self, session_id: &str) -> anyhow::Result<bool> {
        let c = self.conn.lock().unwrap();
        let mut stmt = c.prepare_cached("SELECT 1 FROM messages WHERE session_id = ?1 AND seq IS NULL LIMIT 1")?;
        let found: Option<i64> = stmt.query_row([session_id], |r| r.get(0)).optional()?;
        Ok(found.is_some())
    }

    /// Raw SQL page over durable order (`seq`), with `type` filtered in SQL
    /// (`json_extract(data_json, '$.type')`) and bounded to `limit` rows so a
    /// page costs O(page) instead of parsing the whole transcript. Returns
    /// `(id, data_json)` pairs for the caller to decode outside the DB lock,
    /// preserving its stored-decode-failure logging/fallback. `descending`
    /// selects `seq < anchor_seq` ordered DESC (the next page toward older
    /// rows); otherwise `seq > anchor_seq` ordered ASC. An absent anchor opens
    /// the first page in that direction. Residual NULL-`seq` rows are guarded
    /// by [`Db::has_null_message_seq`] before callers use this path.
    pub fn list_messages_page_by_seq(
        &self,
        session_id: &str,
        type_filter: Option<&str>,
        descending: bool,
        anchor_seq: Option<i64>,
        limit: usize,
    ) -> anyhow::Result<Vec<(String, String)>> {
        let c = self.conn.lock().unwrap();
        let limit = i64::try_from(limit).unwrap_or(i64::MAX);
        let sql = if descending {
            "SELECT id, data_json FROM messages WHERE session_id = ?1 \
             AND (?2 IS NULL OR json_extract(data_json, '$.type') = ?2) \
             AND (?3 IS NULL OR seq < ?3) \
             ORDER BY seq DESC, rowid DESC LIMIT ?4"
        } else {
            "SELECT id, data_json FROM messages WHERE session_id = ?1 \
             AND (?2 IS NULL OR json_extract(data_json, '$.type') = ?2) \
             AND (?3 IS NULL OR seq > ?3) \
             ORDER BY seq ASC, rowid ASC LIMIT ?4"
        };
        let mut stmt = c.prepare_cached(sql)?;
        let rows = stmt.query_map(rusqlite::params![session_id, type_filter, anchor_seq, limit], |r| {
            Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?))
        })?;
        Ok(rows.collect::<rusqlite::Result<Vec<_>>>()?)
    }

    /// Latest `limit` messages strictly before `before` (a message id; `None` =
    /// latest overall), returned in ASC `(time_created, id)` order like
    /// `list_messages`. An unknown `before` id yields an empty page.
    pub fn list_messages_page(&self, session_id: &str, limit: usize, before: Option<&str>) -> anyhow::Result<Vec<Value>> {
        let c = self.conn.lock().unwrap();
        let cursor = match before {
            Some(before_id) => match c
                .query_row(
                    "SELECT time_created, id FROM messages WHERE session_id = ?1 AND id = ?2",
                    rusqlite::params![session_id, before_id],
                    |r| Ok((r.get::<_, i64>(0)?, r.get::<_, String>(1)?)),
                )
                .optional()?
            {
                Some(pair) => Some(pair),
                None => return Ok(Vec::new()),
            },
            None => None,
        };
        let (cursor_time, cursor_id) = match &cursor {
            Some((time, id)) => (Some(*time), Some(id.as_str())),
            None => (None, None),
        };
        let limit = i64::try_from(limit).unwrap_or(i64::MAX);
        let mut stmt = c.prepare(
            "SELECT data_json FROM messages \
             WHERE session_id = ?1 \
             AND (?3 IS NULL OR time_created < ?3 OR (time_created = ?3 AND id < ?4)) \
             ORDER BY time_created DESC, id DESC LIMIT ?2",
        )?;
        let rows = stmt.query_map(rusqlite::params![session_id, limit, cursor_time, cursor_id], |r| {
            r.get::<_, String>(0)
        })?;
        let mut out: Vec<Value> = rows
            .map(|r| r.map(|s| serde_json::from_str::<Value>(&s).unwrap_or(Value::Null)))
            .collect::<rusqlite::Result<Vec<_>>>()?;
        out.reverse();
        Ok(out)
    }

    fn allocate_event_seq(&self, buffer: &mut EventBuffer) -> anyhow::Result<i64> {
        if let Some(next) = buffer.next_seq {
            buffer.next_seq = Some(next + 1);
            return Ok(next);
        }
        let max_seq: i64 = {
            let c = self.conn.lock().unwrap();
            let mut stmt = c.prepare_cached("SELECT COALESCE(MAX(seq), 0) FROM events")?;
            stmt.query_row([], |row| row.get(0))?
        };
        let next = max_seq + 1;
        buffer.next_seq = Some(next + 1);
        Ok(next)
    }

    /// Flush queued event rows to SQLite in one transaction. Called on reads
    /// and when the in-memory batch fills up.
    pub fn flush_events(&self) -> anyhow::Result<()> {
        let _flush_guard = self.event_flush.lock().unwrap_or_else(|err| err.into_inner());
        let rows = {
            let mut buffer = self.event_buffer.lock().unwrap_or_else(|err| err.into_inner());
            if buffer.rows.is_empty() {
                return Ok(());
            }
            std::mem::take(&mut buffer.rows)
        };
        let result = (|| -> anyhow::Result<()> {
            let mut c = self.conn.lock().unwrap();
            let tx = c.transaction_with_behavior(TransactionBehavior::Immediate)?;
            {
                let mut seq_stmt = tx.prepare_cached(
                    "INSERT INTO event_sequences(aggregate_id, seq) VALUES(?1, ?2) \
                     ON CONFLICT(aggregate_id) DO UPDATE SET seq = MAX(event_sequences.seq, excluded.seq)",
                )?;
                let mut event_stmt = tx.prepare_cached(
                    "INSERT INTO events(seq, session_id, type, data_json, time_created, aggregate_id, aggregate_seq) \
                     VALUES(?1, ?2, ?3, ?4, ?5, ?6, ?7)",
                )?;
                let mut aggregate_seqs: BTreeMap<&str, i64> = BTreeMap::new();
                for row in &rows {
                    if let (Some(aggregate_id), Some(aggregate_seq)) = (&row.aggregate_id, row.aggregate_seq) {
                        aggregate_seqs
                            .entry(aggregate_id.as_str())
                            .and_modify(|max| *max = (*max).max(aggregate_seq))
                            .or_insert(aggregate_seq);
                    }
                    event_stmt.execute(rusqlite::params![
                        row.seq,
                        row.session_id,
                        row.ty,
                        row.data_json,
                        row.created,
                        row.aggregate_id,
                        row.aggregate_seq
                    ])?;
                }
                for (aggregate_id, aggregate_seq) in aggregate_seqs {
                    seq_stmt.execute(rusqlite::params![aggregate_id, aggregate_seq])?;
                }
            }
            tx.commit()?;
            Ok(())
        })();
        if let Err(error) = result {
            let mut buffer = self.event_buffer.lock().unwrap_or_else(|err| err.into_inner());
            let newer = std::mem::take(&mut buffer.rows);
            buffer.rows = rows;
            buffer.rows.extend(newer);
            return Err(error);
        }
        Ok(())
    }

    pub fn insert_event(&self, session_id: Option<&str>, ty: &str, data: &Value) -> anyhow::Result<i64> {
        let created = data
            .pointer("/time/created")
            .and_then(|v| v.as_i64())
            .or_else(|| data.get("time_created").and_then(|v| v.as_i64()))
            .unwrap_or_else(now_ms);
        let durable = crate::types::durable_event_version(ty).is_some();
        let data_json = data.to_string();
        let (aggregate_id, aggregate_seq) = if durable {
            let aggregate = crate::types::durable_aggregate_id(ty, session_id, data);
            let aggregate_seq = self.next_durable_seq(&aggregate)?;
            (Some(aggregate), Some(aggregate_seq))
        } else {
            (None, None)
        };
        let (seq, should_flush) = {
            let mut buffer = self.event_buffer.lock().unwrap_or_else(|err| err.into_inner());
            let seq = self.allocate_event_seq(&mut buffer)?;
            buffer.rows.push(PendingEventRow {
                seq,
                session_id: session_id.map(str::to_owned),
                ty: ty.to_owned(),
                data_json,
                created,
                aggregate_id,
                aggregate_seq,
            });
            (seq, buffer.rows.len() >= 64)
        };
        if should_flush {
            self.flush_events()?;
        }
        Ok(seq)
    }

    /// Next per-aggregate durable event sequence (persisted in
    /// `event_sequences`; upstream bus.ts event sequence allocation).
    pub fn next_durable_seq(&self, aggregate_id: &str) -> anyhow::Result<i64> {
        let mut cache = self.durable_seq_cache.lock().unwrap_or_else(|err| err.into_inner());
        if let Some(seq) = cache.get_mut(aggregate_id) {
            *seq = seq.checked_add(1).context("durable event sequence overflow")?;
            return Ok(*seq);
        }
        let mut base: i64 = {
            let c = self.conn.lock().unwrap();
            let stored: i64 = {
                let mut stmt = c.prepare_cached("SELECT COALESCE(MAX(seq), 0) FROM event_sequences WHERE aggregate_id = ?1")?;
                stmt.query_row([aggregate_id], |row| row.get(0)).optional()?.unwrap_or(0)
            };
            let emitted: i64 = {
                let mut stmt = c.prepare_cached("SELECT COALESCE(MAX(aggregate_seq), 0) FROM events WHERE aggregate_id = ?1")?;
                stmt.query_row([aggregate_id], |row| row.get(0)).optional()?.unwrap_or(0)
            };
            stored.max(emitted)
        };
        // Any queued event rows for this aggregate may carry a higher seq that
        // has not reached `events`/`event_sequences` yet.
        let buffer = self.event_buffer.lock().unwrap_or_else(|err| err.into_inner());
        for row in &buffer.rows {
            if row.aggregate_id.as_deref() == Some(aggregate_id)
                && let Some(seq) = row.aggregate_seq
            {
                base = base.max(seq);
            }
        }
        let next = base.checked_add(1).context("durable event sequence overflow")?;
        cache.insert(aggregate_id.to_string(), next);
        Ok(next)
    }

    /// Persist an event row with a preallocated durable aggregate sequence
    /// (the live `EventBus` envelope already carries it, so the log and SSE
    /// frames share one sequence). Keeps `event_sequences` at least `seq` at
    /// flush time.
    pub fn insert_event_with_durable_seq(
        &self,
        session_id: Option<&str>,
        ty: &str,
        data: &Value,
        aggregate_id: &str,
        aggregate_seq: i64,
    ) -> anyhow::Result<i64> {
        let created = data
            .pointer("/time/created")
            .and_then(|v| v.as_i64())
            .or_else(|| data.get("time_created").and_then(|v| v.as_i64()))
            .unwrap_or_else(now_ms);
        let data_json = data.to_string();
        self.insert_event_json_with_durable_seq(session_id, ty, data_json, created, aggregate_id, aggregate_seq)
    }

    /// Preallocated-sequence variant of [`Self::insert_event_with_durable_seq`]
    /// for callers whose sequence came from [`Self::next_durable_seq`].
    pub fn insert_event_with_durable_seq_preallocated(
        &self,
        session_id: Option<&str>,
        ty: &str,
        data: &Value,
        aggregate_id: &str,
        aggregate_seq: i64,
    ) -> anyhow::Result<i64> {
        let created = data
            .pointer("/time/created")
            .and_then(|v| v.as_i64())
            .or_else(|| data.get("time_created").and_then(|v| v.as_i64()))
            .unwrap_or_else(now_ms);
        let data_json = data.to_string();
        self.insert_event_json_with_durable_seq_preallocated(session_id, ty, data_json, created, aggregate_id, aggregate_seq)
    }

    /// Persist an already-serialized event data object with a preallocated
    /// durable aggregate sequence. Lets borrowed-field event serializers write
    /// the buffered log row without materializing a throwaway Value tree.
    pub fn insert_event_json_with_durable_seq(
        &self,
        session_id: Option<&str>,
        ty: &str,
        data_json: String,
        created: i64,
        aggregate_id: &str,
        aggregate_seq: i64,
    ) -> anyhow::Result<i64> {
        {
            let mut cache = self.durable_seq_cache.lock().unwrap_or_else(|err| err.into_inner());
            if let Some(slot) = cache.get_mut(aggregate_id) {
                *slot = (*slot).max(aggregate_seq);
            } else {
                cache.insert(aggregate_id.to_owned(), aggregate_seq);
            }
        }
        self.insert_event_json_with_durable_seq_preallocated(session_id, ty, data_json, created, aggregate_id, aggregate_seq)
    }

    /// Same as [`Self::insert_event_json_with_durable_seq`] when the caller
    /// allocated `aggregate_seq` through [`Self::next_durable_seq`] (which
    /// already updated the sequence cache), avoiding a second cache lock.
    pub fn insert_event_json_with_durable_seq_preallocated(
        &self,
        session_id: Option<&str>,
        ty: &str,
        data_json: String,
        created: i64,
        aggregate_id: &str,
        aggregate_seq: i64,
    ) -> anyhow::Result<i64> {
        let (seq, should_flush) = {
            let mut buffer = self.event_buffer.lock().unwrap_or_else(|err| err.into_inner());
            let seq = self.allocate_event_seq(&mut buffer)?;
            buffer.rows.push(PendingEventRow {
                seq,
                session_id: session_id.map(str::to_owned),
                ty: ty.to_owned(),
                data_json,
                created,
                aggregate_id: Some(aggregate_id.to_owned()),
                aggregate_seq: Some(aggregate_seq),
            });
            (seq, buffer.rows.len() >= 64)
        };
        if should_flush {
            self.flush_events()?;
        }
        Ok(seq)
    }

    /// Event rows for `/api/experimental/session/{id}/log`: same shape as
    /// [`Db::list_events`] plus `logSeq`, the event's durable aggregate seq
    /// when present (fallback: global seq for legacy/non-durable rows).
    pub fn list_events_log(&self, since_seq: i64, limit: usize) -> anyhow::Result<Vec<Value>> {
        self.flush_events()?;
        let limit = i64::try_from(limit).unwrap_or(i64::MAX);
        let raw = {
            let c = self.conn.lock().unwrap();
            let mut stmt = c.prepare_cached(
                "SELECT seq, session_id, type, data_json, time_created, aggregate_seq FROM events \
             WHERE seq > ?1 ORDER BY seq ASC LIMIT ?2",
            )?;
            let rows = stmt.query_map(rusqlite::params![since_seq, limit], |r| {
                Ok((
                    r.get::<_, i64>(0)?,
                    r.get::<_, Option<String>>(1)?,
                    r.get::<_, Option<String>>(2)?,
                    r.get::<_, Option<String>>(3)?,
                    r.get::<_, Option<i64>>(4)?.unwrap_or(0),
                    r.get::<_, Option<i64>>(5)?,
                ))
            })?;
            rows.collect::<rusqlite::Result<Vec<_>>>()?
        };
        Ok(raw
            .into_iter()
            .map(|(seq, session_id, ty, data_json, created, aggregate_seq)| {
                let data: Value = data_json
                    .and_then(|s| serde_json::from_str::<Value>(&s).ok())
                    .unwrap_or(Value::Null);
                serde_json::json!({
                "seq": seq, "logSeq": aggregate_seq.unwrap_or(seq),
                "sessionID": session_id, "type": ty, "data": data,
                "time": {"created": created}
                })
            })
            .collect())
    }

    /// Session-filtered variant of [`Db::list_events_log`] used by the
    /// `/log` route so polling one session never scans/decodes other sessions'
    /// events. Same row shape and ordering, with `seq > since_seq`.
    pub fn list_events_log_for_session(&self, session_id: &str, since_seq: i64, limit: usize) -> anyhow::Result<Vec<Value>> {
        self.flush_events()?;
        let limit = i64::try_from(limit).unwrap_or(i64::MAX);
        let raw = {
            let c = self.conn.lock().unwrap();
            let mut stmt = c.prepare_cached(
                "SELECT seq, session_id, type, data_json, time_created, aggregate_seq FROM events \
                 WHERE session_id = ?1 AND seq > ?2 ORDER BY seq ASC LIMIT ?3",
            )?;
            let rows = stmt.query_map(rusqlite::params![session_id, since_seq, limit], |r| {
                Ok((
                    r.get::<_, i64>(0)?,
                    r.get::<_, Option<String>>(1)?,
                    r.get::<_, Option<String>>(2)?,
                    r.get::<_, Option<String>>(3)?,
                    r.get::<_, Option<i64>>(4)?.unwrap_or(0),
                    r.get::<_, Option<i64>>(5)?,
                ))
            })?;
            rows.collect::<rusqlite::Result<Vec<_>>>()?
        };
        Ok(raw
            .into_iter()
            .map(|(seq, session_id, ty, data_json, created, aggregate_seq)| {
                let data: Value = data_json
                    .and_then(|s| serde_json::from_str::<Value>(&s).ok())
                    .unwrap_or(Value::Null);
                serde_json::json!({
                    "seq": seq, "logSeq": aggregate_seq.unwrap_or(seq),
                    "sessionID": session_id, "type": ty, "data": data,
                    "time": {"created": created}
                })
            })
            .collect())
    }

    /// Events with `seq > since_seq`, ASC by `seq`, at most `limit` of them.
    /// Shape: `{"seq", "sessionID", "type", "data", "time": {"created"}}`.
    pub fn list_events(&self, since_seq: i64, limit: usize) -> anyhow::Result<Vec<Value>> {
        self.flush_events()?;
        let limit = i64::try_from(limit).unwrap_or(i64::MAX);
        let raw = {
            let c = self.conn.lock().unwrap();
            let mut stmt = c.prepare_cached(
                "SELECT seq, session_id, type, data_json, time_created FROM events \
             WHERE seq > ?1 ORDER BY seq ASC LIMIT ?2",
            )?;
            let rows = stmt.query_map(rusqlite::params![since_seq, limit], |r| {
                Ok((
                    r.get::<_, i64>(0)?,
                    r.get::<_, Option<String>>(1)?,
                    r.get::<_, Option<String>>(2)?,
                    r.get::<_, Option<String>>(3)?,
                    r.get::<_, Option<i64>>(4)?.unwrap_or(0),
                ))
            })?;
            rows.collect::<rusqlite::Result<Vec<_>>>()?
        };
        Ok(raw
            .into_iter()
            .map(|(seq, session_id, ty, data_json, created)| {
                let data: Value = data_json
                    .and_then(|s| serde_json::from_str::<Value>(&s).ok())
                    .unwrap_or(Value::Null);
                serde_json::json!({
                "seq": seq, "sessionID": session_id, "type": ty, "data": data,
                "time": {"created": created}
                })
            })
            .collect())
    }

    /// Events for `session_id` only (SQL `WHERE session_id = ?1`), ASC by
    /// `seq`, at most `limit` of them. Same event shape as
    /// [`Db::list_events`]; `limit = 0` or an unknown session yields an
    /// empty vec.
    pub fn list_events_for_session(&self, session_id: &str, limit: usize) -> anyhow::Result<Vec<Value>> {
        self.flush_events()?;
        let limit = i64::try_from(limit).unwrap_or(i64::MAX);
        let raw = {
            let c = self.conn.lock().unwrap();
            let mut stmt = c.prepare_cached(
                "SELECT seq, session_id, type, data_json, time_created FROM events \
             WHERE session_id = ?1 ORDER BY seq ASC LIMIT ?2",
            )?;
            let rows = stmt.query_map(rusqlite::params![session_id, limit], |r| {
                Ok((
                    r.get::<_, i64>(0)?,
                    r.get::<_, Option<String>>(1)?,
                    r.get::<_, Option<String>>(2)?,
                    r.get::<_, Option<String>>(3)?,
                    r.get::<_, Option<i64>>(4)?.unwrap_or(0),
                ))
            })?;
            rows.collect::<rusqlite::Result<Vec<_>>>()?
        };
        Ok(raw
            .into_iter()
            .map(|(seq, session_id, ty, data_json, created)| {
                let data: Value = data_json
                    .and_then(|s| serde_json::from_str::<Value>(&s).ok())
                    .unwrap_or(Value::Null);
                serde_json::json!({
                "seq": seq, "sessionID": session_id, "type": ty, "data": data,
                "time": {"created": created}
                })
            })
            .collect())
    }

    /// Aggregate stats for one session from its durable messages
    /// ([`Db::list_messages_durable`]). Computed in Rust, not SQL: `type`,
    /// `role`, `tokens` and `cost` live inside `messages.data_json`, not
    /// columns, so SQL cannot aggregate them.
    ///
    /// Shape: `{sessionID, totalMessages, byType, byRole,
    /// tokens: {input, output, reasoning}, cost, firstAt, lastAt}`.
    /// - `byType` counts by `type` (falling back to `role`, then
    ///   `"unknown"`); `byRole` mirrors that with `role` first.
    /// - `tokens` sums `tokens.input`/`output`/`reasoning` over assistant
    ///   messages only (effective type `assistant`); absent, negative or
    ///   non-numeric counts contribute 0.
    /// - `cost` sums top-level numeric `cost` over all messages.
    /// - `firstAt`/`lastAt` are the min/max numeric `time.created`, or
    ///   `null` when no message carries one. An empty or unknown session
    ///   yields the same zeroed shape (not an error).
    pub fn session_stats(&self, session_id: &str) -> anyhow::Result<Value> {
        let messages = self.list_messages_durable(session_id)?;
        let counter = |msg: &Value, primary: &str, fallback: &str| -> String {
            msg.get(primary)
                .and_then(|v| v.as_str())
                .filter(|s| !s.is_empty())
                .or_else(|| msg.get(fallback).and_then(|v| v.as_str()).filter(|s| !s.is_empty()))
                .unwrap_or("unknown")
                .to_string()
        };
        let token_count = |msg: &Value, key: &str| -> u64 {
            msg.get("tokens")
                .and_then(|t| t.get(key))
                .and_then(|v| {
                    v.as_u64()
                        .or_else(|| v.as_i64().filter(|n| *n >= 0).map(|n| n as u64))
                        .or_else(|| v.as_f64().filter(|n| n.is_finite() && *n >= 0.0).map(|n| n as u64))
                })
                .unwrap_or(0)
        };
        let mut by_type: std::collections::BTreeMap<String, i64> = std::collections::BTreeMap::new();
        let mut by_role: std::collections::BTreeMap<String, i64> = std::collections::BTreeMap::new();
        let (mut input, mut output, mut reasoning) = (0u64, 0u64, 0u64);
        let mut cost = 0.0f64;
        let mut first_at: Option<i64> = None;
        let mut last_at: Option<i64> = None;
        for msg in &messages {
            let ty = counter(msg, "type", "role");
            let role = counter(msg, "role", "type");
            *by_type.entry(ty.clone()).or_insert(0) += 1;
            *by_role.entry(role).or_insert(0) += 1;
            if ty == "assistant" {
                input = input.saturating_add(token_count(msg, "input"));
                output = output.saturating_add(token_count(msg, "output"));
                reasoning = reasoning.saturating_add(token_count(msg, "reasoning"));
            }
            if let Some(c) = msg.get("cost").and_then(|v| v.as_f64()).filter(|c| c.is_finite()) {
                cost += c;
            }
            if let Some(created) = msg
                .pointer("/time/created")
                .and_then(|v| v.as_i64().or_else(|| v.as_f64().filter(|n| n.is_finite()).map(|n| n as i64)))
            {
                first_at = Some(first_at.map_or(created, |f| f.min(created)));
                last_at = Some(last_at.map_or(created, |l| l.max(created)));
            }
        }
        let by_type: serde_json::Map<String, Value> = by_type.into_iter().map(|(k, v)| (k, Value::from(v))).collect();
        let by_role: serde_json::Map<String, Value> = by_role.into_iter().map(|(k, v)| (k, Value::from(v))).collect();
        Ok(serde_json::json!({
            "sessionID": session_id,
            "totalMessages": messages.len(),
            "byType": by_type,
            "byRole": by_role,
            "tokens": {"input": input, "output": output, "reasoning": reasoning},
            "cost": cost,
            "firstAt": first_at.map(|v| Value::from(v)).unwrap_or(Value::Null),
            "lastAt": last_at.map(|v| Value::from(v)).unwrap_or(Value::Null),
        }))
    }

    /// Store `data` under `hash` (typically `sha256_hex` of the bytes),
    /// replacing any existing row with the same hash.
    pub fn put_blob(&self, hash: &str, data: &[u8], mime: &str) -> anyhow::Result<()> {
        let c = self.conn.lock().unwrap();
        c.prepare_cached("INSERT OR REPLACE INTO blobs(hash, mime, data, created) VALUES(?1, ?2, ?3, ?4)")?
            .execute(rusqlite::params![hash, mime, data, now_ms()])?;
        Ok(())
    }

    /// Insert content-addressed blobs (keeping any existing row untouched) and
    /// their `(session, message)` refs in one transaction. Used when
    /// externalizing a message's inline tool media: avoids one WAL commit per
    /// image while preserving INSERT OR IGNORE semantics vs. the old
    /// get_blob/put_blob/add_ref sequence.
    pub fn put_blobs_and_refs(&self, session_id: &str, message_id: &str, entries: &[(&str, &[u8], &str)]) -> anyhow::Result<()> {
        let mut c = self.conn.lock().unwrap();
        let tx = c.transaction_with_behavior(TransactionBehavior::Immediate)?;
        {
            let mut blob_stmt = tx.prepare_cached("INSERT OR IGNORE INTO blobs(hash, mime, data, created) VALUES(?1, ?2, ?3, ?4)")?;
            let mut ref_stmt = tx.prepare_cached("INSERT OR IGNORE INTO blob_refs(blob_id, session_id, message_id) VALUES(?1, ?2, ?3)")?;
            let created = now_ms();
            for (hash, bytes, mime) in entries {
                blob_stmt.execute(rusqlite::params![*hash, *mime, *bytes, created])?;
                ref_stmt.execute(rusqlite::params![*hash, session_id, message_id])?;
            }
        }
        tx.commit()?;
        Ok(())
    }

    /// Actual byte length stored under `hash`, or `None` when absent.
    pub fn get_blob_len(&self, hash: &str) -> anyhow::Result<Option<u64>> {
        let c = self.conn.lock().unwrap();
        let row: Option<Option<i64>> = c
            .query_row("SELECT length(data) FROM blobs WHERE hash = ?1", [hash], |r| r.get(0))
            .optional()?;
        Ok(row.flatten().and_then(|len| u64::try_from(len).ok()))
    }

    /// Lightweight metadata for the blob under `hash`: `(byte_length, mime)`,
    /// or `None` when no row exists. Reads only `length(data)` and `mime`, so
    /// cache validation and ref hydration can avoid materializing the full
    /// BLOB (the mime column itself is nullable, matching [`Db::get_blob`]'s
    /// empty-string default at the call site).
    pub fn get_blob_len_and_mime(&self, hash: &str) -> anyhow::Result<Option<(i64, Option<String>)>> {
        let c = self.conn.lock().unwrap();
        let row = c
            .query_row("SELECT length(data), mime FROM blobs WHERE hash = ?1", [hash], |r| {
                Ok((r.get::<_, i64>(0)?, r.get::<_, Option<String>>(1)?))
            })
            .optional()?;
        Ok(row)
    }

    /// Read only a byte range from the content-addressed bytes under `hash`
    /// (offset 0-based, length in bytes). SQLite's `substr` slices the blob
    /// without materializing the whole row in Rust.
    pub fn get_blob_range(&self, hash: &str, offset: u64, length: u64) -> anyhow::Result<Option<Vec<u8>>> {
        let c = self.conn.lock().unwrap();
        let offset = i64::try_from(offset)
            .ok()
            .and_then(|value| value.checked_add(1))
            .unwrap_or(i64::MAX);
        let length = i64::try_from(length).unwrap_or(i64::MAX);
        let row: Option<Option<Vec<u8>>> = c
            .query_row(
                "SELECT substr(data, ?2, ?3) FROM blobs WHERE hash = ?1",
                rusqlite::params![hash, offset, length],
                |r| r.get(0),
            )
            .optional()?;
        Ok(row.flatten())
    }

    /// `(data, mime)` stored under `hash`, or `None` if absent. A stored
    /// empty blob returns `Some((vec![], mime))`, distinct from absent.
    pub fn get_blob(&self, hash: &str) -> anyhow::Result<Option<(Vec<u8>, String)>> {
        let c = self.conn.lock().unwrap();
        let row = c
            .query_row("SELECT data, mime FROM blobs WHERE hash = ?1", [hash], |r| {
                Ok((
                    r.get::<_, Option<Vec<u8>>>(0)?.unwrap_or_default(),
                    r.get::<_, Option<String>>(1)?.unwrap_or_default(),
                ))
            })
            .optional()?;
        Ok(row)
    }

    /// Delete the blob under `hash`; `Ok(true)` iff a row was removed.
    pub fn delete_blob(&self, hash: &str) -> anyhow::Result<bool> {
        let c = self.conn.lock().unwrap();
        let n = c.execute("DELETE FROM blobs WHERE hash = ?1", [hash])?;
        Ok(n > 0)
    }

    /// All stored blob hashes, oldest first (`created ASC, hash ASC`).
    pub fn list_blob_hashes(&self) -> anyhow::Result<Vec<String>> {
        let c = self.conn.lock().unwrap();
        let mut stmt = c.prepare("SELECT hash FROM blobs ORDER BY created ASC, hash ASC")?;
        let rows = stmt.query_map([], |r| r.get::<_, String>(0))?;
        Ok(rows.collect::<rusqlite::Result<Vec<_>>>()?)
    }

    /// Insert (or replace) a blob catalog row: `id` is the `blob_…` catalog
    /// id, `hash` the content hash of the bytes (see `put_blob`), `size` the
    /// byte length. `metadata` (when `Some` and non-null) is stored verbatim
    /// as JSON; `None`/null stores no metadata. `created` is stamped now.
    pub fn put_catalog(&self, id: &str, hash: &str, mime: &str, size: i64, metadata: Option<&Value>) -> anyhow::Result<()> {
        let metadata_json = metadata.filter(|v| !v.is_null()).map(|v| v.to_string());
        let c = self.conn.lock().unwrap();
        c.execute(
            "INSERT OR REPLACE INTO blob_catalog(id, hash, mime, size, created, metadata_json) \
             VALUES(?1, ?2, ?3, ?4, ?5, ?6)",
            rusqlite::params![id, hash, mime, size, now_ms(), metadata_json],
        )?;
        Ok(())
    }

    /// Extended insert (or replace): like [`Db::put_catalog`] plus the wire
    /// fields that must survive restart — `name`, `session_id` (wire
    /// `sessionID`, a label only), and `blob_type` (wire `type`; `None`/empty
    /// derives it from the `mime` prefix and stores the derived value).
    /// `metadata` (when `Some` and non-null) is stored verbatim as JSON;
    /// `None`/null stores no metadata. `created` and `updated` are both
    /// stamped with the same `now_ms()`; read them back via
    /// [`Db::get_catalog_wire`] so handler responses match the stored row.
    pub fn put_catalog2(
        &self,
        id: &str,
        hash: &str,
        mime: &str,
        size: i64,
        name: Option<&str>,
        session_id: Option<&str>,
        blob_type: Option<&str>,
        metadata: Option<&Value>,
    ) -> anyhow::Result<()> {
        let metadata_json = metadata.filter(|v| !v.is_null()).map(|v| v.to_string());
        let stored_type = blob_type
            .filter(|t| !t.is_empty())
            .map(str::to_owned)
            .unwrap_or_else(|| blob_type_for_mime(mime).to_string());
        let now = now_ms();
        let c = self.conn.lock().unwrap();
        c.execute(
            "INSERT OR REPLACE INTO blob_catalog(id, hash, mime, size, created, metadata_json, name, session_id, type, updated) \
             VALUES(?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10)",
            rusqlite::params![id, hash, mime, size, now, metadata_json, name, session_id, stored_type, now],
        )?;
        Ok(())
    }

    /// Create a blob catalog row and its shared content-addressed bytes in
    /// one transaction. The `blobs` insert is do-nothing-on-conflict so a
    /// second catalog entry sharing the same bytes keeps the first row's
    /// mime/created (upstream media `save()` semantics); the catalog row
    /// carries its own mime/type/name/session/metadata.
    pub fn put_catalog2_with_blob(
        &self,
        id: &str,
        hash: &str,
        data: &[u8],
        mime: &str,
        name: Option<&str>,
        session_id: Option<&str>,
        blob_type: Option<&str>,
        metadata: Option<&Value>,
    ) -> anyhow::Result<()> {
        let metadata_json = metadata.filter(|v| !v.is_null()).map(|v| v.to_string());
        let stored_type = blob_type
            .filter(|t| !t.is_empty())
            .map(str::to_owned)
            .unwrap_or_else(|| blob_type_for_mime(mime).to_string());
        let now = now_ms();
        let mut conn = self.conn.lock().unwrap();
        let tx = conn.transaction()?;
        tx.execute(
            "INSERT INTO blobs(hash, mime, data, created) VALUES(?1, ?2, ?3, ?4) \
             ON CONFLICT(hash) DO NOTHING",
            rusqlite::params![hash, mime, data, now],
        )?;
        tx.execute(
            "INSERT OR REPLACE INTO blob_catalog(id, hash, mime, size, created, metadata_json, name, session_id, type, updated) \
             VALUES(?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10)",
            rusqlite::params![
                id,
                hash,
                mime,
                data.len() as i64,
                now,
                metadata_json,
                name,
                session_id,
                stored_type,
                now
            ],
        )?;
        tx.commit()?;
        Ok(())
    }

    /// Create a blob catalog row and its shared content-addressed bytes in
    /// one transaction, streaming the bytes from `file_path` into SQLite via
    /// incremental blob I/O instead of requiring the whole body in memory.
    /// Same transaction/do-nothing-on-conflict semantics as
    /// [`Db::put_catalog2_with_blob`]: a hash that already exists keeps its
    /// first mime/created bytes, while the catalog row carries its own wire
    /// fields. Any file read / SQL failure rolls the transaction back.
    pub fn put_catalog2_with_blob_file(
        &self,
        id: &str,
        hash: &str,
        file_path: &Path,
        size: i64,
        mime: &str,
        name: Option<&str>,
        session_id: Option<&str>,
        blob_type: Option<&str>,
        metadata: Option<&Value>,
    ) -> anyhow::Result<()> {
        anyhow::ensure!(size >= 0, "blob size must be non-negative");
        let mut source = std::fs::File::open(file_path).with_context(|| format!("open blob upload temp {}", file_path.display()))?;
        let actual_len = source
            .metadata()
            .with_context(|| format!("stat blob upload temp {}", file_path.display()))?
            .len();
        anyhow::ensure!(
            actual_len == size as u64,
            "blob upload temp size mismatch: expected {size} bytes, got {actual_len}"
        );
        let metadata_json = metadata.filter(|v| !v.is_null()).map(|v| v.to_string());
        let stored_type = blob_type
            .filter(|t| !t.is_empty())
            .map(str::to_owned)
            .unwrap_or_else(|| blob_type_for_mime(mime).to_string());
        let now = now_ms();
        let mut conn = self.conn.lock().unwrap();
        let tx = conn.transaction()?;
        let existing: Option<i64> = tx
            .query_row("SELECT rowid FROM blobs WHERE hash = ?1", [hash], |row| row.get(0))
            .optional()?;
        if existing.is_none() {
            tx.execute(
                "INSERT INTO blobs(hash, mime, data, created) VALUES(?1, ?2, ZEROBLOB(?3), ?4)",
                rusqlite::params![hash, mime, size, now],
            )?;
            if size > 0 {
                let row_id = tx.last_insert_rowid();
                let mut blob = tx.blob_open(rusqlite::MAIN_DB, "blobs", "data", row_id, false)?;
                let mut buffer = vec![0u8; 64 * 1024];
                let mut offset = 0usize;
                loop {
                    use std::io::Read as _;
                    let read = source.read(&mut buffer)?;
                    if read == 0 {
                        break;
                    }
                    blob.write_at(&buffer[..read], offset)?;
                    offset += read;
                }
                anyhow::ensure!(offset as i64 == size, "blob upload temp ended at {offset} bytes, expected {size}");
                blob.close()?;
            }
        }
        tx.execute(
            "INSERT OR REPLACE INTO blob_catalog(id, hash, mime, size, created, metadata_json, name, session_id, type, updated) \
             VALUES(?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10)",
            rusqlite::params![id, hash, mime, size, now, metadata_json, name, session_id, stored_type, now],
        )?;
        tx.commit()?;
        Ok(())
    }

    /// Catalog row `id` plus its stored bytes, both read under one lock.
    /// Returns `None` when the catalog row is absent or its content-addressed
    /// byte row is missing (handlers map both to not-found, matching
    /// upstream's missing-file check).
    pub fn get_catalog_content_wire(&self, id: &str) -> anyhow::Result<Option<(Value, Vec<u8>)>> {
        let c = self.conn.lock().unwrap();
        let sql = format!("SELECT {BLOB_CATALOG_WIRE_COLUMNS} FROM blob_catalog WHERE id = ?1");
        let wire = {
            let mut stmt = c.prepare(&sql)?;
            let mut rows = stmt.query_map([id], blob_catalog_wire_from_row)?;
            match rows.next().transpose()? {
                Some(row) => row,
                None => return Ok(None),
            }
        };
        let Some(hash) = wire.get("hash").and_then(Value::as_str).filter(|hash| !hash.is_empty()) else {
            return Ok(None);
        };
        let data: Option<Option<Vec<u8>>> = c
            .query_row("SELECT data FROM blobs WHERE hash = ?1", [hash], |r| r.get(0))
            .optional()?;
        Ok(data.flatten().map(|bytes| (wire, bytes)))
    }

    /// Catalog row `id` as `{id, hash, mime, size, time:{created}}`, with
    /// `metadata` present only when stored; `None` if absent.
    pub fn get_catalog(&self, id: &str) -> anyhow::Result<Option<Value>> {
        let c = self.conn.lock().unwrap();
        let sql = format!("SELECT {BLOB_CATALOG_COLUMNS} FROM blob_catalog WHERE id = ?1");
        let mut stmt = c.prepare(&sql)?;
        let mut rows = stmt.query_map([id], blob_catalog_from_row)?;
        Ok(rows.next().transpose()?)
    }

    /// All catalog rows (same shape as `get_catalog`), oldest first
    /// (`created ASC`, insertion order within the same millisecond).
    pub fn list_catalog(&self) -> anyhow::Result<Vec<Value>> {
        let c = self.conn.lock().unwrap();
        let sql = format!("SELECT {BLOB_CATALOG_COLUMNS} FROM blob_catalog ORDER BY created ASC, rowid ASC");
        let mut stmt = c.prepare(&sql)?;
        let rows = stmt.query_map([], blob_catalog_from_row)?;
        Ok(rows.collect::<rusqlite::Result<Vec<_>>>()?)
    }

    /// Full `Blob.Info` wire row for catalog `id` (see
    /// `blob_catalog_wire_from_row` for the exact key/omission rules);
    /// `None` if absent. This is the restart-durable replacement for the
    /// in-memory blob list: handlers serving get/list/content after a
    /// restart read through here instead of RAM-only entries.
    pub fn get_catalog_wire(&self, id: &str) -> anyhow::Result<Option<Value>> {
        let c = self.conn.lock().unwrap();
        let sql = format!("SELECT {BLOB_CATALOG_WIRE_COLUMNS} FROM blob_catalog WHERE id = ?1");
        let mut stmt = c.prepare(&sql)?;
        let mut rows = stmt.query_map([id], blob_catalog_wire_from_row)?;
        Ok(rows.next().transpose()?)
    }

    /// All catalog rows in wire shape (same as `get_catalog_wire`), oldest
    /// first (`created ASC`, insertion order within the same millisecond) —
    /// same order as `list_catalog`; newest-first presentation is the
    /// caller's job.
    pub fn list_catalog_wire(&self) -> anyhow::Result<Vec<Value>> {
        let c = self.conn.lock().unwrap();
        let sql = format!("SELECT {BLOB_CATALOG_WIRE_COLUMNS} FROM blob_catalog ORDER BY created ASC, rowid ASC");
        let mut stmt = c.prepare(&sql)?;
        let rows = stmt.query_map([], blob_catalog_wire_from_row)?;
        Ok(rows.collect::<rusqlite::Result<Vec<_>>>()?)
    }

    /// One page of catalog rows in wire shape, newest first
    /// (`created DESC, id ASC` tiebreak), optionally filtered by
    /// `session_id` and a literal case-sensitive `mime` prefix. A cursor
    /// `anchor` overrides the passed filters (it carries them) and selects
    /// rows either older (`direction = "next"`) or newer
    /// (`direction = "previous"`) than the anchor; previous pages are
    /// reversed back into newest-first order. Matching upstream
    /// `BlobStore.list`, `created` is compared as an integer and the mime
    /// prefix uses `substr` so `%`/`*` are literal characters, not wildcards.
    pub fn list_catalog_wire_page(
        &self,
        session_id: Option<&str>,
        mime: Option<&str>,
        limit: usize,
        anchor: Option<&BlobListAnchor>,
    ) -> anyhow::Result<Vec<Value>> {
        let (session_id, mime) = match anchor {
            Some(anchor) => (anchor.session_id.as_deref(), anchor.mime.as_deref()),
            None => (session_id, mime),
        };
        let previous = anchor.is_some_and(|anchor| anchor.previous);
        let mut clauses: Vec<&str> = Vec::new();
        let mut params: Vec<rusqlite::types::Value> = Vec::new();
        if let Some(session_id) = session_id {
            clauses.push("session_id = ?");
            params.push(rusqlite::types::Value::Text(session_id.to_owned()));
        }
        if let Some(mime) = mime {
            clauses.push("substr(mime, 1, length(?)) = ?");
            params.push(rusqlite::types::Value::Text(mime.to_owned()));
            params.push(rusqlite::types::Value::Text(mime.to_owned()));
        }
        if let Some(anchor) = anchor {
            if previous {
                clauses.push("(created > ? OR (created = ? AND id < ?))");
            } else {
                clauses.push("(created < ? OR (created = ? AND id > ?))");
            }
            params.push(rusqlite::types::Value::Integer(anchor.time));
            params.push(rusqlite::types::Value::Integer(anchor.time));
            params.push(rusqlite::types::Value::Text(anchor.id.clone()));
        }
        let where_clause = if clauses.is_empty() {
            String::new()
        } else {
            format!("WHERE {}", clauses.join(" AND "))
        };
        let order = if previous { "created ASC, id DESC" } else { "created DESC, id ASC" };
        let bounded_limit = limit.clamp(1, i64::MAX as usize) as i64;
        let sql = format!("SELECT {BLOB_CATALOG_WIRE_COLUMNS} FROM blob_catalog {where_clause} ORDER BY {order} LIMIT ?");
        params.push(rusqlite::types::Value::Integer(bounded_limit));
        let c = self.conn.lock().unwrap();
        let mut stmt = c.prepare(&sql)?;
        let mut rows = stmt
            .query_map(rusqlite::params_from_iter(params.iter()), blob_catalog_wire_from_row)?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        drop(stmt);
        if previous {
            rows.reverse();
        }
        Ok(rows)
    }

    /// Replace catalog `metadata`: `Some(value)` stores it (`Some(null)`
    /// clears), `None` clears. Other fields (incl. `created`) are untouched.
    /// Returns `Ok(true)` iff the row exists. The metadata size cap is the
    /// caller's job (handler maps oversize to 400 before lookup).
    pub fn patch_catalog(&self, id: &str, metadata: Option<&Value>) -> anyhow::Result<bool> {
        let metadata_json = metadata.filter(|v| !v.is_null()).map(|v| v.to_string());
        let c = self.conn.lock().unwrap();
        let n = c.execute(
            "UPDATE blob_catalog SET metadata_json = ?1 WHERE id = ?2",
            rusqlite::params![metadata_json, id],
        )?;
        Ok(n > 0)
    }

    /// Tri-state PATCH of `name`/`metadata` plus `time.updated = now`
    /// (`now` is a caller-supplied ms timestamp, e.g. `now_ms()`):
    /// outer `None` leaves the field untouched, `Some(None)` clears it
    /// (metadata: `Some(Some(Value::Null))` also clears), `Some(Some(v))`
    /// stores `v`. When at least one field is patched, `updated` is bumped
    /// to `now` (`created` and all other fields untouched); when both are
    /// outer `None` the row is left completely unchanged (upstream
    /// empty-patch semantics) but existence is still reported. Returns
    /// `Ok(true)` iff the row exists. The metadata size cap is the caller's
    /// job (handler maps oversize to 400 before lookup, as in
    /// `patch_catalog`).
    pub fn patch_catalog_full(
        &self,
        id: &str,
        name: Option<Option<&str>>,
        metadata: Option<Option<&Value>>,
        now: i64,
    ) -> anyhow::Result<bool> {
        let mut conn = self.conn.lock().unwrap();
        let tx = conn.transaction()?;
        let exists: Option<String> = tx
            .query_row("SELECT id FROM blob_catalog WHERE id = ?1", [id], |r| r.get(0))
            .optional()?;
        if exists.is_none() {
            return Ok(false);
        }
        if name.is_none() && metadata.is_none() {
            return Ok(true);
        }
        if let Some(name_patch) = name {
            let stored_name = name_patch.map(str::to_owned);
            tx.execute(
                "UPDATE blob_catalog SET name = ?1 WHERE id = ?2",
                rusqlite::params![stored_name, id],
            )?;
        }
        if let Some(metadata_patch) = metadata {
            let metadata_json = metadata_patch.filter(|v| !v.is_null()).map(|v| v.to_string());
            tx.execute(
                "UPDATE blob_catalog SET metadata_json = ?1 WHERE id = ?2",
                rusqlite::params![metadata_json, id],
            )?;
        }
        tx.execute("UPDATE blob_catalog SET updated = ?1 WHERE id = ?2", rusqlite::params![now, id])?;
        tx.commit()?;
        Ok(true)
    }

    /// Delete catalog row `id` and its refs (`blob_refs.blob_id = id`), in one
    /// transaction. When no reference to its bytes remains after the deletion
    /// (no other catalog row with the same `hash`, and no refs keyed by that
    /// `hash` or by a surviving catalog id sharing it), the shared `blobs`
    /// row is dropped in the same transaction. Returns `Some(hash)` iff the
    /// row existed and its bytes were unreferenced/dropped; `None` for a
    /// missing id or when bytes are retained. Missing id -> `None`.
    /// Delete catalog row `id` only when no session references it, in one
    /// transaction (upstream `BlobStore.remove`: reference check before delete;
    /// `BlobRefTable.blob_id = id`). Rust also keys media refs by bare content
    /// hash, so a hash-keyed reference to the same bytes blocks deletion too.
    pub fn delete_catalog_if_unreferenced(&self, id: &str) -> anyhow::Result<DeleteCatalogOutcome> {
        let mut conn = self.conn.lock().unwrap();
        let tx = conn.transaction()?;
        let hash: Option<String> = tx
            .query_row("SELECT hash FROM blob_catalog WHERE id = ?1", [id], |row| row.get(0))
            .optional()?;
        let Some(hash) = hash else {
            return Ok(DeleteCatalogOutcome::NotFound);
        };
        let referenced: Option<i64> = tx
            .query_row(
                "SELECT 1 FROM blob_refs WHERE blob_id = ?1 OR blob_id = ?2 LIMIT 1",
                rusqlite::params![id, hash],
                |row| row.get(0),
            )
            .optional()?;
        if referenced.is_some() {
            return Ok(DeleteCatalogOutcome::InUse);
        }
        tx.execute("DELETE FROM blob_catalog WHERE id = ?1", [id])?;
        let remaining_catalog: i64 = tx.query_row("SELECT COUNT(*) FROM blob_catalog WHERE hash = ?1", [&hash], |row| row.get(0))?;
        let remaining_refs: i64 = tx.query_row(
            "SELECT COUNT(*) FROM blob_refs \
             WHERE blob_id = ?1 OR blob_id IN (SELECT id FROM blob_catalog WHERE hash = ?1)",
            [&hash],
            |row| row.get(0),
        )?;
        let unreferenced = remaining_catalog == 0 && remaining_refs == 0;
        if unreferenced {
            tx.execute("DELETE FROM blobs WHERE hash = ?1", [&hash])?;
        }
        tx.commit()?;
        Ok(DeleteCatalogOutcome::Deleted(unreferenced.then_some(hash)))
    }

    pub fn delete_catalog(&self, id: &str) -> anyhow::Result<Option<String>> {
        let mut conn = self.conn.lock().unwrap();
        let tx = conn.transaction()?;
        let hash: Option<String> = tx
            .query_row("SELECT hash FROM blob_catalog WHERE id = ?1", [id], |r| r.get(0))
            .optional()?;
        let Some(hash) = hash else {
            return Ok(None);
        };
        tx.execute("DELETE FROM blob_refs WHERE blob_id = ?1", [id])?;
        tx.execute("DELETE FROM blob_catalog WHERE id = ?1", [id])?;
        let remaining_catalog: i64 = tx.query_row("SELECT COUNT(*) FROM blob_catalog WHERE hash = ?1", [&hash], |r| r.get(0))?;
        let remaining_refs: i64 = tx.query_row(
            "SELECT COUNT(*) FROM blob_refs \
             WHERE blob_id = ?1 OR blob_id IN (SELECT id FROM blob_catalog WHERE hash = ?1)",
            [&hash],
            |r| r.get(0),
        )?;
        let unreferenced = remaining_catalog == 0 && remaining_refs == 0;
        if unreferenced {
            // Drop the shared bytes row in the same transaction that removed
            // the catalog row/refs. Doing this outside the transaction races a
            // concurrent upload of the same content hash: the upload could
            // commit between the two statements and its bytes would then be
            // deleted. The return value still reports that the hash is gone
            // (or was the last reference) for callers/tests that inspect it.
            tx.execute("DELETE FROM blobs WHERE hash = ?1", [&hash])?;
        }
        tx.commit()?;
        Ok(unreferenced.then_some(hash))
    }

    /// Record that message `message_id` in session `session_id` references
    /// `blob_id` (a catalog `blob_…` id). Idempotent on the PK triple.
    pub fn add_ref(&self, blob_id: &str, session_id: &str, message_id: &str) -> anyhow::Result<()> {
        let c = self.conn.lock().unwrap();
        c.prepare_cached("INSERT OR IGNORE INTO blob_refs(blob_id, session_id, message_id) VALUES(?1, ?2, ?3)")?
            .execute(rusqlite::params![blob_id, session_id, message_id])?;
        Ok(())
    }

    /// Refs for `blob_id`, insertion order, each `{"blobID", "sessionID",
    /// "messageID"}`.
    pub fn refs_for_blob(&self, blob_id: &str) -> anyhow::Result<Vec<Value>> {
        let c = self.conn.lock().unwrap();
        let mut stmt = c.prepare("SELECT blob_id, session_id, message_id FROM blob_refs WHERE blob_id = ?1 ORDER BY rowid ASC")?;
        let rows = stmt.query_map([blob_id], |r| {
            let blob_id: Option<String> = r.get(0)?;
            let session_id: Option<String> = r.get(1)?;
            let message_id: Option<String> = r.get(2)?;
            Ok(serde_json::json!({
                "blobID": blob_id, "sessionID": session_id, "messageID": message_id
            }))
        })?;
        Ok(rows.collect::<rusqlite::Result<Vec<_>>>()?)
    }

    /// Number of refs recorded for `blob_id`.
    pub fn refcount(&self, blob_id: &str) -> anyhow::Result<i64> {
        let c = self.conn.lock().unwrap();
        let n: i64 = c.query_row("SELECT COUNT(*) FROM blob_refs WHERE blob_id = ?1", [blob_id], |r| r.get(0))?;
        Ok(n)
    }

    /// Whether content hash `hash` is referenced: any ref keyed directly by
    /// the hash (`blob_refs.blob_id = hash`, the media-path keying) OR any
    /// ref keyed by a catalog `blob_…` id whose catalog row names this hash
    /// (`add_ref` keying). This bridges the two ref keyings — media paths
    /// record hashes, blob paths record catalog ids. Never errors: lock/SQL
    /// failure (or an empty hash) reads as unreferenced.
    pub fn blob_referenced(&self, hash: &str) -> bool {
        if hash.is_empty() {
            return false;
        }
        let Ok(c) = self.conn.lock() else {
            return false;
        };
        let n: i64 = c
            .query_row(
                "SELECT COUNT(*) FROM blob_refs \
                 WHERE blob_id = ?1 OR blob_id IN (SELECT id FROM blob_catalog WHERE hash = ?1)",
                [hash],
                |r| r.get(0),
            )
            .unwrap_or(0);
        n > 0
    }

    /// All refs naming content hash `hash`, under either keying: refs keyed
    /// by the hash itself plus refs keyed by any catalog id whose row names
    /// this `hash`. Insertion order; each `{"blobID", "sessionID",
    /// "messageID"}` with `blobID` the stored key (hash or catalog id), same
    /// shape as `refs_for_blob`. Never errors: lock/SQL failure (or an empty
    /// hash) reads as no refs.
    pub fn refs_for_hash(&self, hash: &str) -> Vec<Value> {
        if hash.is_empty() {
            return Vec::new();
        }
        let Ok(c) = self.conn.lock() else {
            return Vec::new();
        };
        let mut stmt = match c.prepare(
            "SELECT blob_id, session_id, message_id FROM blob_refs \
             WHERE blob_id = ?1 OR blob_id IN (SELECT id FROM blob_catalog WHERE hash = ?1) ORDER BY rowid ASC",
        ) {
            Ok(stmt) => stmt,
            Err(_) => return Vec::new(),
        };
        let rows = match stmt.query_map([hash], |r| {
            let blob_id: Option<String> = r.get(0)?;
            let session_id: Option<String> = r.get(1)?;
            let message_id: Option<String> = r.get(2)?;
            Ok(serde_json::json!({
                "blobID": blob_id, "sessionID": session_id, "messageID": message_id
            }))
        }) {
            Ok(rows) => rows,
            Err(_) => return Vec::new(),
        };
        rows.filter_map(std::result::Result::ok).collect()
    }

    /// Release every `blob_refs` row for one message (upstream
    /// `SessionBlob.releaseMessage`, core `session/blob.ts:493-495`,
    /// called on inbox cancel from `session/inbox.ts:420`): delete the
    /// refs keyed by `(session_id, message_id)` — for a cancelled inbox
    /// item its id is the would-be message id the refs were recorded
    /// under — then delete the `blobs` rows of the released hashes that
    /// nothing names anymore. See [`Db::release_refs_for_messages`].
    pub fn release_refs_for_message(&self, session_id: &str, message_id: &str) -> anyhow::Result<()> {
        self.release_refs_for_messages(session_id, &[message_id])
    }

    /// Release the refs of `message_ids` in `session_id`, in one
    /// transaction (upstream `releaseFrom`/`releaseMessage` +
    /// `release`, core `session/blob.ts:467-499`; revert calls it from
    /// the projector at `session/projector.ts:1204`): resolve the refs'
    /// `blob_id`s to content hashes first (bare-hash keying names the
    /// hash itself; catalog-id keying resolves via `blob_catalog`),
    /// delete the refs, then delete each distinct hash's `blobs` row
    /// iff no ref under either keying and no `blob_catalog` row names
    /// it anymore. A blob shared with a surviving message/session, or
    /// still named by a catalog row, keeps its bytes — the same
    /// DB-side rule [`Db::delete_catalog`]'s caller applies in
    /// `routes_misc::blob_delete` (post-delete `blob_referenced` + no
    /// surviving catalog row). The in-memory-entry leg of that rule
    /// needs no separate check here: in-memory blob entries are only
    /// pushed after their catalog row is stored (`blob_create` /
    /// `store_video_output` in `routes_misc.rs`), so a surviving
    /// in-memory entry implies a surviving catalog row. Unknown ids
    /// are a no-op; catalog rows themselves are never deleted here.
    pub fn release_refs_for_messages(&self, session_id: &str, message_ids: &[&str]) -> anyhow::Result<()> {
        if message_ids.is_empty() {
            return Ok(());
        }
        let mut conn = self.conn.lock().unwrap();
        let tx = conn.transaction()?;
        let mut hashes: Vec<String> = Vec::new();
        for message_id in message_ids {
            let mut stmt = tx.prepare("SELECT DISTINCT blob_id FROM blob_refs WHERE session_id=?1 AND message_id=?2")?;
            let blob_ids: Vec<Option<String>> = stmt
                .query_map(rusqlite::params![session_id, message_id], |r| r.get(0))?
                .collect::<rusqlite::Result<Vec<_>>>()?;
            drop(stmt);
            for blob_id in blob_ids.into_iter().flatten() {
                let catalog_hash: Option<Option<String>> = tx
                    .query_row("SELECT hash FROM blob_catalog WHERE id=?1", [&blob_id], |r| r.get(0))
                    .optional()?;
                hashes.push(catalog_hash.flatten().unwrap_or(blob_id));
            }
        }
        hashes.sort();
        hashes.dedup();
        for message_id in message_ids {
            tx.execute(
                "DELETE FROM blob_refs WHERE session_id=?1 AND message_id=?2",
                rusqlite::params![session_id, message_id],
            )?;
        }
        for hash in &hashes {
            let remaining_refs: i64 = tx.query_row(
                "SELECT COUNT(*) FROM blob_refs \
                 WHERE blob_id = ?1 OR blob_id IN (SELECT id FROM blob_catalog WHERE hash = ?1)",
                [hash],
                |r| r.get(0),
            )?;
            let remaining_catalog: i64 = tx.query_row("SELECT COUNT(*) FROM blob_catalog WHERE hash = ?1", [hash], |r| r.get(0))?;
            if remaining_refs == 0 && remaining_catalog == 0 {
                tx.execute("DELETE FROM blobs WHERE hash=?1", [hash])?;
            }
        }
        tx.commit()?;
        Ok(())
    }

    /// Insert (or update) one automation, keyed by its `id` field, which
    /// must be a non-empty string. The stored automation object is kept
    /// verbatim as JSON (`data_json`): no fields are added, renamed or
    /// stripped — in particular `_`-prefixed internal keys (e.g.
    /// `_failures`, which `routes_misc` strips only on the wire) survive a
    /// restart. The `updated` column is storage bookkeeping stamped with
    /// `now_ms()` on every put; it is never injected into the returned
    /// automation Value. `ON CONFLICT DO UPDATE` (not `INSERT OR REPLACE`)
    /// keeps the row's `rowid`, so `list_automations` insertion order is
    /// stable across updates, matching the in-memory Vec (`AUTOMATIONS`)
    /// this table backs durably.
    /// Persist one video-generation job record (test-seam fake-provider jobs
    /// only; production OpenRouter jobs remain in-memory as before). Keyed by
    /// job id so a server restart over the same DB file can read a finished
    /// job back (upstream `video:<id>` KV record parity).
    pub fn put_video_job(&self, job: &Value) -> anyhow::Result<()> {
        let id = job
            .get("id")
            .and_then(Value::as_str)
            .filter(|v| !v.is_empty())
            .ok_or_else(|| anyhow::anyhow!("video job requires id"))?;
        let now = now_ms();
        let conn = self.conn.lock().unwrap();
        conn.execute(
            "INSERT INTO video_jobs(id, data_json, time_created, time_updated) VALUES(?1, ?2, ?3, ?4)              ON CONFLICT(id) DO UPDATE SET data_json = excluded.data_json, time_updated = excluded.time_updated",
            rusqlite::params![id, serde_json::to_string(job)?, now, now],
        )?;
        Ok(())
    }

    pub fn get_video_job(&self, id: &str) -> anyhow::Result<Option<Value>> {
        let conn = self.conn.lock().unwrap();
        let text: Option<String> = conn
            .query_row("SELECT data_json FROM video_jobs WHERE id = ?1", [id], |row| row.get(0))
            .optional()?;
        match text {
            Some(text) => Ok(serde_json::from_str::<Value>(&text).ok()),
            None => Ok(None),
        }
    }

    pub fn delete_video_job(&self, id: &str) -> anyhow::Result<()> {
        let conn = self.conn.lock().unwrap();
        conn.execute("DELETE FROM video_jobs WHERE id = ?1", [id])?;
        Ok(())
    }

    /// All persisted video-generation job records, oldest first.
    pub fn list_video_jobs(&self) -> anyhow::Result<Vec<Value>> {
        let conn = self.conn.lock().unwrap();
        let mut stmt = conn.prepare("SELECT data_json FROM video_jobs ORDER BY time_created ASC, rowid ASC")?;
        let rows = stmt.query_map([], |row| row.get::<_, String>(0))?;
        let mut jobs = Vec::new();
        for text in rows {
            let text = text?;
            if let Ok(job) = serde_json::from_str::<Value>(&text) {
                jobs.push(job);
            }
        }
        Ok(jobs)
    }

    /// Upstream KV store (`kv` table, `packages/core/src/kv.ts`).
    pub fn put_kv(&self, key: &str, value: &Value) -> anyhow::Result<()> {
        let now = now_ms();
        let text = serde_json::to_string(value)?;
        let conn = self.conn.lock().unwrap();
        conn.execute(
            "INSERT INTO kv(key, value, time_created, time_updated) VALUES(?1, ?2, ?3, ?4) \
             ON CONFLICT(key) DO UPDATE SET value = excluded.value, time_updated = excluded.time_updated",
            rusqlite::params![key, text, now, now],
        )?;
        Ok(())
    }

    /// One KV entry; invalid JSON behaves as absent (upstream `KV.get`).
    pub fn get_kv(&self, key: &str) -> anyhow::Result<Option<Value>> {
        let conn = self.conn.lock().unwrap();
        let text: Option<String> = conn
            .prepare_cached("SELECT value FROM kv WHERE key = ?1")?
            .query_row([key], |row| row.get(0))
            .optional()?;
        match text {
            Some(text) => Ok(serde_json::from_str::<Value>(&text).ok()),
            None => Ok(None),
        }
    }

    pub fn delete_kv(&self, key: &str) -> anyhow::Result<()> {
        let conn = self.conn.lock().unwrap();
        conn.execute("DELETE FROM kv WHERE key = ?1", [key])?;
        Ok(())
    }

    /// Entries whose key starts with `prefix`, ascending by key; invalid
    /// JSON rows are skipped (upstream `KV.scan`).
    pub fn list_kv_prefix(&self, prefix: &str) -> anyhow::Result<Vec<(String, Value)>> {
        let conn = self.conn.lock().unwrap();
        let mut stmt = conn.prepare("SELECT key, value FROM kv WHERE substr(key, 1, length(?1)) = ?1 ORDER BY key ASC")?;
        let rows = stmt.query_map([prefix], |row| Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?)))?;
        let mut out = Vec::new();
        for row in rows {
            let (key, text) = row?;
            if let Ok(value) = serde_json::from_str::<Value>(&text) {
                out.push((key, value));
            }
        }
        Ok(out)
    }

    /// Upstream durable background-job row (`job` table, `packages/core/src/job.ts`).
    pub fn put_job_row(&self, row: &JobRow) -> anyhow::Result<()> {
        let now = now_ms();
        let conn = self.conn.lock().unwrap();
        conn.execute(
            "INSERT INTO job(notification_id, id, session_id, child_session_id, kind, title, status, output, error, recovery, time_created, time_updated) \
             VALUES(?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12) \
             ON CONFLICT(notification_id) DO UPDATE SET status = excluded.status, output = excluded.output, \
                 error = excluded.error, recovery = excluded.recovery, time_updated = excluded.time_updated",
            rusqlite::params![
                row.notification_id,
                row.id,
                row.session_id,
                row.child_session_id,
                row.kind,
                row.title,
                row.status,
                row.output,
                row.error,
                row.recovery.to_string(),
                row.time_created,
                if row.time_updated > 0 { row.time_updated } else { now },
            ],
        )?;
        Ok(())
    }

    pub fn delete_job_row(&self, notification_id: &str) -> anyhow::Result<()> {
        let conn = self.conn.lock().unwrap();
        conn.execute("DELETE FROM job WHERE notification_id = ?1", [notification_id])?;
        Ok(())
    }

    /// All durable background job rows, oldest first; rows whose recovery is
    /// not a JSON object are skipped (upstream `Job.pendingBackground`).
    pub fn list_job_rows(&self) -> anyhow::Result<Vec<JobRow>> {
        let conn = self.conn.lock().unwrap();
        let mut stmt = conn.prepare(
            "SELECT notification_id, id, session_id, child_session_id, kind, title, status, output, error, recovery, time_created, time_updated \
             FROM job ORDER BY time_created ASC, notification_id ASC",
        )?;
        let rows = stmt.query_map([], |row| {
            Ok((
                row.get::<_, String>(0)?,
                row.get::<_, String>(1)?,
                row.get::<_, String>(2)?,
                row.get::<_, Option<String>>(3)?,
                row.get::<_, String>(4)?,
                row.get::<_, Option<String>>(5)?,
                row.get::<_, String>(6)?,
                row.get::<_, Option<String>>(7)?,
                row.get::<_, Option<String>>(8)?,
                row.get::<_, String>(9)?,
                row.get::<_, i64>(10)?,
                row.get::<_, i64>(11)?,
            ))
        })?;
        let mut out = Vec::new();
        for row in rows {
            let (
                notification_id,
                id,
                session_id,
                child_session_id,
                kind,
                title,
                status,
                output,
                error,
                recovery,
                time_created,
                time_updated,
            ) = row?;
            let Ok(recovery) = serde_json::from_str::<Value>(&recovery) else {
                continue;
            };
            if !recovery.is_object() {
                continue;
            }
            out.push(JobRow {
                notification_id,
                id,
                session_id,
                child_session_id,
                kind,
                title,
                status,
                output,
                error,
                recovery,
                time_created,
                time_updated,
            });
        }
        Ok(out)
    }

    /// Upstream blob catalog row (`blob_v2`; bytes live at
    /// `<Global.data>/blobs/<hash>`).
    pub fn put_blob_v2(
        &self,
        id: &str,
        session_id: Option<&str>,
        hash: &str,
        mime: &str,
        bytes: i64,
        name: Option<&str>,
        width: Option<i64>,
        height: Option<i64>,
        duration_ms: Option<i64>,
        metadata_json: Option<&str>,
    ) -> anyhow::Result<()> {
        let now = now_ms();
        let conn = self.conn.lock().unwrap();
        conn.execute(
            "INSERT INTO blob_v2(id, session_id, hash, mime, bytes, name, width, height, duration_ms, metadata, time_created, time_updated) \
             VALUES(?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12) \
             ON CONFLICT(id) DO UPDATE SET session_id = excluded.session_id, hash = excluded.hash, mime = excluded.mime, \
                 bytes = excluded.bytes, name = excluded.name, width = excluded.width, height = excluded.height, \
                 duration_ms = excluded.duration_ms, metadata = excluded.metadata, time_updated = excluded.time_updated",
            rusqlite::params![id, session_id, hash, mime, bytes, name, width, height, duration_ms, metadata_json, now, now],
        )?;
        Ok(())
    }

    pub fn get_blob_v2(&self, id: &str) -> anyhow::Result<Option<Value>> {
        let conn = self.conn.lock().unwrap();
        let row = conn
            .query_row(
                "SELECT id, session_id, hash, mime, bytes, name, width, height, duration_ms, metadata, time_created, time_updated \
                 FROM blob_v2 WHERE id = ?1",
                [id],
                |row| {
                    Ok((
                        row.get::<_, String>(0)?,
                        row.get::<_, Option<String>>(1)?,
                        row.get::<_, String>(2)?,
                        row.get::<_, String>(3)?,
                        row.get::<_, i64>(4)?,
                        row.get::<_, Option<String>>(5)?,
                        row.get::<_, Option<i64>>(6)?,
                        row.get::<_, Option<i64>>(7)?,
                        row.get::<_, Option<i64>>(8)?,
                        row.get::<_, Option<String>>(9)?,
                        row.get::<_, i64>(10)?,
                        row.get::<_, i64>(11)?,
                    ))
                },
            )
            .optional()?;
        let Some((id, session_id, hash, mime, bytes, name, width, height, duration_ms, metadata, time_created, time_updated)) = row else {
            return Ok(None);
        };
        let mut out = serde_json::Map::new();
        out.insert("id".into(), serde_json::json!(id));
        if let Some(session_id) = session_id {
            out.insert("session_id".into(), serde_json::json!(session_id));
        }
        out.insert("hash".into(), serde_json::json!(hash));
        out.insert("mime".into(), serde_json::json!(mime));
        out.insert("bytes".into(), serde_json::json!(bytes));
        if let Some(name) = name {
            out.insert("name".into(), serde_json::json!(name));
        }
        if let Some(width) = width {
            out.insert("width".into(), serde_json::json!(width));
        }
        if let Some(height) = height {
            out.insert("height".into(), serde_json::json!(height));
        }
        if let Some(duration_ms) = duration_ms {
            out.insert("duration_ms".into(), serde_json::json!(duration_ms));
        }
        if let Some(metadata) = metadata.and_then(|text| serde_json::from_str::<Value>(&text).ok()) {
            out.insert("metadata".into(), metadata);
        }
        out.insert("time_created".into(), serde_json::json!(time_created));
        out.insert("time_updated".into(), serde_json::json!(time_updated));
        Ok(Some(Value::Object(out)))
    }

    pub fn delete_blob_v2(&self, id: &str) -> anyhow::Result<Option<String>> {
        let conn = self.conn.lock().unwrap();
        let hash: Option<String> = conn
            .query_row("SELECT hash FROM blob_v2 WHERE id = ?1", [id], |row| row.get(0))
            .optional()?;
        conn.execute("DELETE FROM blob_v2 WHERE id = ?1", [id])?;
        Ok(hash)
    }

    /// Apply `name`/`metadata` patches to catalog and `blob_v2` mirrors for
    /// `id` atomically in one transaction. Returns `(catalog_existed,
    /// blob_v2_existed)`.
    pub fn patch_blob_mirrors(
        &self,
        id: &str,
        name: Option<Option<&str>>,
        metadata: Option<Option<&Value>>,
        now: i64,
    ) -> anyhow::Result<(bool, bool)> {
        let mut conn = self.conn.lock().unwrap();
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let catalog_exists = tx
            .query_row("SELECT 1 FROM blob_catalog WHERE id = ?1", [id], |r| r.get::<_, i64>(0))
            .optional()?
            .is_some();
        let v2_exists = tx
            .query_row("SELECT 1 FROM blob_v2 WHERE id = ?1", [id], |r| r.get::<_, i64>(0))
            .optional()?
            .is_some();
        if !catalog_exists && !v2_exists {
            return Ok((false, false));
        }
        if name.is_some() || metadata.is_some() {
            if catalog_exists {
                if let Some(name_patch) = name {
                    let stored_name = name_patch.map(str::to_owned);
                    tx.execute(
                        "UPDATE blob_catalog SET name = ?1 WHERE id = ?2",
                        rusqlite::params![stored_name, id],
                    )?;
                }
                if let Some(metadata_patch) = metadata {
                    let metadata_json = metadata_patch.filter(|v| !v.is_null()).map(|v| v.to_string());
                    tx.execute(
                        "UPDATE blob_catalog SET metadata_json = ?1 WHERE id = ?2",
                        rusqlite::params![metadata_json, id],
                    )?;
                }
                tx.execute("UPDATE blob_catalog SET updated = ?1 WHERE id = ?2", rusqlite::params![now, id])?;
            }
            if v2_exists {
                if let Some(name_patch) = name {
                    tx.execute(
                        "UPDATE blob_v2 SET name = ?2, time_updated = ?3 WHERE id = ?1",
                        rusqlite::params![id, name_patch, now],
                    )?;
                }
                if let Some(metadata_patch) = metadata {
                    let text = metadata_patch.filter(|v| !v.is_null()).map(|v| v.to_string());
                    tx.execute(
                        "UPDATE blob_v2 SET metadata = ?2, time_updated = ?3 WHERE id = ?1",
                        rusqlite::params![id, text, now],
                    )?;
                }
            }
        }
        tx.commit()?;
        Ok((catalog_exists, v2_exists))
    }

    pub fn patch_blob_v2(&self, id: &str, name: Option<Option<&str>>, metadata: Option<Option<&Value>>) -> anyhow::Result<bool> {
        let mut conn = self.conn.lock().unwrap();
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let exists = tx
            .query_row("SELECT 1 FROM blob_v2 WHERE id = ?1", [id], |row| row.get::<_, i64>(0))
            .optional()?
            .is_some();
        if !exists {
            return Ok(false);
        }
        let now = now_ms();
        if let Some(name) = name {
            tx.execute(
                "UPDATE blob_v2 SET name = ?2, time_updated = ?3 WHERE id = ?1",
                rusqlite::params![id, name, now],
            )?;
        }
        if let Some(metadata) = metadata {
            let text = metadata.filter(|v| !v.is_null()).map(|v| v.to_string());
            tx.execute(
                "UPDATE blob_v2 SET metadata = ?2, time_updated = ?3 WHERE id = ?1",
                rusqlite::params![id, text, now],
            )?;
        }
        tx.commit()?;
        Ok(true)
    }

    /// Delete catalog and/or `blob_v2` rows for `id` only when no session
    /// references them, in one transaction. Shared bytes are reported for
    /// file unlink only when no catalog row, `blob_v2` row, or hash-keyed
    /// ref still references the hash.
    pub fn delete_blob_mirrors_if_unreferenced(&self, id: &str) -> anyhow::Result<DeleteCatalogOutcome> {
        let mut conn = self.conn.lock().unwrap();
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let catalog_hash: Option<String> = tx
            .query_row("SELECT hash FROM blob_catalog WHERE id = ?1", [id], |row| row.get(0))
            .optional()?;
        let hash = match catalog_hash {
            Some(hash) => Some(hash),
            None => tx
                .query_row("SELECT hash FROM blob_v2 WHERE id = ?1", [id], |row| row.get(0))
                .optional()?,
        };
        let Some(hash) = hash else {
            return Ok(DeleteCatalogOutcome::NotFound);
        };
        let referenced: Option<i64> = tx
            .query_row(
                "SELECT 1 FROM blob_refs WHERE blob_id = ?1 OR blob_id = ?2 LIMIT 1",
                rusqlite::params![id, hash],
                |row| row.get(0),
            )
            .optional()?;
        if referenced.is_some() {
            return Ok(DeleteCatalogOutcome::InUse);
        }
        tx.execute("DELETE FROM blob_catalog WHERE id = ?1", [id])?;
        tx.execute("DELETE FROM blob_v2 WHERE id = ?1", [id])?;
        let remaining_catalog: i64 = tx.query_row("SELECT COUNT(*) FROM blob_catalog WHERE hash = ?1", [&hash], |row| row.get(0))?;
        let remaining_v2: i64 = tx.query_row("SELECT COUNT(*) FROM blob_v2 WHERE hash = ?1", [&hash], |row| row.get(0))?;
        let remaining_refs: i64 = tx.query_row(
            "SELECT COUNT(*) FROM blob_refs \
             WHERE blob_id = ?1 OR blob_id IN (SELECT id FROM blob_catalog WHERE hash = ?1) \
             OR blob_id IN (SELECT id FROM blob_v2 WHERE hash = ?1)",
            [&hash],
            |row| row.get(0),
        )?;
        let unreferenced = remaining_catalog == 0 && remaining_v2 == 0 && remaining_refs == 0;
        if unreferenced {
            tx.execute("DELETE FROM blobs WHERE hash = ?1", [&hash])?;
        }
        tx.commit()?;
        Ok(DeleteCatalogOutcome::Deleted(unreferenced.then_some(hash)))
    }

    /// Remove a `blob_v2` row after the same reference check as
    /// [`Db::delete_catalog_if_unreferenced`], releasing the shared hash file
    /// only when no other `blob_v2` row still points at it.
    pub fn delete_blob_v2_if_unreferenced(&self, id: &str) -> anyhow::Result<DeleteCatalogOutcome> {
        let conn = self.conn.lock().unwrap();
        let in_use: Option<i64> = conn
            .query_row("SELECT 1 FROM blob_refs WHERE blob_id = ?1 LIMIT 1", [id], |row| row.get(0))
            .optional()?;
        if in_use.is_some() {
            return Ok(DeleteCatalogOutcome::InUse);
        }
        let hash: Option<String> = conn
            .query_row("SELECT hash FROM blob_v2 WHERE id = ?1", [id], |row| row.get(0))
            .optional()?;
        let Some(hash) = hash else {
            return Ok(DeleteCatalogOutcome::NotFound);
        };
        conn.execute("DELETE FROM blob_v2 WHERE id = ?1", [id])?;
        let shared: Option<i64> = conn
            .query_row("SELECT 1 FROM blob_v2 WHERE hash = ?1 LIMIT 1", [&hash], |row| row.get(0))
            .optional()?;
        Ok(DeleteCatalogOutcome::Deleted(shared.is_none().then_some(hash)))
    }

    /// Persist an automation in both Rust's JSON cache table and the
    /// upstream `automation` table columns (`AutomationTable` in v2.6), so a
    /// TypeScript server sharing the database sees the same rows.
    pub fn put_automation(&self, automation: &Value) -> anyhow::Result<()> {
        let id = automation
            .get("id")
            .and_then(|v| v.as_str())
            .filter(|id| !id.is_empty())
            .ok_or_else(|| anyhow::anyhow!("automation missing string `id`"))?;
        let mut c = self.conn.lock().unwrap();
        let tx = c.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let now = now_ms();
        tx.execute(
            "INSERT INTO automations(id, data_json, updated) VALUES(?1, ?2, ?3) \
             ON CONFLICT(id) DO UPDATE SET data_json = excluded.data_json, updated = excluded.updated",
            rusqlite::params![id, automation.to_string(), now],
        )?;
        let text = |key: &str, fallback: &str| -> String {
            automation
                .get(key)
                .and_then(Value::as_str)
                .map(str::to_owned)
                .unwrap_or_else(|| fallback.to_owned())
        };
        let trigger = automation
            .get("trigger")
            .filter(|value| !value.is_null())
            .map(|value| value.to_string())
            .unwrap_or_else(|| "{}".to_string());
        let action = automation
            .get("action")
            .filter(|value| !value.is_null())
            .map(|value| value.to_string())
            .unwrap_or_else(|| "{}".to_string());
        let status = text("status", "active");
        let tz = text("tz", "UTC");
        let directory = text("directory", "");
        let name = text("name", "");
        let project_id = text("projectID", "global");
        let session_id = automation
            .get("sessionID")
            .and_then(Value::as_str)
            .filter(|value| !value.is_empty())
            .map(str::to_owned);
        let next_due_at = automation.get("nextDueAt").and_then(Value::as_i64);
        let expires_at = automation.get("expires").and_then(Value::as_i64);
        let run_count = automation.get("runCount").and_then(Value::as_i64).unwrap_or(0);
        let failures = automation
            .get("_failures")
            .or_else(|| automation.get("failures"))
            .and_then(Value::as_i64)
            .unwrap_or(0);
        let last_run_at = automation.get("lastRunAt").and_then(Value::as_i64);
        let last_message_id = automation
            .get("_lastMessageID")
            .or_else(|| automation.get("lastMessageID"))
            .and_then(Value::as_str)
            .map(str::to_owned);
        let last_outcome = automation.get("lastOutcome").and_then(Value::as_str).map(str::to_owned);
        let last_output = automation.get("lastOutput").and_then(Value::as_str).map(str::to_owned);
        let timeout = automation.get("timeout").and_then(Value::as_str).map(str::to_owned);
        let retry_at = automation
            .get("_retryAt")
            .or_else(|| automation.get("_eventRetryAt"))
            .and_then(Value::as_i64);
        let state = automation
            .get("state")
            .filter(|value| !value.is_null())
            .map(|value| value.to_string());
        let event_position = if automation.pointer("/trigger/type").and_then(Value::as_str) == Some("event") {
            automation
                .pointer("/_eventPosition")
                .and_then(Value::as_object)
                .and_then(|position| position.get("agent").and_then(Value::as_str))
                .map(|agent| {
                    let cursor = automation
                        .pointer("/_eventPosition/cursor")
                        .filter(|value| value.is_string())
                        .cloned()
                        .unwrap_or(Value::Null);
                    serde_json::json!({"agent": agent, "cursor": cursor}).to_string()
                })
        } else {
            None
        };
        let time_created = automation.pointer("/time/created").and_then(Value::as_i64).unwrap_or(now);
        let time_updated = automation.pointer("/time/updated").and_then(Value::as_i64).unwrap_or(now);
        tx.execute(
            "INSERT INTO automation(id, project_id, session_id, directory, name, trigger, tz, action, status, \
                 next_due_at, expires_at, run_count, failures, last_run_at, last_message_id, last_outcome, \
                 last_output, timeout, retry_at, state, event_position, time_created, time_updated) \
             VALUES(?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, ?15, ?16, ?17, ?18, ?19, ?20, ?21, ?22, ?23) \
             ON CONFLICT(id) DO UPDATE SET project_id = excluded.project_id, session_id = excluded.session_id, \
                 directory = excluded.directory, name = excluded.name, trigger = excluded.trigger, tz = excluded.tz, \
                 action = excluded.action, status = excluded.status, next_due_at = excluded.next_due_at, \
                 expires_at = excluded.expires_at, run_count = excluded.run_count, failures = excluded.failures, \
                 last_run_at = excluded.last_run_at, last_message_id = excluded.last_message_id, \
                 last_outcome = excluded.last_outcome, last_output = excluded.last_output, timeout = excluded.timeout, \
                 retry_at = excluded.retry_at, state = excluded.state, event_position = excluded.event_position, \
                 time_updated = excluded.time_updated",
            rusqlite::params![
                id,
                project_id,
                session_id,
                directory,
                name,
                trigger,
                tz,
                action,
                status,
                next_due_at,
                expires_at,
                run_count,
                failures,
                last_run_at,
                last_message_id,
                last_outcome,
                last_output,
                timeout,
                retry_at,
                state,
                event_position,
                time_created,
                time_updated,
            ],
        )?;
        tx.commit()?;
        Ok(())
    }

    /// The stored automation object under `id`, exactly as put (wire shape
    /// as-is; see [`Db::put_automation`]); `None` if absent.
    pub fn get_automation(&self, id: &str) -> anyhow::Result<Option<Value>> {
        let c = self.conn.lock().unwrap();
        let data: Option<Option<String>> = c
            .query_row("SELECT data_json FROM automations WHERE id = ?1", [id], |r| {
                r.get::<_, Option<String>>(0)
            })
            .optional()?;
        Ok(data.flatten().map(|s| serde_json::from_str::<Value>(&s).unwrap_or(Value::Null)))
    }

    /// All stored automations (each exactly as put), in insertion order
    /// (`rowid ASC`; updates keep their original position — see
    /// [`Db::put_automation`]), plus rows written only to the upstream
    /// `automation` table by a TypeScript server, converted to the Rust
    /// in-memory shape. This is the load-on-startup sequence for rebuilding
    /// the in-memory automation list after a restart.
    pub fn list_automations(&self) -> anyhow::Result<Vec<Value>> {
        let c = self.conn.lock().unwrap();
        let mut out = Vec::new();
        let mut seen = std::collections::HashSet::new();
        {
            let mut stmt = c.prepare("SELECT data_json FROM automations ORDER BY rowid ASC")?;
            let rows = stmt.query_map([], |r| r.get::<_, Option<String>>(0))?;
            for row in rows {
                if let Some(s) = row? {
                    if let Ok(value) = serde_json::from_str::<Value>(&s) {
                        if let Some(id) = value.get("id").and_then(Value::as_str) {
                            seen.insert(id.to_owned());
                        }
                        out.push(value);
                    } else {
                        out.push(Value::Null);
                    }
                }
            }
        }
        for row in upstream_automation_rows(&c)? {
            if let Some(id) = row.get("id").and_then(Value::as_str) {
                if seen.insert(id.to_owned()) {
                    out.push(row);
                }
            }
        }
        Ok(out)
    }

    /// Delete the automation under `id` from both the Rust JSON table and
    /// the upstream `automation` table; `Ok(true)` iff a row was removed.
    pub fn delete_automation(&self, id: &str) -> anyhow::Result<bool> {
        let mut c = self.conn.lock().unwrap();
        let tx = c.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let n = tx.execute("DELETE FROM automations WHERE id = ?1", [id])?;
        let n2 = tx.execute("DELETE FROM automation WHERE id = ?1", [id])?;
        tx.commit()?;
        Ok(n + n2 > 0)
    }

    /// Acquire or renew the cross-process automation scheduler lease under
    /// `name`. One process owns timer execution and event watches at a time
    /// when several servers share a database; the lease expires after
    /// `ttl_ms` so a dead leader can be replaced.
    pub fn claim_automation_leader(&self, name: &str, owner: &str, ttl_ms: i64, now: i64) -> anyhow::Result<bool> {
        let mut conn = self.conn.lock().unwrap();
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let existing: Option<(String, i64)> = tx
            .query_row("SELECT owner, expires FROM automation_leader WHERE name = ?1", [name], |row| {
                Ok((row.get(0)?, row.get(1)?))
            })
            .optional()?;
        let can_claim = match &existing {
            None => true,
            Some((current, expires)) => current == owner || *expires <= now,
        };
        if !can_claim {
            tx.rollback()?;
            return Ok(false);
        }
        tx.execute(
            "INSERT INTO automation_leader(name, owner, expires) VALUES(?1, ?2, ?3) \
             ON CONFLICT(name) DO UPDATE SET owner = excluded.owner, expires = excluded.expires",
            rusqlite::params![name, owner, now + ttl_ms],
        )?;
        tx.commit()?;
        Ok(true)
    }

    /// Release a held scheduler lease when still owned by `owner`.
    pub fn release_automation_leader(&self, name: &str, owner: &str) -> anyhow::Result<()> {
        let c = self.conn.lock().unwrap();
        c.execute(
            "DELETE FROM automation_leader WHERE name = ?1 AND owner = ?2",
            rusqlite::params![name, owner],
        )?;
        Ok(())
    }

    /// Insert (or update) the durable state of one persistent PTY under
    /// `id` (non-empty), replacing any prior row for that id — one
    /// singleton row per pty id. `data` is stored verbatim as JSON,
    /// uninterpreted: callers pass a `pty_ws::PersistentPtyHub::export_state`
    /// row (keys `id`, `session_id`/`sessionID`, `cols`, `rows`, `title`,
    /// `checkpoint`, `buffer` (base64), `cmd`, `cwd`, `head`, `tail`,
    /// `pid`, `created_ms`, `controller`), and `import_state` is the only
    /// interpreter (it
    /// skips rows with an undecodable `buffer`). The `updated` column is
    /// storage bookkeeping stamped with `now_ms()`; it is never injected
    /// into the returned Value. `ON CONFLICT DO UPDATE` (not
    /// `INSERT OR REPLACE`) keeps the row's `rowid`, so
    /// `list_pty_states` insertion order is stable across updates.
    ///
    /// Isolation (upstream `persistent-pty.test.ts:490`): rows here are a
    /// dormant store only. A second server opening the same DB must NOT
    /// list or serve these terminals from the table — registrations stay
    /// in-process — and a row reaches a live hub only when the explicit
    /// handoff path reads it and calls `import_state`. Callers must not
    /// auto-load this table at startup; when the handed-off registration
    /// is gone (`:571`), a fresh server simply boots empty.
    pub fn put_pty_state(&self, id: &str, data: &Value) -> anyhow::Result<()> {
        if id.is_empty() {
            return Err(anyhow::anyhow!("pty state missing string `id`"));
        }
        let c = self.conn.lock().unwrap();
        c.execute(
            "INSERT INTO pty_state(id, data_json, updated) VALUES(?1, ?2, ?3) \
             ON CONFLICT(id) DO UPDATE SET data_json = excluded.data_json, updated = excluded.updated",
            rusqlite::params![id, data.to_string(), now_ms()],
        )?;
        Ok(())
    }

    /// The stored pty state under `id`, exactly as put (see
    /// [`Db::put_pty_state`]); `None` if absent.
    pub fn get_pty_state(&self, id: &str) -> anyhow::Result<Option<Value>> {
        let c = self.conn.lock().unwrap();
        let data: Option<Option<String>> = c
            .query_row("SELECT data_json FROM pty_state WHERE id = ?1", [id], |r| {
                r.get::<_, Option<String>>(0)
            })
            .optional()?;
        Ok(data.flatten().map(|s| serde_json::from_str::<Value>(&s).unwrap_or(Value::Null)))
    }

    /// All stored pty states (each exactly as put), in insertion order
    /// (`rowid ASC`; updates keep their original position — see
    /// [`Db::put_pty_state`]). This is the explicit-handoff sequence for
    /// rebuilding the in-memory persistent hub via `import_state`; it is
    /// NOT a startup auto-load sequence (see [`Db::put_pty_state`]).
    pub fn list_pty_states(&self) -> anyhow::Result<Vec<Value>> {
        let c = self.conn.lock().unwrap();
        let mut stmt = c.prepare("SELECT data_json FROM pty_state ORDER BY rowid ASC")?;
        let rows = stmt.query_map([], |r| r.get::<_, Option<String>>(0))?;
        let mut out = Vec::new();
        for row in rows {
            if let Some(s) = row? {
                out.push(serde_json::from_str::<Value>(&s).unwrap_or(Value::Null));
            }
        }
        Ok(out)
    }

    /// Delete the pty state under `id`; `Ok(true)` iff a row was removed.
    pub fn delete_pty_state(&self, id: &str) -> anyhow::Result<bool> {
        let c = self.conn.lock().unwrap();
        let n = c.execute("DELETE FROM pty_state WHERE id = ?1", [id])?;
        Ok(n > 0)
    }

    // --- Credentials (upstream `credential` table / `Credential.Service`) ---

    /// Every stored credential as wire `Credential.Entry` values
    /// `{id, integrationID, label, active, value}`, ordered like upstream
    /// (`ORDER BY active ASC, time_created ASC, id ASC`; each integration's
    /// selected credential is last). Rows without an integration id are
    /// skipped, matching upstream `stored`. The `active` flag marks the
    /// effective selection even for legacy rows whose `active` column is
    /// NULL.
    pub fn list_credentials(&self) -> anyhow::Result<Vec<Value>> {
        let c = self.conn.lock().unwrap();
        let sql = format!(
            "SELECT {CREDENTIAL_COLUMNS} FROM credential \
             WHERE integration_id IS NOT NULL AND integration_id <> '' \
             ORDER BY active ASC, time_created ASC, id ASC"
        );
        let mut stmt = c.prepare(&sql)?;
        let rows = stmt.query_map([], credential_row_from_sql)?.collect::<rusqlite::Result<Vec<_>>>()?;
        Ok(credential_entries_from_rows(rows))
    }

    /// Credentials belonging to one integration, in the same shape/order as
    /// [`Db::list_credentials`].
    pub fn list_credentials_for(&self, integration_id: &str) -> anyhow::Result<Vec<Value>> {
        let c = self.conn.lock().unwrap();
        let sql = format!(
            "SELECT {CREDENTIAL_COLUMNS} FROM credential \
             WHERE integration_id = ?1 AND integration_id <> '' \
             ORDER BY active ASC, time_created ASC, id ASC"
        );
        let mut stmt = c.prepare(&sql)?;
        let rows = stmt
            .query_map([integration_id], credential_row_from_sql)?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        Ok(credential_entries_from_rows(rows))
    }

    /// One credential by id as a wire entry; `None` when absent or its
    /// `integration_id` is NULL/empty (upstream `stored` skips those).
    pub fn get_credential(&self, id: &str) -> anyhow::Result<Option<Value>> {
        let c = self.conn.lock().unwrap();
        let sql = format!("SELECT {CREDENTIAL_COLUMNS} FROM credential WHERE id = ?1");
        let row = c
            .query_row(&sql, [id], credential_row_from_sql)
            .optional()?
            .filter(CredentialRow::usable);
        let Some(row) = row else {
            return Ok(None);
        };
        let integration_id = row.integration_id.as_deref().unwrap_or_default();
        let selected: Option<String> = c
            .query_row(
                "SELECT id FROM credential WHERE integration_id = ?1 \
                 ORDER BY active DESC, time_created DESC, id DESC LIMIT 1",
                [integration_id],
                |r| r.get(0),
            )
            .optional()?;
        let active = selected.as_deref() == Some(row.id.as_str());
        Ok(Some(row.entry(active)))
    }

    /// Whether a credential id is already stored.
    pub fn credential_exists(&self, id: &str) -> anyhow::Result<bool> {
        let c = self.conn.lock().unwrap();
        let found: Option<i64> = c
            .query_row("SELECT 1 FROM credential WHERE id = ?1", [id], |r| r.get(0))
            .optional()?;
        Ok(found.is_some())
    }

    /// Create a credential from an upstream `Credential.CreateInput`-like
    /// value: `{id?, integrationID, label?, value, activate?}`. `value` may
    /// be a raw string (normalized to `{type:"key", key}`) or a credential
    /// value object. The new row becomes the integration's selection unless
    /// `activate: false` and that integration already has any credential
    /// (matching upstream `Credential.create`; if the existing effective
    /// row is a legacy NULL-active row it is pinned active first). Duplicate
    /// explicit ids fail with [`CredentialConflict`]. Returns the created
    /// wire entry.
    pub fn create_credential(&self, input: &Value) -> anyhow::Result<Value> {
        let integration_id = input
            .get("integrationID")
            .or_else(|| input.get("integration_id"))
            .or_else(|| input.get("integrationId"))
            .and_then(Value::as_str)
            .filter(|id| !id.is_empty())
            .ok_or_else(|| anyhow::anyhow!("credential missing non-empty string `integrationID`"))?
            .to_owned();
        let id = input
            .get("id")
            .and_then(Value::as_str)
            .filter(|id| !id.is_empty())
            .map(ToOwned::to_owned)
            .unwrap_or_else(|| crate::types::gen_id("cred"));
        let label = input.get("label").and_then(Value::as_str).unwrap_or("default").to_owned();
        let raw_value = input
            .get("value")
            .cloned()
            .ok_or_else(|| anyhow::anyhow!("credential missing `value`"))?;
        let value = match raw_value {
            Value::String(key) => serde_json::json!({"type": "key", "key": key}),
            other => other,
        };
        let value = normalize_credential_value(value);
        if !value.is_object() {
            anyhow::bail!("credential `value` must be an object or string");
        }
        let requested_activate = input.get("activate").and_then(Value::as_bool);

        let mut c = self.conn.lock().unwrap();
        let tx = c.transaction()?;
        let existing: Option<String> = tx
            .query_row("SELECT id FROM credential WHERE id = ?1", [&id], |r| r.get(0))
            .optional()?;
        if existing.is_some() {
            return Err(anyhow::Error::new(CredentialConflict { id }));
        }
        // Upstream `currentActive`: desc(active), desc(time_created), desc(id)
        // (NULL active sorts last in DESC, so any active row beats legacy rows,
        // then newest time/id; with no active row the newest row is selected).
        let current: Option<(String, Option<i64>)> = tx
            .query_row(
                "SELECT id, active FROM credential WHERE integration_id = ?1 \
                 ORDER BY active DESC, time_created DESC, id DESC LIMIT 1",
                [&integration_id],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .optional()?;
        let activated = requested_activate != Some(false) || current.is_none();
        if activated {
            tx.execute("UPDATE credential SET active = 0 WHERE integration_id = ?1", [&integration_id])?;
        } else if let Some((current_id, current_active)) = &current {
            // Legacy rows have no active flag and the newest one is selected;
            // pin it before inserting a newer inactive row.
            if *current_active != Some(1) {
                tx.execute("UPDATE credential SET active = 1 WHERE id = ?1", [current_id])?;
            }
        }
        let now = now_ms();
        let max_created: Option<i64> = tx.query_row("SELECT MAX(time_created) FROM credential", [], |r| r.get(0))?;
        let time_created = match max_created {
            Some(max) if max >= now => max.saturating_add(1),
            _ => now,
        };
        tx.execute(
            "INSERT INTO credential \
               (id, integration_id, label, value, connector_id, method_id, active, time_created, time_updated) \
             VALUES (?1, ?2, ?3, ?4, NULL, NULL, ?5, ?6, ?6)",
            rusqlite::params![id, integration_id, label, value.to_string(), i64::from(activated), time_created],
        )?;
        tx.commit()?;
        Ok(serde_json::json!({
            "id": id,
            "integrationID": integration_id,
            "label": label,
            "active": activated,
            "value": value,
        }))
    }

    /// Update a credential's label (upstream `Credential.update(id,
    /// {label})`). A missing id, a row without `integration_id`, or an
    /// unchanged label is a silent no-op; a real update bumps
    /// `time_updated`.
    pub fn update_credential(&self, id: &str, label: Option<&str>) -> anyhow::Result<()> {
        self.update_credential_fields(id, label, None)
    }

    /// Update label and/or secret value (upstream `Credential.update(id,
    /// {label?, value?})`). Missing credential / unchanged label-only is a
    /// no-op.
    pub fn update_credential_fields(&self, id: &str, label: Option<&str>, value: Option<&Value>) -> anyhow::Result<()> {
        if label.is_none() && value.is_none() {
            return Ok(());
        }
        let normalized_value = value.cloned().map(|raw| {
            let raw = match raw {
                Value::String(key) => serde_json::json!({"type": "key", "key": key}),
                other => other,
            };
            normalize_credential_value(raw)
        });
        let mut c = self.conn.lock().unwrap();
        let tx = c.transaction()?;
        let existing: Option<(Option<String>, Option<String>, Option<String>)> = tx
            .query_row("SELECT integration_id, label, value FROM credential WHERE id = ?1", [id], |r| {
                Ok((r.get(0)?, r.get(1)?, r.get(2)?))
            })
            .optional()?;
        let Some((integration_id, existing_label, existing_value)) = existing else {
            return Ok(());
        };
        if integration_id.as_deref().is_none_or(str::is_empty) {
            return Ok(());
        }
        let existing_label = existing_label.unwrap_or_default();
        if normalized_value.is_none() && label.is_some_and(|label| label == existing_label) {
            return Ok(());
        }
        let next_label = label.unwrap_or(&existing_label);
        let next_value = match normalized_value {
            Some(value) => value.to_string(),
            None => existing_value.unwrap_or_else(|| "null".to_owned()),
        };
        tx.execute(
            "UPDATE credential SET label = ?1, value = ?2, time_updated = ?3 WHERE id = ?4",
            rusqlite::params![next_label, next_value, now_ms(), id],
        )?;
        tx.commit()?;
        Ok(())
    }

    /// Patch a credential from a JSON object (`{label?, value?}`), matching
    /// the HTTP PATCH body shape.
    pub fn patch_credential(&self, id: &str, patch: &Value) -> anyhow::Result<()> {
        let label = patch.get("label").and_then(Value::as_str);
        let value = patch.get("value");
        self.update_credential_fields(id, label, value)
    }

    /// Remove a credential (upstream `Credential.remove`). When the removed
    /// row was the effective selection for its integration and rows remain,
    /// the newest remaining row (`time_created DESC, id DESC`) is activated
    /// and all other rows for that integration deactivated. Returns
    /// `Ok(true)` iff a row was deleted.
    pub fn delete_credential(&self, id: &str) -> anyhow::Result<bool> {
        let mut c = self.conn.lock().unwrap();
        let tx = c.transaction()?;
        let row: Option<(Option<String>, Option<i64>)> = tx
            .query_row("SELECT integration_id, active FROM credential WHERE id = ?1", [id], |r| {
                Ok((r.get(0)?, r.get(1)?))
            })
            .optional()?;
        let Some((integration_id, _)) = row else {
            return Ok(false);
        };
        let integration_id = integration_id.filter(|id| !id.is_empty());
        let active_id: Option<String> = if let Some(integration_id) = integration_id.as_deref() {
            tx.query_row(
                "SELECT id FROM credential WHERE integration_id = ?1 \
                 ORDER BY active DESC, time_created DESC, id DESC LIMIT 1",
                [integration_id],
                |r| r.get(0),
            )
            .optional()?
        } else {
            None
        };
        tx.execute("DELETE FROM credential WHERE id = ?1", [id])?;
        if let Some(integration_id) = integration_id.as_deref() {
            if active_id.as_deref() == Some(id) {
                let replacement: Option<String> = tx
                    .query_row(
                        "SELECT id FROM credential WHERE integration_id = ?1 \
                         ORDER BY time_created DESC, id DESC LIMIT 1",
                        [integration_id],
                        |r| r.get(0),
                    )
                    .optional()?;
                if let Some(replacement) = replacement {
                    tx.execute(
                        "UPDATE credential SET active = CASE WHEN id = ?2 THEN 1 ELSE 0 END \
                         WHERE integration_id = ?1",
                        rusqlite::params![integration_id, replacement],
                    )?;
                }
            }
        }
        tx.commit()?;
        Ok(true)
    }

    /// Select a credential for its integration (upstream
    /// `Credential.activate`). Unknown id or a row without an integration
    /// id is a silent no-op; if the target is already the effective
    /// selection nothing changes; otherwise only the target's integration
    /// selection changes. Returns `Ok(true)` iff the selection actually
    /// switched.
    pub fn activate_credential(&self, id: &str) -> anyhow::Result<bool> {
        let mut c = self.conn.lock().unwrap();
        let tx = c.transaction()?;
        let integration_id: Option<String> = tx
            .query_row("SELECT integration_id FROM credential WHERE id = ?1", [id], |r| {
                r.get::<_, Option<String>>(0)
            })
            .optional()?
            .flatten()
            .filter(|id| !id.is_empty());
        let Some(integration_id) = integration_id else {
            return Ok(false);
        };
        let current: Option<String> = tx
            .query_row(
                "SELECT id FROM credential WHERE integration_id = ?1 \
                 ORDER BY active DESC, time_created DESC, id DESC LIMIT 1",
                [&integration_id],
                |r| r.get(0),
            )
            .optional()?;
        if current.as_deref() == Some(id) {
            return Ok(false);
        }
        tx.execute(
            "UPDATE credential SET active = CASE WHEN id = ?2 THEN 1 ELSE 0 END \
             WHERE integration_id = ?1",
            rusqlite::params![integration_id, id],
        )?;
        tx.commit()?;
        Ok(true)
    }

    /// Effective active credential for `integration_id` as a wire entry
    /// (with `active: true`), or `None` when the integration has no rows.
    /// Uses upstream `currentActive` order: `active DESC, time_created DESC,
    /// id DESC` (legacy NULL-active rows fall back to newest).
    pub fn active_credential(&self, integration_id: &str) -> anyhow::Result<Option<Value>> {
        if integration_id.is_empty() {
            return Ok(None);
        }
        let c = self.conn.lock().unwrap();
        let sql = format!(
            "SELECT {CREDENTIAL_COLUMNS} FROM credential WHERE integration_id = ?1 \
             ORDER BY active DESC, time_created DESC, id DESC LIMIT 1"
        );
        let row = c
            .query_row(&sql, [integration_id], credential_row_from_sql)
            .optional()?
            .filter(CredentialRow::usable);
        Ok(row.map(|row| row.entry(true)))
    }

    /// Map `integrationID -> active wire entry` for every integration that
    /// has at least one stored credential.
    pub fn active_credentials_map(&self) -> anyhow::Result<BTreeMap<String, Value>> {
        let mut map = BTreeMap::new();
        for entry in self.list_credentials()? {
            if entry.get("active").and_then(Value::as_bool) == Some(true) {
                if let Some(integration_id) = entry.get("integrationID").and_then(Value::as_str) {
                    if !integration_id.is_empty() {
                        map.insert(integration_id.to_owned(), entry);
                    }
                }
            }
        }
        Ok(map)
    }

    /// File path this DB was opened at, if file-backed (`None` for
    /// in-memory DBs). Used by `SpaceStore::with_db` to locate a legacy
    /// `<db>.space.json` sidecar for one-time migration into SQLite.
    pub fn path(&self) -> Option<&Path> {
        self.path.as_deref()
    }

    /// Load the durable space state into memory: epoch from the `space` meta
    /// row, plus every space's head, floor, order, live entries, and
    /// tombstones. Returns `(None, [])` on a fresh DB. A missing `space_state`
    /// row for rows that exist falls back to their maximum revision.
    pub fn space_load(&self) -> anyhow::Result<(Option<String>, Vec<SpaceStored>)> {
        let c = self.conn.lock().map_err(|_| anyhow::anyhow!("space database lock poisoned"))?;
        let epoch: Option<String> = c
            .query_row("SELECT value FROM space WHERE space = '' AND key = 'epoch'", [], |r| {
                r.get::<_, Option<String>>(0)
            })
            .optional()?
            .flatten()
            .filter(|e| !e.is_empty());
        let mut floors: BTreeMap<String, u64> = BTreeMap::new();
        {
            let mut stmt = c.prepare("SELECT key, value FROM space WHERE space = '' AND key LIKE 'floor:%'")?;
            let rows = stmt.query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, Option<String>>(1)?)))?;
            for row in rows {
                let (key, value) = row?;
                let Some(space) = key.strip_prefix("floor:") else { continue };
                let Some(floor) = value.and_then(|v| v.parse::<u64>().ok()) else {
                    continue;
                };
                floors.insert(space.to_string(), floor);
            }
        }
        let mut states: BTreeMap<String, SpaceStored> = BTreeMap::new();
        for (name, floor) in floors {
            let st = states.entry(name.clone()).or_default();
            st.name = name;
            st.floor = floor;
        }
        {
            let mut stmt = c.prepare("SELECT space, head FROM space_state")?;
            let rows = stmt.query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, i64>(1)?)))?;
            for row in rows {
                let (name, head) = row?;
                let st = states.entry(name.clone()).or_default();
                st.name = name;
                st.head = st.head.max(head.max(0) as u64);
            }
        }
        {
            let mut stmt = c.prepare("SELECT space, key FROM space_order ORDER BY space, position")?;
            let rows = stmt.query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?)))?;
            for row in rows {
                let (name, key) = row?;
                let st = states.entry(name.clone()).or_default();
                st.name = name;
                st.order.push(key);
            }
        }
        {
            let mut stmt = c.prepare("SELECT space, key, value, revision FROM space WHERE space <> '' ORDER BY space, revision, key")?;
            let rows = stmt.query_map([], |r| {
                Ok((
                    r.get::<_, String>(0)?,
                    r.get::<_, String>(1)?,
                    r.get::<_, Option<String>>(2)?,
                    r.get::<_, i64>(3)?,
                ))
            })?;
            for row in rows {
                let (name, key, value, revision) = row?;
                let st = states.entry(name.clone()).or_default();
                st.name = name;
                let revision = revision.max(0) as u64;
                st.head = st.head.max(revision);
                match value {
                    Some(value) => st.live.push((key, value, revision)),
                    None => st.dead.push((key, revision)),
                }
            }
        }
        for st in states.values_mut() {
            for key in st.live.iter().map(|(key, _, _)| key).chain(st.dead.iter().map(|(key, _)| key)) {
                if !st.order.contains(key) {
                    st.order.push(key.clone());
                }
            }
        }
        Ok((epoch, states.into_values().collect()))
    }

    /// Atomically rewrite the given spaces' persisted head/floor/order/entries
    /// in one SQLite transaction. Prior rows for those spaces are replaced only
    /// inside the transaction, so a failure at any statement rolls the whole
    /// write back and leaves the previous durable state intact.
    pub fn space_save(&self, spaces: &[SpaceStored]) -> anyhow::Result<()> {
        let mut c = self.conn.lock().map_err(|_| anyhow::anyhow!("space database lock poisoned"))?;
        let tx = c.transaction()?;
        write_space_rows(&tx, spaces)?;
        tx.commit()?;
        Ok(())
    }

    /// Set/replace the space epoch in a single transaction (`reset`).
    pub fn space_set_epoch(&self, epoch: &str) -> anyhow::Result<()> {
        let mut c = self.conn.lock().map_err(|_| anyhow::anyhow!("space database lock poisoned"))?;
        let tx = c.transaction()?;
        tx.execute(
            "INSERT INTO space(space, key, value, revision) VALUES('', 'epoch', ?1, 0) \
             ON CONFLICT(space, key) DO UPDATE SET value = excluded.value",
            [epoch],
        )?;
        tx.commit()?;
        Ok(())
    }

    /// Atomically replace all durable space state with a migrated sidecar
    /// snapshot (epoch + every space) in one transaction.
    pub fn space_import(&self, epoch: &str, spaces: &[SpaceStored]) -> anyhow::Result<()> {
        let mut c = self.conn.lock().map_err(|_| anyhow::anyhow!("space database lock poisoned"))?;
        let tx = c.transaction()?;
        tx.execute_batch("DELETE FROM space; DELETE FROM space_state; DELETE FROM space_order;")?;
        tx.execute("INSERT INTO space(space, key, value, revision) VALUES('', 'epoch', ?1, 0)", [epoch])?;
        write_space_rows(&tx, spaces)?;
        tx.commit()?;
        Ok(())
    }
}

/// SHA-256 digest of `bytes` as 64 lowercase hex chars, used as a blob's
/// content-addressed `hash` key. Delegates to the already-direct `sha2`
/// dependency, which selects SHA-NI on x86_64 at runtime.
pub fn sha256_hex(bytes: &[u8]) -> String {
    use sha2::{Digest as _, Sha256};
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let digest = Sha256::digest(bytes);
    let mut out = String::with_capacity(64);
    for byte in digest {
        out.push(HEX[usize::from(byte >> 4)] as char);
        out.push(HEX[usize::from(byte & 0x0f)] as char);
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_session(id: &str, created: i64) -> Value {
        serde_json::json!({
            "id": id, "projectID": "global", "directory": "/tmp", "location": {"directory": "/tmp"}, "agent": "build",
            "model": {"id": "m1", "providerID": "p1"}, "title": "hello", "cost": 0.5,
            "tokens": {"input": 1, "output": 2},
            "time": {"created": created, "updated": created + 10}
        })
    }

    fn sample_message(id: &str, created: i64) -> Value {
        serde_json::json!({"id": id, "type": "user", "text": "hi", "time": {"created": created}})
    }

    fn message_ids(msgs: &[Value]) -> Vec<&str> {
        msgs.iter().filter_map(|m| m.get("id").and_then(|v| v.as_str())).collect()
    }

    /// `is_storage_full` recognises a real `SQLITE_FULL` (typed code
    /// 13 via `PRAGMA max_page_count` on an in-memory DB, r28-2) and
    /// rejects other rusqlite failures; the text fallback covers
    /// context-wrapped errors.
    #[test]
    fn is_storage_full_detects_sqlite_full() {
        let db = Db::in_memory().unwrap();
        db.conn.lock().unwrap().execute_batch("PRAGMA max_page_count = 1").unwrap();
        let big = "x".repeat(200_000);
        let err = db.put_blob("hash", big.as_bytes(), "text/plain").unwrap_err();
        assert!(is_storage_full(&err), "{err:#}");
        // Non-full rusqlite failure: missing table.
        let err = db.conn.lock().unwrap().execute_batch("INSERT INTO nope VALUES (1)").unwrap_err();
        let err = anyhow::Error::new(err);
        assert!(!is_storage_full(&err), "{err:#}");
        // Text fallback (context-wrapped) and negatives.
        assert!(is_storage_full(&anyhow::anyhow!("persist session: database or disk is full")));
        assert!(!is_storage_full(&anyhow::anyhow!("database is locked")));
    }

    /// r43: `primary_storage_code` / `is_permanent_storage_error`
    /// classify real rusqlite failures (extended masked),
    /// context-wrapped chains and stringified text; transient
    /// codes (5/6/10) never classify permanent.
    #[test]
    fn permanent_storage_error_classifies_real_and_text_codes() {
        // SQLITE_READONLY (8) via query_only — typed, permanent.
        {
            let conn = Connection::open_in_memory().unwrap();
            conn.execute_batch("CREATE TABLE t (x TEXT); PRAGMA query_only = ON;").unwrap();
            let err = anyhow::Error::new(conn.execute("INSERT INTO t VALUES ('x')", []).unwrap_err()).context("persist session");
            assert_eq!(primary_storage_code(&err), Some(8), "{err:#}");
            assert!(is_permanent_storage_error(&err), "{err:#}");
            assert!(!is_storage_full(&err), "{err:#}");
        }
        // SQLITE_CANTOPEN (14): parent directory does not exist.
        {
            let path = std::env::temp_dir().join(format!("opencode-rust-storage-no-such-dir-{}/db.sqlite", std::process::id()));
            let err = match Connection::open(&path) {
                Err(e) => anyhow::Error::new(e),
                Ok(c) => anyhow::Error::new(c.query_row("PRAGMA page_count", [], |r| r.get::<_, i64>(0)).unwrap_err()),
            };
            assert_eq!(primary_storage_code(&err), Some(14), "{err:#}");
            assert!(is_permanent_storage_error(&err), "{err:#}");
        }
        // Transient texts stay transient; unknown stays None.
        assert_eq!(primary_storage_code(&anyhow::anyhow!("database is locked")), Some(5));
        assert_eq!(primary_storage_code(&anyhow::anyhow!("database table is locked")), Some(6));
        assert_eq!(primary_storage_code(&anyhow::anyhow!("disk I/O error")), Some(10));
        assert!(!is_permanent_storage_error(&anyhow::anyhow!("database is locked")));
        assert!(!is_permanent_storage_error(&anyhow::anyhow!("disk I/O error")));
        assert_eq!(primary_storage_code(&anyhow::anyhow!("session not found")), None);
        // Permanent texts: readonly / corrupt / notadb / cantopen.
        for (text, code) in [
            ("attempt to write a readonly database", 8),
            ("database disk image is malformed", 11),
            ("file is not a database", 26),
            ("unable to open database file", 14),
        ] {
            let err = anyhow::anyhow!("persist: {text}");
            assert_eq!(primary_storage_code(&err), Some(code), "{text}");
            assert!(is_permanent_storage_error(&err), "{text}");
        }
    }

    /// r43: `ImportError::Storage` preserves the rusqlite primary
    /// code (instead of only the stringified message) so the HTTP
    /// layer maps via `types::db_error_body_for_code`; the text
    /// fallback still covers `code: None`.
    #[test]
    fn import_error_storage_preserves_rusqlite_code() {
        let db = Db::in_memory().unwrap();
        db.conn.lock().unwrap().execute_batch("PRAGMA query_only = ON;").unwrap();
        let payload = serde_json::json!({"info": sample_session("ses_ro", 100), "messages": []});
        let error = db.import_session_typed(&payload).unwrap_err();
        assert_eq!(error.status_code(), 500, "{error:?}");
        assert_eq!(error.storage_error_code(), Some(8), "{error:?}");
        assert!(error.is_permanent_storage(), "{error:?}");
        match &error {
            ImportError::Storage { message, code } => {
                assert_eq!(*code, Some(8), "{error:?}");
                assert_eq!(
                    crate::types::db_error_body_for_code(message, *code)["message"],
                    "Storage is read-only",
                    "{error:?}"
                );
            }
            other => panic!("expected Storage, got {other:?}"),
        }
        // Non-storage variants carry no code.
        assert_eq!(ImportError::Invalid { message: "x".into() }.storage_error_code(), None);
    }

    #[test]
    fn session_roundtrip() {
        let db = Db::in_memory().unwrap();
        db.upsert_session(&sample_session("ses_1", 100)).unwrap();

        let got = db.get_session("ses_1").unwrap().expect("session exists");
        assert_eq!(got["id"], "ses_1");
        assert_eq!(got["projectID"], "global");
        assert_eq!(got["directory"], "/tmp");
        assert_eq!(got["agent"], "build");
        assert_eq!(got["model"], serde_json::json!({"id": "m1", "providerID": "p1"}));
        assert_eq!(got["title"], "hello");
        assert_eq!(got["cost"], 0.5);
        assert_eq!(got["tokens"]["input"], 1);
        assert_eq!(got["time"], serde_json::json!({"created": 100, "updated": 110}));

        // get_session shape is identical to list_sessions entries.
        let listed = db.list_sessions().unwrap();
        assert_eq!(listed.len(), 1);
        assert_eq!(listed[0], got);

        assert!(db.get_session("missing").unwrap().is_none());
    }

    #[test]
    fn archive_hides_from_list() {
        let db = Db::in_memory().unwrap();
        db.upsert_session(&sample_session("ses_1", 100)).unwrap();
        db.upsert_session(&sample_session("ses_2", 200)).unwrap();

        db.set_archived("ses_1", true).unwrap();
        let listed = db.list_sessions().unwrap();
        let ids: Vec<&str> = listed.iter().filter_map(|s| s["id"].as_str()).collect();
        assert_eq!(ids, ["ses_2"]);

        db.set_archived("ses_1", false).unwrap();
        assert_eq!(db.list_sessions().unwrap().len(), 2);
    }

    #[test]
    fn events_seq_increments() {
        let db = Db::in_memory().unwrap();
        let seq1 = db
            .insert_event(Some("ses_1"), "session.created", &serde_json::json!({"a": 1}))
            .unwrap();
        let seq2 = db
            .insert_event(None, "session.text.delta", &serde_json::json!({"delta": "x"}))
            .unwrap();
        assert!(seq1 > 0);
        assert_eq!(seq2, seq1 + 1);

        let events = db.list_events(0, 10).unwrap();
        assert_eq!(events.len(), 2);
        assert_eq!(events[0]["seq"].as_i64(), Some(seq1));
        assert_eq!(events[0]["sessionID"], "ses_1");
        assert_eq!(events[0]["type"], "session.created");
        assert_eq!(events[0]["data"], serde_json::json!({"a": 1}));
        assert_eq!(events[1]["seq"].as_i64(), Some(seq2));
        assert!(events[1]["sessionID"].is_null());
        assert_eq!(events[1]["type"], "session.text.delta");
        assert_eq!(events[1]["data"], serde_json::json!({"delta": "x"}));

        // since_seq is exclusive; limit caps the page.
        let since = db.list_events(seq1, 10).unwrap();
        assert_eq!(since.len(), 1);
        assert_eq!(since[0]["seq"].as_i64(), Some(seq2));
        assert_eq!(db.list_events(0, 1).unwrap().len(), 1);
    }

    #[test]
    fn message_paging() {
        let db = Db::in_memory().unwrap();
        for i in 1..=5 {
            db.insert_message("ses_1", &sample_message(&format!("msg_{i}"), i)).unwrap();
        }
        db.insert_message("ses_other", &sample_message("msg_other", 3)).unwrap();

        // No cursor: latest `limit`, brought back in ASC order.
        let page = db.list_messages_page("ses_1", 2, None).unwrap();
        assert_eq!(message_ids(&page), ["msg_4", "msg_5"]);

        // Before a cursor: latest `limit` strictly before it, ASC.
        let page = db.list_messages_page("ses_1", 2, Some("msg_4")).unwrap();
        assert_eq!(message_ids(&page), ["msg_2", "msg_3"]);

        let page = db.list_messages_page("ses_1", 10, Some("msg_2")).unwrap();
        assert_eq!(message_ids(&page), ["msg_1"]);

        assert!(db.list_messages_page("ses_1", 2, Some("msg_1")).unwrap().is_empty());
        assert!(db.list_messages_page("ses_1", 2, Some("nope")).unwrap().is_empty());
        assert!(db.list_messages_page("ses_1", 0, None).unwrap().is_empty());

        let all = db.list_messages_page("ses_1", 10, None).unwrap();
        assert_eq!(message_ids(&all), ["msg_1", "msg_2", "msg_3", "msg_4", "msg_5"]);
        assert_eq!(all, db.list_messages("ses_1").unwrap());
    }

    #[test]
    fn durable_order_preserved_regardless_of_time_created() {
        let db = Db::in_memory().unwrap();
        // Insert deliberately out of time order: late, early, mid.
        db.insert_message("ses_1", &sample_message("msg_late", 300)).unwrap();
        db.insert_message("ses_1", &sample_message("msg_early", 100)).unwrap();
        db.insert_message("ses_1", &sample_message("msg_mid", 200)).unwrap();

        // `list_messages` stays time-ordered (unchanged semantics)...
        assert_eq!(
            message_ids(&db.list_messages("ses_1").unwrap()),
            ["msg_early", "msg_mid", "msg_late"]
        );
        // ...while the durable listing preserves insertion order.
        assert_eq!(
            message_ids(&db.list_messages_durable("ses_1").unwrap()),
            ["msg_late", "msg_early", "msg_mid"]
        );
        assert!(db.list_messages_durable("missing").unwrap().is_empty());

        // `message_seq` follows insertion order, not `time_created`.
        let late = db.message_seq("ses_1", "msg_late").unwrap().expect("stored");
        let early = db.message_seq("ses_1", "msg_early").unwrap().expect("stored");
        let mid = db.message_seq("ses_1", "msg_mid").unwrap().expect("stored");
        assert!(late > 0 && late < early && early < mid, "{late} < {early} < {mid}");
        assert!(db.message_seq("ses_1", "msg_missing").unwrap().is_none());
        assert!(db.message_seq("ses_other", "msg_late").unwrap().is_none());
    }

    #[test]
    fn durable_page_walks_scrambled_transcript() {
        let db = Db::in_memory().unwrap();
        // Scrambled `time.created` vs insertion order: durable paging must
        // follow rowid (insertion), never time.
        let times = [50, 10, 90, 30, 70, 20, 100, 40, 80, 60];
        for (i, created) in times.iter().enumerate() {
            db.insert_message("ses_1", &sample_message(&format!("msg_{i}"), *created)).unwrap();
        }
        db.insert_message("ses_other", &sample_message("msg_other", 1)).unwrap();

        let durable = db.list_messages_durable("ses_1").unwrap();
        assert_eq!(durable.len(), 10);
        assert_eq!(db.count_messages("ses_1").unwrap(), 10);
        assert_eq!(db.count_messages("ses_other").unwrap(), 1);
        assert_eq!(db.count_messages("missing").unwrap(), 0);

        // `message_rowid_by_id` is `message_seq`'s rowid, session-scoped.
        for id in ["msg_0", "msg_5", "msg_9"] {
            assert_eq!(db.message_rowid_by_id("ses_1", id).unwrap(), db.message_seq("ses_1", id).unwrap());
        }
        assert!(db.message_rowid_by_id("ses_1", "msg_9").unwrap().unwrap() > 0);
        assert!(db.message_rowid_by_id("ses_1", "msg_missing").unwrap().is_none());
        assert!(db.message_rowid_by_id("ses_other", "msg_9").unwrap().is_none());

        let last_rowid = |page: &[Value]| {
            let id = page.last().unwrap()["id"].as_str().unwrap();
            db.message_rowid_by_id("ses_1", id).unwrap().expect("stored")
        };

        // Forward walk 3 + 3 + 4 via `after_rowid` cursors reassembles the
        // durable list exactly.
        let page1 = db.list_messages_durable_page("ses_1", 3, None, None).unwrap();
        assert_eq!(page1, durable[0..3]);
        let page2 = db.list_messages_durable_page("ses_1", 3, None, Some(last_rowid(&page1))).unwrap();
        assert_eq!(page2, durable[3..6]);
        let page3 = db.list_messages_durable_page("ses_1", 4, None, Some(last_rowid(&page2))).unwrap();
        assert_eq!(page3, durable[6..10]);
        let mut walked = page1.clone();
        walked.extend(page2.iter().cloned());
        walked.extend(page3.iter().cloned());
        assert_eq!(walked, durable);
        // Past the end, and a zero limit, are empty pages.
        assert!(
            db.list_messages_durable_page("ses_1", 4, None, Some(last_rowid(&page3)))
                .unwrap()
                .is_empty()
        );
        assert!(db.list_messages_durable_page("ses_1", 0, None, None).unwrap().is_empty());
        assert!(db.list_messages_durable_page("missing", 3, None, None).unwrap().is_empty());

        // `before_rowid` alone: the page immediately preceding the cursor.
        let msg6_rowid = db.message_rowid_by_id("ses_1", "msg_6").unwrap().unwrap();
        assert_eq!(
            db.list_messages_durable_page("ses_1", 3, Some(msg6_rowid), None).unwrap(),
            durable[3..6]
        );
        let msg0_rowid = db.message_rowid_by_id("ses_1", "msg_0").unwrap().unwrap();
        assert!(
            db.list_messages_durable_page("ses_1", 3, Some(msg0_rowid), None)
                .unwrap()
                .is_empty()
        );

        // Both cursors bound a window: exclusive on both ends, ASC.
        let msg2_rowid = db.message_rowid_by_id("ses_1", "msg_2").unwrap().unwrap();
        let msg8_rowid = db.message_rowid_by_id("ses_1", "msg_8").unwrap().unwrap();
        assert_eq!(
            db.list_messages_durable_page("ses_1", 10, Some(msg8_rowid), Some(msg2_rowid))
                .unwrap(),
            durable[3..8]
        );
    }

    #[test]
    fn user_version_stamped_on_fresh_dbs() {
        fn version_of(db: &Db) -> i64 {
            let c = db.conn.lock().unwrap();
            c.query_row("PRAGMA user_version", [], |r| r.get::<_, i64>(0)).unwrap()
        }

        // In-memory DBs are always fresh.
        assert_eq!(version_of(&Db::in_memory().unwrap()), 1);

        let path = std::env::temp_dir().join(format!("opencode-storage-user-version-{}-{}.db", std::process::id(), now_ms()));
        for suffix in ["", "-wal", "-shm", "-journal"] {
            let _ = std::fs::remove_file(format!("{}{suffix}", path.display()));
        }

        let db = Db::open(&path).unwrap();
        assert_eq!(version_of(&db), 1, "fresh file DB stamped v1");
        // Guard: a higher version is never downgraded back to 1 on reopen.
        {
            let c = db.conn.lock().unwrap();
            c.execute_batch("PRAGMA user_version=2;").unwrap();
        }
        assert_eq!(version_of(&db), 2);
        drop(db);

        let reopened = Db::open(&path).unwrap();
        assert_eq!(version_of(&reopened), 2, "higher version left untouched");
        drop(reopened);
        for suffix in ["", "-wal", "-shm", "-journal"] {
            let _ = std::fs::remove_file(format!("{}{suffix}", path.display()));
        }
    }

    #[test]
    fn pragmas_explicit_on_open() {
        fn pragma_i64(db: &Db, name: &str) -> i64 {
            let c = db.conn.lock().unwrap();
            c.query_row(&format!("PRAGMA {name}"), [], |r| r.get::<_, i64>(0)).unwrap()
        }
        fn pragma_str(db: &Db, name: &str) -> String {
            let c = db.conn.lock().unwrap();
            c.query_row(&format!("PRAGMA {name}"), [], |r| r.get::<_, String>(0)).unwrap()
        }

        // In-memory: synchronous=NORMAL (1, upstream parity), foreign_keys
        // intentionally OFF, busy_timeout set. No WAL (meaningless in RAM).
        let mem = Db::in_memory().unwrap();
        assert_eq!(pragma_i64(&mem, "synchronous"), 1, "synchronous=NORMAL");
        assert_eq!(pragma_i64(&mem, "foreign_keys"), 0, "foreign_keys=OFF intentional (manual cascade)");
        assert_eq!(pragma_i64(&mem, "busy_timeout"), 5000);

        // File DB: journal_mode actually lands in WAL (verified at open).
        let path = std::env::temp_dir().join(format!("opencode-storage-pragmas-{}-{}.db", std::process::id(), now_ms()));
        for suffix in ["", "-wal", "-shm", "-journal"] {
            let _ = std::fs::remove_file(format!("{}{suffix}", path.display()));
        }
        let db = Db::open(&path).unwrap();
        assert_eq!(pragma_str(&db, "journal_mode"), "wal");
        assert_eq!(pragma_i64(&db, "synchronous"), 1, "synchronous=NORMAL");
        assert_eq!(pragma_i64(&db, "foreign_keys"), 0);
        assert_eq!(pragma_i64(&db, "busy_timeout"), 5000);
        drop(db);
        for suffix in ["", "-wal", "-shm", "-journal"] {
            let _ = std::fs::remove_file(format!("{}{suffix}", path.display()));
        }
    }

    #[test]
    fn pre_versioning_db_upgraded_with_schema_meta() {
        fn schema_meta_version(db: &Db) -> Option<String> {
            let c = db.conn.lock().unwrap();
            c.query_row("SELECT value FROM schema_meta WHERE key = 'version'", [], |r| r.get::<_, String>(0))
                .optional()
                .unwrap()
        }
        fn index_names(db: &Db) -> Vec<String> {
            let c = db.conn.lock().unwrap();
            let mut stmt = c
                .prepare("SELECT name FROM sqlite_master WHERE type = 'index' AND name NOT LIKE 'sqlite_autoindex%'")
                .unwrap();
            let rows = stmt.query_map([], |r| r.get::<_, String>(0)).unwrap();
            rows.collect::<rusqlite::Result<Vec<_>>>().unwrap()
        }

        // Fresh in-memory DBs are stamped too.
        let mem = Db::in_memory().unwrap();
        assert_eq!(schema_meta_version(&mem).as_deref(), Some(SCHEMA_VERSION.to_string().as_str()));

        // Simulate a pre-versioning DB: old-shape tables only, no
        // schema_meta, user_version=0, sessions missing newer columns.
        let path = std::env::temp_dir().join(format!("opencode-storage-preversion-{}-{}.db", std::process::id(), now_ms()));
        for suffix in ["", "-wal", "-shm", "-journal"] {
            let _ = std::fs::remove_file(format!("{}{suffix}", path.display()));
        }
        {
            let raw = Connection::open(&path).unwrap();
            raw.execute_batch(
                "CREATE TABLE sessions (id TEXT PRIMARY KEY, project_id TEXT, directory TEXT, agent TEXT, model_json TEXT, title TEXT, cost REAL DEFAULT 0, tokens_json TEXT DEFAULT '{}', time_created INTEGER, time_updated INTEGER);
                 CREATE TABLE messages (id TEXT PRIMARY KEY, session_id TEXT NOT NULL, data_json TEXT NOT NULL, time_created INTEGER);
                 INSERT INTO sessions(id, project_id, directory, title, time_created, time_updated) VALUES('ses_old', 'global', '/tmp', 'old', 100, 110);
                 INSERT INTO messages(id, session_id, data_json, time_created) VALUES('msg_old', 'ses_old', '{\"id\":\"msg_old\",\"type\":\"user\",\"text\":\"hi\",\"time\":{\"created\":100}}', 100);",
            )
            .unwrap();
        }

        let db = Db::open(&path).unwrap();
        // Data written by the old shape survives the additive upgrade.
        let session = db.get_session("ses_old").unwrap().expect("old session preserved");
        assert_eq!(session["title"], "old");
        assert_eq!(message_ids(&db.list_messages("ses_old").unwrap()), ["msg_old"]);
        // Version stamped in both schema_meta and user_version.
        assert_eq!(schema_meta_version(&db).as_deref(), Some(SCHEMA_VERSION.to_string().as_str()));
        {
            let c = db.conn.lock().unwrap();
            let uv: i64 = c.query_row("PRAGMA user_version", [], |r| r.get(0)).unwrap();
            assert_eq!(uv, SCHEMA_VERSION);
        }
        // New indexes created on the migrated DB.
        let indexes = index_names(&db);
        for expected in [
            "idx_messages_session_time_id",
            "idx_events_session_seq",
            "idx_events_session_time",
            "idx_blob_catalog_hash",
            "idx_inbox_session_consumed",
        ] {
            assert!(indexes.iter().any(|n| n == expected), "missing index {expected}: {indexes:?}");
        }
        drop(db);

        // Reopen is idempotent: version/row/indexes/data unchanged.
        let reopened = Db::open(&path).unwrap();
        assert_eq!(schema_meta_version(&reopened).as_deref(), Some(SCHEMA_VERSION.to_string().as_str()));
        assert_eq!(message_ids(&reopened.list_messages("ses_old").unwrap()), ["msg_old"]);
        drop(reopened);
        for suffix in ["", "-wal", "-shm", "-journal"] {
            let _ = std::fs::remove_file(format!("{}{suffix}", path.display()));
        }
    }

    #[test]
    fn session_listing_uses_index_not_scan() {
        let db = Db::in_memory().unwrap();
        // Seed a noisy neighbour session so a scan would be visible/costly.
        for i in 0..200 {
            db.insert_message("ses_other", &sample_message(&format!("msg_other_{i:03}"), i))
                .unwrap();
        }
        for i in 0..20 {
            db.insert_message("ses_target", &sample_message(&format!("msg_t{i:02}"), i))
                .unwrap();
        }
        db.insert_event(Some("ses_other"), "session.other", &serde_json::json!({"n": 1}))
            .unwrap();
        db.insert_event(Some("ses_target"), "session.target", &serde_json::json!({"n": 2}))
            .unwrap();
        db.put_catalog("blob_1", "hashabc", "image/png", 3, None).unwrap();
        db.insert_inbox(&serde_json::json!({"id": "inb_1", "sessionID": "ses_target", "time": {"created": 1}}))
            .unwrap();

        let c = db.conn.lock().unwrap();
        let plan_lines = |sql: &str, param: &str| -> Vec<String> {
            let mut stmt = c.prepare(sql).unwrap();
            let rows = stmt.query_map([param], |r| r.get::<_, String>(3)).unwrap();
            rows.collect::<rusqlite::Result<Vec<_>>>().unwrap()
        };

        // `list_messages` shape: SEARCH via the new index, no SCAN, and no
        // temp B-tree for the `id` tiebreak (G8's verified claim).
        let lines = plan_lines(
            "EXPLAIN QUERY PLAN SELECT id, data_json FROM messages WHERE session_id=?1 ORDER BY time_created, id",
            "ses_target",
        );
        assert!(
            lines
                .iter()
                .any(|l| l.contains("SEARCH messages USING INDEX idx_messages_session_time_id")),
            "messages plan: {lines:?}"
        );
        assert!(!lines.iter().any(|l| l.contains("SCAN messages")), "messages plan: {lines:?}");
        assert!(!lines.iter().any(|l| l.contains("TEMP B-TREE")), "messages plan: {lines:?}");

        // Per-session events: index search on (session_id, seq), no scan.
        let lines = plan_lines(
            "EXPLAIN QUERY PLAN SELECT seq, session_id, type, data_json, time_created FROM events WHERE session_id=?1 ORDER BY seq ASC LIMIT 10",
            "ses_target",
        );
        assert!(
            lines.iter().any(|l| l.contains("SEARCH events USING INDEX idx_events_session_seq")),
            "events plan: {lines:?}"
        );
        assert!(!lines.iter().any(|l| l.contains("SCAN events")), "events plan: {lines:?}");

        // blob_catalog hash lookup (delete_catalog/blob_referenced subqueries).
        let lines = plan_lines("EXPLAIN QUERY PLAN SELECT id FROM blob_catalog WHERE hash=?1", "hashabc");
        assert!(
            lines
                .iter()
                .any(|l| l.contains("SEARCH blob_catalog USING INDEX idx_blob_catalog_hash")),
            "blob_catalog plan: {lines:?}"
        );
        assert!(
            !lines.iter().any(|l| l.contains("SCAN blob_catalog")),
            "blob_catalog plan: {lines:?}"
        );

        // Pending inbox for a session (exact `list_inbox` shape).
        let lines = plan_lines(
            "EXPLAIN QUERY PLAN SELECT id, session_id, kind, payload_json, delivery, time_created FROM inbox_items WHERE session_id = ?1 AND COALESCE(consumed, 0) = 0 ORDER BY time_created ASC, rowid ASC",
            "ses_target",
        );
        assert!(!lines.iter().any(|l| l.contains("SCAN inbox_items")), "inbox plan: {lines:?}");
    }

    #[test]
    fn durable_listing_uses_index_not_temp_btree() {
        fn explain(c: &Connection, sql: &str, params: &[&dyn rusqlite::types::ToSql]) -> Vec<String> {
            let mut stmt = c.prepare(sql).unwrap();
            let rows = stmt.query_map(params, |r| r.get::<_, String>(3)).unwrap();
            rows.collect::<rusqlite::Result<Vec<_>>>().unwrap()
        }
        fn assert_index_plan(lines: &[String], what: &str) {
            assert!(
                lines
                    .iter()
                    .any(|l| l.contains("SEARCH messages USING INDEX idx_messages_session_seq")),
                "{what} plan: {lines:?}"
            );
            assert!(!lines.iter().any(|l| l.contains("SCAN messages")), "{what} plan: {lines:?}");
            assert!(!lines.iter().any(|l| l.contains("TEMP B-TREE")), "{what} plan: {lines:?}");
        }

        let db = Db::in_memory().unwrap();
        // Noisy neighbour first, so global rowids and per-session seqs diverge.
        for i in 0..200 {
            db.insert_message("ses_other", &sample_message(&format!("msg_other_{i:03}"), i))
                .unwrap();
        }
        for i in 0..20 {
            db.insert_message("ses_target", &sample_message(&format!("msg_t{i:02}"), 100 - i))
                .unwrap();
        }

        // Engine-assigned seqs: stored, non-NULL, monotonic per session
        // starting at 1 regardless of the 200 preceding global rowids.
        {
            let c = db.conn.lock().unwrap();
            let mut stmt = c.prepare("SELECT seq FROM messages WHERE session_id=?1 ORDER BY seq").unwrap();
            let seqs: Vec<Option<i64>> = stmt
                .query_map(["ses_target"], |r| r.get(0))
                .unwrap()
                .collect::<rusqlite::Result<Vec<_>>>()
                .unwrap();
            assert_eq!(seqs.len(), 20);
            assert!(seqs.iter().all(|s| s.is_some()), "NULL seqs: {seqs:?}");
            assert_eq!(seqs.first(), Some(&Some(1)));
            assert_eq!(seqs.last(), Some(&Some(20)));
        }
        // Durable order is insertion (seq) order, not time_created order.
        let expected: Vec<String> = (0..20).map(|i| format!("msg_t{i:02}")).collect();
        assert_eq!(
            message_ids(&db.list_messages_durable("ses_target").unwrap()),
            expected.iter().map(String::as_str).collect::<Vec<_>>()
        );

        let c = db.conn.lock().unwrap();
        // Exact `list_messages_durable` shape.
        let lines = explain(
            &c,
            "EXPLAIN QUERY PLAN SELECT data_json FROM messages WHERE session_id=?1 ORDER BY seq NULLS LAST, rowid",
            &[&"ses_target"],
        );
        assert_index_plan(&lines, "durable listing");
        // Exact forward `list_messages_durable_page` shape.
        let none: Option<i64> = None;
        let lines = explain(
            &c,
            "EXPLAIN QUERY PLAN SELECT data_json FROM messages WHERE session_id = ?1 AND (?2 IS NULL OR seq > ?2) AND (?3 IS NULL OR seq < ?3) ORDER BY seq ASC NULLS LAST, rowid LIMIT ?4",
            &[&"ses_target", &none, &none, &3_i64],
        );
        assert_index_plan(&lines, "durable forward page");
        // Exact backward `list_messages_durable_page` shape.
        let lines = explain(
            &c,
            "EXPLAIN QUERY PLAN SELECT data_json FROM messages WHERE session_id = ?1 AND seq < ?2 ORDER BY seq DESC NULLS LAST, rowid DESC LIMIT ?3",
            &[&"ses_target", &10_i64, &3_i64],
        );
        assert_index_plan(&lines, "durable backward page");
    }

    #[test]
    fn durable_listing_orders_prechange_null_seq_rows() {
        let path = std::env::temp_dir().join(format!("opencode-storage-durable-nullseq-{}-{}.db", std::process::id(), now_ms()));
        for suffix in ["", "-wal", "-shm", "-journal"] {
            let _ = std::fs::remove_file(format!("{}{suffix}", path.display()));
        }
        // Simulate a DB last written by the pre-change binary: the `seq`
        // column exists but Rust-written rows carry NULL seq, inserted
        // out of time order (late, early, mid).
        {
            let raw = Connection::open(&path).unwrap();
            raw.execute_batch(
                "CREATE TABLE sessions (id TEXT PRIMARY KEY, title TEXT);
                 CREATE TABLE messages (id TEXT PRIMARY KEY, session_id TEXT NOT NULL, data_json TEXT NOT NULL, time_created INTEGER, seq INTEGER, time_updated INTEGER);
                 CREATE TABLE blobs (hash TEXT PRIMARY KEY, mime TEXT, data BLOB, created INTEGER);
                 INSERT INTO sessions(id, title) VALUES('ses_old', 'old');
                 INSERT INTO messages(id, session_id, data_json, time_created, seq, time_updated)
                   VALUES('msg_late', 'ses_old', '{\"id\":\"msg_late\",\"time\":{\"created\":300}}', 300, NULL, NULL);
                 INSERT INTO messages(id, session_id, data_json, time_created, seq, time_updated)
                   VALUES('msg_early', 'ses_old', '{\"id\":\"msg_early\",\"time\":{\"created\":100}}', 100, NULL, NULL);
                 INSERT INTO messages(id, session_id, data_json, time_created, seq, time_updated)
                   VALUES('msg_mid', 'ses_old', '{\"id\":\"msg_mid\",\"time\":{\"created\":200}}', 200, NULL, NULL);",
            )
            .unwrap();
        }

        let db = Db::open(&path).unwrap();
        // Migration backfilled seq = rowid at open, so the seq-ordered
        // durable listing reproduces the original insertion order.
        assert_eq!(
            message_ids(&db.list_messages_durable("ses_old").unwrap()),
            ["msg_late", "msg_early", "msg_mid"]
        );
        {
            let c = db.conn.lock().unwrap();
            let nulls: i64 = c
                .query_row(
                    "SELECT COUNT(*) FROM messages WHERE session_id=?1 AND seq IS NULL",
                    ["ses_old"],
                    |r| r.get(0),
                )
                .unwrap();
            assert_eq!(nulls, 0, "pre-change NULL seqs backfilled at open");
        }
        // A post-change Rust insert continues after the backfilled seqs.
        db.insert_message("ses_old", &sample_message("msg_new", 400)).unwrap();
        assert_eq!(
            message_ids(&db.list_messages_durable("ses_old").unwrap()),
            ["msg_late", "msg_early", "msg_mid", "msg_new"]
        );
        drop(db);
        for suffix in ["", "-wal", "-shm", "-journal"] {
            let _ = std::fs::remove_file(format!("{}{suffix}", path.display()));
        }
    }

    #[test]
    fn export_import_roundtrip() {
        let source = Db::in_memory().unwrap();
        source.upsert_session(&sample_session("ses_1", 100)).unwrap();
        source.insert_message("ses_1", &sample_message("msg_1", 1)).unwrap();
        source.insert_message("ses_1", &sample_message("msg_2", 2)).unwrap();

        let exported = source.export_session("ses_1").unwrap().expect("session exists");
        assert_eq!(exported["info"]["id"], "ses_1");
        assert_eq!(message_ids(exported["messages"].as_array().unwrap()), ["msg_1", "msg_2"]);

        let target = Db::in_memory().unwrap();
        assert_eq!(target.import_session(&exported).unwrap(), "ses_1");
        let imported_info = target.get_session("ses_1").unwrap().expect("imported session exists");
        // Upstream restamps `time.updated` to the import time; everything
        // else about `info` (including `time.created`) is preserved.
        assert_eq!(imported_info["time"]["created"], 100);
        assert!(imported_info["time"]["updated"].as_i64().unwrap_or_default() > 110);
        assert_eq!(imported_info["location"], serde_json::json!({"directory": "/tmp"}));
        assert_eq!(target.list_messages("ses_1").unwrap(), source.list_messages("ses_1").unwrap());
        let reexported = target.export_session("ses_1").unwrap().expect("imported session exists");
        assert_eq!(reexported["messages"], exported["messages"]);
        assert_eq!(reexported["info"]["id"], exported["info"]["id"]);
    }

    #[test]
    fn import_rejects_existing_session_id() {
        let db = Db::in_memory().unwrap();
        let first = serde_json::json!({
            "info": sample_session("ses_1", 100),
            "messages": [sample_message("msg_1", 1)],
        });
        assert_eq!(db.import_session(&first).unwrap(), "ses_1");

        // Upstream `ImportConflictError` (409): not idempotent. The
        // existing session is left unchanged either way.
        let mut changed_info = sample_session("ses_1", 100);
        changed_info["title"] = serde_json::json!("changed");
        let second = serde_json::json!({
            "info": changed_info,
            "messages": [sample_message("msg_2", 2)],
        });
        let error = db.import_session_typed(&second).unwrap_err();
        assert!(
            matches!(error, ImportError::Conflict { ref session_id } if session_id.as_str() == "ses_1"),
            "{error:?}"
        );
        assert_eq!(error.status_code(), 409);
        // The legacy anyhow signature preserves the typed error for downcast.
        let legacy = db.import_session(&second).unwrap_err();
        assert!(matches!(legacy.downcast_ref::<ImportError>(), Some(ImportError::Conflict { .. })));

        let got = db.get_session("ses_1").unwrap().expect("session exists");
        assert_eq!(got["title"], "hello");
        assert_eq!(message_ids(&db.list_messages("ses_1").unwrap()), ["msg_1"]);
    }

    #[test]
    fn export_missing_and_import_malformed() {
        let db = Db::in_memory().unwrap();
        assert!(db.export_session("missing").unwrap().is_none());

        let payloads = [
            serde_json::json!({}),
            serde_json::json!({"info": null}),
            serde_json::json!({"info": {}}),
            serde_json::json!({"info": {"id": ""}}),
            serde_json::json!({"info": {"id": "ses_1"}, "messages": {}}),
            serde_json::json!({"info": {"id": "ses_1"}, "messages": [{"nope": 1}]}),
            serde_json::json!({
                "info": {"id": "ses_1"},
                "messages": [sample_message("msg_1", 1), sample_message("msg_1", 1)],
            }),
        ];
        for payload in &payloads {
            assert!(db.import_session(payload).is_err(), "expected Err for {payload}");
            // A rejected import never creates the session.
            assert!(db.get_session("ses_1").unwrap().is_none(), "payload {payload} created a session");
        }
    }

    #[test]
    fn import_rejects_message_id_owned_by_another_session() {
        let db = Db::in_memory().unwrap();
        let first = serde_json::json!({
            "info": sample_session("ses_1", 100),
            "messages": [sample_message("msg_1", 1)],
        });
        db.import_session(&first).unwrap();

        let clone = serde_json::json!({
            "info": sample_session("ses_2", 100),
            "messages": [sample_message("msg_1", 1)],
        });
        let error = db.import_session_typed(&clone).unwrap_err();
        assert!(
            matches!(error, ImportError::MessageConflict { ref session_id } if session_id.as_str() == "ses_2"),
            "{error:?}"
        );
        assert_eq!(error.status_code(), 409);
        assert!(db.get_session("ses_2").unwrap().is_none());
        assert_eq!(message_ids(&db.list_messages("ses_1").unwrap()), ["msg_1"]);
    }

    #[test]
    fn import_rejects_repeated_message_ids() {
        let db = Db::in_memory().unwrap();
        let payload = serde_json::json!({
            "info": sample_session("ses_dup", 100),
            "messages": [sample_message("msg_dup", 1), sample_message("msg_dup", 1)],
        });
        let error = db.import_session_typed(&payload).unwrap_err();
        assert!(
            matches!(error, ImportError::MessageConflict { ref session_id } if session_id.as_str() == "ses_dup"),
            "{error:?}"
        );
        assert_eq!(error.status_code(), 409);
        assert!(db.get_session("ses_dup").unwrap().is_none());
    }

    #[test]
    fn import_rejects_invalid_message_without_creating_session() {
        let db = Db::in_memory().unwrap();
        let payload = serde_json::json!({
            "info": sample_session("ses_bad", 100),
            "messages": [{"id": "msg_invalid", "type": "assistant"}],
        });
        let error = db.import_session_typed(&payload).unwrap_err();
        match &error {
            ImportError::Invalid { message } => {
                assert!(message.contains("[\"messages\"][0]"), "pointer in {message}");
            }
            other => panic!("expected Invalid, got {other:?}"),
        }
        assert_eq!(error.status_code(), 400);
        assert!(db.get_session("ses_bad").unwrap().is_none());
    }

    #[test]
    fn import_rejects_missing_and_self_parent() {
        let db = Db::in_memory().unwrap();
        for (id, parent_id) in [("ses_child", "ses_missing"), ("ses_self", "ses_self")] {
            let mut info = sample_session(id, 100);
            info["parentID"] = serde_json::json!(parent_id);
            let payload = serde_json::json!({"info": info, "messages": []});
            let error = db.import_session_typed(&payload).unwrap_err();
            match &error {
                ImportError::ParentNotFound { parent_id: got } => assert_eq!(got, parent_id, "for {id}"),
                other => panic!("expected ParentNotFound for {id}, got {other:?}"),
            }
            assert_eq!(error.status_code(), 404);
            assert!(db.get_session(id).unwrap().is_none(), "{id} was created");
        }
    }

    #[test]
    fn import_preserves_existing_parent() {
        let db = Db::in_memory().unwrap();
        db.upsert_session(&sample_session("ses_parent", 100)).unwrap();
        let mut info = sample_session("ses_child", 100);
        info["parentID"] = serde_json::json!("ses_parent");
        let payload = serde_json::json!({"info": info, "messages": []});
        assert_eq!(db.import_session_typed(&payload).unwrap(), "ses_child");
        let got = db.get_session("ses_child").unwrap().expect("child exists");
        assert_eq!(got["parentID"], "ses_parent");
    }

    #[test]
    fn import_upgrades_legacy_messages() {
        let db = Db::in_memory().unwrap();
        // Exact payload from upstream session-import.test.ts (pre-v2.1).
        let payload = serde_json::json!({
            "info": sample_session("ses_legacy", 100),
            "messages": [
                {
                    "id": "msg_legacy", "type": "assistant", "agent": "build",
                    "model": {"providerID": "anthropic", "id": "claude"},
                    "providerState": {"finish": "kept"},
                    "content": [
                        {"type": "text", "text": "Answer", "state": {"signature": "text"}},
                        {"type": "reasoning", "text": "Thinking", "state": {"signature": "reasoning"}},
                        {
                            "type": "tool", "id": "call", "name": "web_search", "executed": true,
                            "providerState": {"call": "kept"}, "providerResultState": {"result": "kept"},
                            "state": {"status": "completed", "input": {}, "content": [{"type": "text", "text": "Found"}]},
                            "time": {"created": 1, "ran": 1, "completed": 2},
                        },
                    ],
                    "time": {"created": 1, "completed": 2},
                },
                {
                    "id": "msg_compaction", "type": "compaction", "status": "completed", "reason": "manual",
                    "summary": "Summary", "recent": "[User]: kept",
                    "providerState": {"compaction": "kept"}, "time": {"created": 3},
                },
                {"id": "msg_moved", "type": "location-switched", "location": {"directory": "/moved"}, "time": {"created": 4}},
            ],
        });
        assert_eq!(db.import_session_typed(&payload).unwrap(), "ses_legacy");
        let messages = db.list_messages("ses_legacy").unwrap();
        assert_eq!(messages.len(), 3);
        assert_eq!(messages[0]["native"], serde_json::json!({"finish": "kept"}));
        assert!(messages[0].get("providerState").is_none());
        assert_eq!(messages[0]["content"][0]["native"], serde_json::json!({"signature": "text"}));
        assert_eq!(messages[0]["content"][1]["native"], serde_json::json!({"signature": "reasoning"}));
        assert_eq!(
            messages[0]["content"][2]["native"],
            serde_json::json!({"call": "kept", "result": "kept"})
        );
        assert!(messages[0]["content"][2].get("providerState").is_none());
        assert!(messages[0]["content"][2].get("providerResultState").is_none());
        assert_eq!(messages[0]["content"][2]["state"]["status"], "completed");
        assert_eq!(messages[1]["native"], serde_json::json!({"compaction": "kept"}));
        assert_eq!(messages[1]["metadata"], serde_json::json!({"recent": "[User]: kept"}));
        assert!(messages[1].get("recent").is_none());
        assert_eq!(messages[2]["location"], serde_json::json!({"directory": "/moved"}));
    }

    #[test]
    fn import_drops_unsettled_and_conflicts_only_on_settled() {
        let db = Db::in_memory().unwrap();
        let first = serde_json::json!({
            "info": sample_session("ses_a", 100),
            "messages": [sample_message("msg_taken", 1)],
        });
        db.import_session_typed(&first).unwrap();

        let pending = |id: &str| {
            serde_json::json!({
                "id": id, "type": "assistant", "agent": "build",
                "model": {"id": "m1", "providerID": "p1"}, "content": [], "time": {"created": 1},
            })
        };
        let done = serde_json::json!({
            "id": "msg_done", "type": "assistant", "agent": "build",
            "model": {"id": "m1", "providerID": "p1"},
            "content": [{"type": "text", "text": "hi"}], "time": {"created": 2, "completed": 3},
        });
        // Unsettled copies of a taken id / a repeated own id are dropped
        // before conflict checks, so they neither conflict nor store.
        let second = serde_json::json!({
            "info": sample_session("ses_b", 100),
            "messages": [pending("msg_taken"), pending("msg_pending"), pending("msg_pending"), done],
        });
        assert_eq!(db.import_session_typed(&second).unwrap(), "ses_b");
        assert_eq!(message_ids(&db.list_messages("ses_b").unwrap()), ["msg_done"]);
        assert_eq!(message_ids(&db.list_messages("ses_a").unwrap()), ["msg_taken"]);

        // Export applies the same settled filter to directly stored rows.
        db.insert_message("ses_b", &pending("msg_live")).unwrap();
        let exported = db.export_session("ses_b").unwrap().expect("session exists");
        assert_eq!(message_ids(exported["messages"].as_array().unwrap()), ["msg_done"]);
    }

    #[test]
    fn import_location_override() {
        let db = Db::in_memory().unwrap();
        let payload = serde_json::json!({"info": sample_session("ses_loc", 100), "messages": []});
        db.import_session_at(&payload, Some(&serde_json::json!({"directory": "/moved"})))
            .unwrap();
        let got = db.get_session("ses_loc").unwrap().expect("session exists");
        assert_eq!(got["location"], serde_json::json!({"directory": "/moved"}));
        assert_eq!(got["directory"], "/moved");

        let other = serde_json::json!({"info": sample_session("ses_loc2", 100), "messages": []});
        let error = db.import_session_at(&other, Some(&serde_json::json!({"nope": 1}))).unwrap_err();
        assert!(matches!(error, ImportError::Invalid { .. }), "{error:?}");
        assert!(db.get_session("ses_loc2").unwrap().is_none());
    }

    #[test]
    fn export_sanitized_redacts_text_and_metadata() {
        let db = Db::in_memory().unwrap();
        let mut info = sample_session("ses_1", 100);
        info["metadata"] = serde_json::json!({"secret": "meta"});
        db.upsert_session(&info).unwrap();
        db.insert_message(
            "ses_1",
            &serde_json::json!({
                "id": "msg_1", "type": "user", "text": "hello secret", "metadata": {"k": "v"},
                "files": [{"name": "a.txt", "data": "payload", "source": {"type": "url", "url": "https://x"}}],
                "time": {"created": 1},
            }),
        )
        .unwrap();
        db.insert_message(
            "ses_1",
            &serde_json::json!({
                "id": "msg_2", "type": "assistant", "agent": "build",
                "model": {"id": "m1", "providerID": "p1"},
                "content": [
                    {"type": "text", "text": "answer", "native": {"signature": "s"}},
                    {"type": "reasoning", "text": "thinking"},
                    {"type": "tool", "id": "call", "name": "web_search", "native": {"call": "kept"},
                     "state": {"status": "completed", "input": {"q": "secret"}, "content": [{"type": "text", "text": "found"}]}},
                ],
                "time": {"created": 2, "completed": 3},
            }),
        )
        .unwrap();
        db.insert_message(
            "ses_1",
            &serde_json::json!({
                "id": "msg_3", "type": "compaction", "status": "completed", "reason": "manual",
                "summary": "secret summary", "native": {"x": 1}, "metadata": {"k": "v"}, "time": {"created": 4},
            }),
        )
        .unwrap();
        db.insert_message(
            "ses_1",
            &serde_json::json!({"id": "msg_blank", "type": "user", "text": "   ", "time": {"created": 5}}),
        )
        .unwrap();

        // sanitize=false is exactly export_session, stored data untouched.
        let plain = db.export_session_sanitized("ses_1", false).unwrap().expect("session exists");
        assert_eq!(plain, db.export_session("ses_1").unwrap().expect("session exists"));
        assert_eq!(plain["messages"][0]["text"], "hello secret");

        let out = db.export_session_sanitized("ses_1", true).unwrap().expect("session exists");
        assert_eq!(out["info"]["title"], "[redacted:session-title:ses_1]");
        assert_eq!(
            out["info"]["location"],
            serde_json::json!({"directory": "/[redacted:session-directory:ses_1]"})
        );
        assert_eq!(out["info"]["metadata"], serde_json::json!({"redacted": "session-metadata:ses_1"}));
        let msgs = out["messages"].as_array().unwrap();
        assert_eq!(msgs.len(), 4);
        assert_eq!(msgs[0]["text"], "[redacted:text:msg_1]");
        assert_eq!(msgs[0]["metadata"], serde_json::json!({"redacted": "message-metadata:msg_1"}));
        assert_eq!(msgs[0]["files"][0]["data"], "");
        assert_eq!(msgs[0]["files"][0]["source"], serde_json::json!({"type": "inline"}));
        assert_eq!(msgs[0]["files"][0]["name"], "[redacted:file-name:0]");
        assert_eq!(msgs[1]["content"][0]["text"], "[redacted:text:msg_2]");
        assert_eq!(
            msgs[1]["content"][0]["native"],
            serde_json::json!({"redacted": "text-native:msg_2"})
        );
        assert_eq!(msgs[1]["content"][1]["text"], "[redacted:reasoning:msg_2]");
        assert!(msgs[1]["content"][1].get("native").is_none());
        assert_eq!(
            msgs[1]["content"][2]["native"],
            serde_json::json!({"redacted": "tool-native:msg_2"})
        );
        assert_eq!(
            msgs[1]["content"][2]["state"]["input"],
            serde_json::json!({"redacted": "tool-input:msg_2"})
        );
        assert_eq!(msgs[1]["content"][2]["state"]["content"][0]["text"], "[redacted:tool-output:msg_2]");
        assert_eq!(msgs[2]["summary"], "[redacted:compaction-summary:msg_3]");
        assert_eq!(msgs[2]["native"], serde_json::json!({"redacted": "compaction-native:msg_3"}));
        // Whitespace-only text passes through unchanged (upstream `redact`).
        assert_eq!(msgs[3]["text"], "   ");

        // Redaction happens on the exported copy only.
        assert_eq!(db.export_session("ses_1").unwrap().expect("session exists"), plain);
        assert!(db.export_session_sanitized("missing", true).unwrap().is_none());
    }

    #[test]
    fn inbox_roundtrip() {
        let db = Db::in_memory().unwrap();
        db.insert_inbox(&serde_json::json!({
            "id": "inbox_2", "sessionID": "ses_1", "type": "compaction",
            "payload": {"summary": "s"}, "delivery": "queue", "time": {"created": 200},
        }))
        .unwrap();
        db.insert_inbox(&serde_json::json!({
            "id": "inbox_1", "sessionID": "ses_1", "type": "user",
            "payload": {"text": "hi"}, "delivery": "steer", "time": {"created": 100},
        }))
        .unwrap();
        db.insert_inbox(&serde_json::json!({
            "id": "inbox_other", "sessionID": "ses_2", "type": "user",
            "payload": {"text": "other"}, "delivery": "steer", "time": {"created": 50},
        }))
        .unwrap();

        // Pending only, oldest first, in the wire shape session.rs expects
        // (`type` is the stored `kind`).
        assert_eq!(
            db.list_inbox("ses_1").unwrap(),
            vec![
                serde_json::json!({
                    "id": "inbox_1", "sessionID": "ses_1", "type": "user",
                    "payload": {"text": "hi"}, "delivery": "steer", "time": {"created": 100},
                }),
                serde_json::json!({
                    "id": "inbox_2", "sessionID": "ses_1", "type": "compaction",
                    "payload": {"summary": "s"}, "delivery": "queue", "time": {"created": 200},
                }),
            ]
        );
        assert_eq!(db.list_inbox("ses_2").unwrap().len(), 1);
        assert!(db.list_inbox("missing").unwrap().is_empty());

        // Consumed items leave the pending list; unknown ids are no-ops.
        db.mark_inbox_consumed("inbox_1").unwrap();
        db.mark_inbox_consumed("inbox_missing").unwrap();
        let listed = db.list_inbox("ses_1").unwrap();
        assert_eq!(listed.len(), 1);
        assert_eq!(listed[0]["id"], "inbox_2");

        assert!(db.delete_inbox("inbox_2").unwrap());
        assert!(!db.delete_inbox("inbox_2").unwrap());
        assert!(db.list_inbox("ses_1").unwrap().is_empty());
        assert_eq!(db.list_inbox("ses_2").unwrap().len(), 1);

        // Delivery patch updates the stored row in place; unknown ids
        // are a no-op. Per-session delete clears only that session.
        db.insert_inbox(&serde_json::json!({
            "id": "inbox_patch", "sessionID": "ses_1", "type": "user",
            "payload": {"text": "patch me"}, "delivery": "queue", "time": {"created": 300},
        }))
        .unwrap();
        db.set_inbox_delivery("inbox_patch", "steer").unwrap();
        db.set_inbox_delivery("inbox_missing", "steer").unwrap();
        let listed = db.list_inbox("ses_1").unwrap();
        assert_eq!(listed.len(), 1);
        assert_eq!(listed[0]["delivery"], "steer");
        db.delete_inbox_for_session("ses_1").unwrap();
        assert!(db.list_inbox("ses_1").unwrap().is_empty());
        assert_eq!(db.list_inbox("ses_2").unwrap().len(), 1);

        // `id` and `sessionID` are required.
        assert!(db.insert_inbox(&serde_json::json!({"sessionID": "ses_1"})).is_err());
        assert!(db.insert_inbox(&serde_json::json!({"id": "inbox_x"})).is_err());
    }

    #[test]
    fn delete_session_cascades_dependents() {
        let db = Db::in_memory().unwrap();
        db.upsert_session(&sample_session("ses_1", 100)).unwrap();
        db.upsert_session(&sample_session("ses_2", 200)).unwrap();
        for (ses, msg) in [("ses_1", "msg_1"), ("ses_2", "msg_2")] {
            db.insert_message(ses, &serde_json::json!({"id": msg, "text": "hi", "time": {"created": 1}}))
                .unwrap();
            db.insert_inbox(&serde_json::json!({
                "id": format!("inbox_{ses}"), "sessionID": ses, "type": "user",
                "payload": {"text": "pending"}, "delivery": "steer", "time": {"created": 1},
            }))
            .unwrap();
            db.insert_event(Some(ses), "session.created", &serde_json::json!({"a": 1})).unwrap();
            db.add_ref("blob_shared", ses, msg).unwrap();
        }

        db.delete_session("ses_1").unwrap();

        // Session row and every dependent row for ses_1 are gone...
        assert!(db.get_session("ses_1").unwrap().is_none());
        assert!(db.list_messages("ses_1").unwrap().is_empty());
        assert!(db.list_inbox("ses_1").unwrap().is_empty());
        assert!(db.list_events_for_session("ses_1", 10).unwrap().is_empty());
        let refs = db.refs_for_blob("blob_shared").unwrap();
        assert_eq!(refs.len(), 1);
        assert_eq!(refs[0]["sessionID"], "ses_2");
        // ...while ses_2 is untouched.
        assert!(db.get_session("ses_2").unwrap().is_some());
        assert_eq!(db.list_messages("ses_2").unwrap().len(), 1);
        assert_eq!(db.list_inbox("ses_2").unwrap().len(), 1);
        assert_eq!(db.list_events_for_session("ses_2", 10).unwrap().len(), 1);
    }

    #[test]
    fn revert_roundtrip() {
        let db = Db::in_memory().unwrap();
        db.upsert_session(&sample_session("ses_1", 100)).unwrap();
        // No revert stored yet: the `session_from_row` shape omits the key.
        assert!(db.get_session("ses_1").unwrap().expect("session exists").get("revert").is_none());

        let revert = serde_json::json!({
            "messageID": "msg_1", "snapshot": "snap1",
            "files": [{"file": "a.txt", "patch": "p"}],
        });
        db.set_revert("ses_1", Some(&revert)).unwrap();
        let got = db.get_session("ses_1").unwrap().expect("session exists");
        assert_eq!(got["revert"], revert);
        // Same `session_from_row` shape via list and export.
        assert_eq!(db.list_sessions().unwrap()[0]["revert"], revert);
        assert_eq!(
            db.export_session("ses_1").unwrap().expect("session exists")["info"]["revert"],
            revert
        );

        // A plain upsert without `revert` preserves the stored state; an
        // upsert carrying `revert` replaces it.
        db.upsert_session(&sample_session("ses_1", 100)).unwrap();
        assert_eq!(db.get_session("ses_1").unwrap().expect("session exists")["revert"], revert);
        let mut with_revert = sample_session("ses_1", 100);
        with_revert["revert"] = serde_json::json!({"messageID": "msg_2"});
        db.upsert_session(&with_revert).unwrap();
        assert_eq!(
            db.get_session("ses_1").unwrap().expect("session exists")["revert"],
            serde_json::json!({"messageID": "msg_2"})
        );

        // Clearing (None or null) drops the key entirely again.
        db.set_revert("ses_1", Some(&revert)).unwrap();
        db.set_revert("ses_1", None).unwrap();
        assert!(db.get_session("ses_1").unwrap().expect("session exists").get("revert").is_none());
        db.set_revert("ses_1", Some(&revert)).unwrap();
        let null = Value::Null;
        db.set_revert("ses_1", Some(&null)).unwrap();
        assert!(db.get_session("ses_1").unwrap().expect("session exists").get("revert").is_none());
    }

    #[test]
    fn open_migrates_pre_revert_schema() {
        let path = std::env::temp_dir().join(format!("opencode-storage-migration-{}-{}.db", std::process::id(), now_ms()));
        for suffix in ["", "-wal", "-shm", "-journal"] {
            let _ = std::fs::remove_file(format!("{}{suffix}", path.display()));
        }
        // A pre-`revert_json`/`inbox_items` database, as created by an
        // older binary.
        {
            let conn = Connection::open(&path).unwrap();
            conn.execute_batch(
                "CREATE TABLE sessions (id TEXT PRIMARY KEY, project_id TEXT, directory TEXT, \
                 agent TEXT, model_json TEXT, title TEXT, cost REAL DEFAULT 0, \
                 tokens_json TEXT DEFAULT '{}', time_created INTEGER, time_updated INTEGER, parent_id TEXT); \
                 INSERT INTO sessions(id, title, time_created, time_updated) VALUES('ses_1', 'old', 100, 110);",
            )
            .unwrap();
        }

        let db = Db::open(&path).unwrap();
        let revert = serde_json::json!({"messageID": "msg_1"});
        db.set_revert("ses_1", Some(&revert)).unwrap();
        assert_eq!(db.get_session("ses_1").unwrap().expect("migrated session")["revert"], revert);
        db.insert_inbox(&serde_json::json!({
            "id": "inbox_1", "sessionID": "ses_1", "type": "user",
            "payload": {"text": "hi"}, "delivery": "steer", "time": {"created": 100},
        }))
        .unwrap();
        assert_eq!(db.list_inbox("ses_1").unwrap().len(), 1);
        drop(db);
        for suffix in ["", "-wal", "-shm", "-journal"] {
            let _ = std::fs::remove_file(format!("{}{suffix}", path.display()));
        }
    }

    #[test]
    fn session_stats_empty_and_unknown_are_zeroed() {
        let db = Db::in_memory().unwrap();
        for id in ["missing", "ses_empty"] {
            if id == "ses_empty" {
                db.upsert_session(&sample_session(id, 100)).unwrap();
            }
            let stats = db.session_stats(id).unwrap();
            assert_eq!(stats["sessionID"], id);
            assert_eq!(stats["totalMessages"], 0);
            assert_eq!(stats["byType"], serde_json::json!({}));
            assert_eq!(stats["byRole"], serde_json::json!({}));
            assert_eq!(stats["tokens"], serde_json::json!({"input": 0, "output": 0, "reasoning": 0}));
            assert_eq!(stats["cost"].as_f64(), Some(0.0));
            assert!(stats["firstAt"].is_null());
            assert!(stats["lastAt"].is_null());
        }
    }

    #[test]
    fn session_stats_aggregates_durable_messages() {
        let db = Db::in_memory().unwrap();
        // Inserted out of time order on purpose: first/last are min/max
        // `time.created`, not first/last inserted. Role-only and typeless
        // messages fall back to `role` / `"unknown"` for `byType`.
        db.insert_message(
            "ses_1",
            &serde_json::json!({
                "id": "msg_a1", "type": "assistant", "role": "assistant",
                "tokens": {"input": 10, "output": 20, "reasoning": 3}, "cost": 0.5,
                "time": {"created": 300},
            }),
        )
        .unwrap();
        db.insert_message(
            "ses_1",
            &serde_json::json!({
                "id": "msg_u1", "type": "user", "role": "user",
                "tokens": {"input": 999, "output": 999, "reasoning": 999},
                "time": {"created": 100},
            }),
        )
        .unwrap();
        db.insert_message(
            "ses_1",
            &serde_json::json!({
                "id": "msg_a2", "type": "assistant",
                "tokens": {"input": -5, "output": 2, "reasoning": 4}, "cost": 0.25,
                "time": {"created": 200},
            }),
        )
        .unwrap();
        db.insert_message(
            "ses_1",
            &serde_json::json!({
                "id": "msg_t1", "role": "tool",
                "tokens": {"input": 888, "output": 888, "reasoning": 888},
                "time": {"created": 400},
            }),
        )
        .unwrap();
        db.insert_message("ses_1", &serde_json::json!({"id": "msg_x1", "time": {"created": 50}}))
            .unwrap();
        db.insert_message("ses_1", &serde_json::json!({"id": "msg_s1", "type": "system", "text": "sys"}))
            .unwrap();
        // Another session never leaks into ses_1 stats.
        db.insert_message(
            "ses_2",
            &serde_json::json!({
                "id": "msg_other", "type": "assistant", "role": "assistant",
                "tokens": {"input": 1000, "output": 1000, "reasoning": 1000}, "cost": 9.0,
                "time": {"created": 1},
            }),
        )
        .unwrap();

        let stats = db.session_stats("ses_1").unwrap();
        assert_eq!(stats["sessionID"], "ses_1");
        assert_eq!(stats["totalMessages"], 6);
        assert_eq!(
            stats["byType"],
            serde_json::json!({"assistant": 2, "system": 1, "tool": 1, "unknown": 1, "user": 1})
        );
        assert_eq!(
            stats["byRole"],
            serde_json::json!({"assistant": 2, "system": 1, "tool": 1, "unknown": 1, "user": 1})
        );
        // Assistant-only token sums; negative `input` on msg_a2 counts as
        // 0, and the user/tool token decoys are ignored.
        assert_eq!(stats["tokens"], serde_json::json!({"input": 10, "output": 22, "reasoning": 7}));
        assert_eq!(stats["cost"].as_f64(), Some(0.75));
        assert_eq!(stats["firstAt"], 50);
        assert_eq!(stats["lastAt"], 400);

        let other = db.session_stats("ses_2").unwrap();
        assert_eq!(other["totalMessages"], 1);
        assert_eq!(
            other["tokens"],
            serde_json::json!({"input": 1000, "output": 1000, "reasoning": 1000})
        );
        assert_eq!(other["cost"].as_f64(), Some(9.0));
        assert_eq!(other["firstAt"], 1);
        assert_eq!(other["lastAt"], 1);
    }

    #[test]
    fn list_events_for_session_filters_by_session() {
        let db = Db::in_memory().unwrap();
        let seq1 = db
            .insert_event(Some("ses_1"), "session.created", &serde_json::json!({"a": 1}))
            .unwrap();
        let seq2 = db
            .insert_event(Some("ses_2"), "session.created", &serde_json::json!({"a": 2}))
            .unwrap();
        db.insert_event(None, "global", &serde_json::json!({"g": 1})).unwrap();
        let seq4 = db
            .insert_event(Some("ses_1"), "session.updated", &serde_json::json!({"b": 2}))
            .unwrap();

        let events = db.list_events_for_session("ses_1", 10).unwrap();
        assert_eq!(events.len(), 2);
        assert_eq!(events[0]["seq"].as_i64(), Some(seq1));
        assert_eq!(events[0]["sessionID"], "ses_1");
        assert_eq!(events[0]["type"], "session.created");
        assert_eq!(events[0]["data"], serde_json::json!({"a": 1}));
        assert_eq!(events[1]["seq"].as_i64(), Some(seq4));
        assert_eq!(events[1]["type"], "session.updated");
        assert_eq!(events[1]["data"], serde_json::json!({"b": 2}));
        // Exactly the ses_1 subset of the global log, in the same shape.
        let global: Vec<Value> = db
            .list_events(0, 10)
            .unwrap()
            .into_iter()
            .filter(|e| e["sessionID"] == "ses_1")
            .collect();
        assert_eq!(events, global);
        assert!(global.iter().all(|e| e["seq"].as_i64() != Some(seq2)));

        // Limit caps the page; 0 and an unknown session are empty.
        assert_eq!(db.list_events_for_session("ses_1", 1).unwrap().len(), 1);
        assert!(db.list_events_for_session("ses_1", 0).unwrap().is_empty());
        assert!(db.list_events_for_session("missing", 10).unwrap().is_empty());
        assert_eq!(db.list_events_for_session("ses_2", 10).unwrap().len(), 1);
    }

    #[test]
    fn sha256_hex_vectors() {
        assert_eq!(sha256_hex(b""), "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855");
        assert_eq!(
            sha256_hex(b"abc"),
            "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
        );
        // 56 bytes: padding spills into a second block.
        assert_eq!(
            sha256_hex(b"abcdbcdecdefdefgefghfghighijhijkijkljklmklmnlmnomnopnopq"),
            "248d6a61d20638b8e5c026930c3e6039a33ce45964ff2167f6ecedd419db06c1"
        );
        assert_eq!(
            sha256_hex(&vec![b'a'; 1_000_000]),
            "cdc76e5c9914fb9281a1c7e284d73e67f1809a48a497200e046d39ccc7112cd0"
        );
        let digest = sha256_hex(b"hello");
        assert_eq!(digest.len(), 64);
        assert!(digest.bytes().all(|b| b.is_ascii_hexdigit() && !b.is_ascii_uppercase()));
    }

    #[test]
    fn blob_roundtrip() {
        let db = Db::in_memory().unwrap();
        assert!(db.get_blob("missing").unwrap().is_none());
        assert!(!db.delete_blob("missing").unwrap());
        assert!(db.list_blob_hashes().unwrap().is_empty());

        let hash_a = sha256_hex(b"hello");
        let hash_b = sha256_hex(b"");
        db.put_blob(&hash_a, &[0, 159, 255], "image/png").unwrap();
        db.put_blob(&hash_b, b"", "application/octet-stream").unwrap();
        assert_eq!(db.get_blob(&hash_a).unwrap(), Some((vec![0, 159, 255], "image/png".to_string())));
        // An empty blob is stored, distinct from absent.
        assert_eq!(
            db.get_blob(&hash_b).unwrap(),
            Some((Vec::new(), "application/octet-stream".to_string()))
        );

        let mut listed = db.list_blob_hashes().unwrap();
        listed.sort();
        let mut expected = vec![hash_a.clone(), hash_b.clone()];
        expected.sort();
        assert_eq!(listed, expected);

        // Re-put replaces bytes/mime under the same hash, with no duplicate row.
        db.put_blob(&hash_a, b"bye", "text/plain").unwrap();
        assert_eq!(db.get_blob(&hash_a).unwrap(), Some((b"bye".to_vec(), "text/plain".to_string())));
        assert_eq!(db.list_blob_hashes().unwrap().len(), 2);

        assert!(db.delete_blob(&hash_a).unwrap());
        assert!(!db.delete_blob(&hash_a).unwrap());
        assert!(db.get_blob(&hash_a).unwrap().is_none());
        assert_eq!(db.list_blob_hashes().unwrap(), vec![hash_b]);
    }

    #[test]
    fn blob_len_and_mime_metadata_reads_without_bytes() {
        let db = Db::in_memory().unwrap();
        // Absent row: None, distinct from a stored empty blob.
        assert_eq!(db.get_blob_len_and_mime("missing").unwrap(), None);

        let hash = sha256_hex(b"metadata-bytes");
        db.put_blob(&hash, b"metadata-bytes", "image/png").unwrap();
        assert_eq!(db.get_blob_len_and_mime(&hash).unwrap(), Some((14, Some("image/png".to_string()))));
        // Length tracks the BLOB byte length, not characters.
        let binary_hash = sha256_hex(&[0, 159, 255]);
        db.put_blob(&binary_hash, &[0, 159, 255], "application/octet-stream").unwrap();
        assert_eq!(
            db.get_blob_len_and_mime(&binary_hash).unwrap(),
            Some((3, Some("application/octet-stream".to_string())))
        );

        // Empty blob: length 0 with its mime, still present.
        let empty_hash = sha256_hex(b"");
        db.put_blob(&empty_hash, b"", "text/plain").unwrap();
        assert_eq!(
            db.get_blob_len_and_mime(&empty_hash).unwrap(),
            Some((0, Some("text/plain".to_string())))
        );

        // INSERT OR REPLACE updates both length and mime.
        db.put_blob(&hash, b"x", "text/plain").unwrap();
        assert_eq!(db.get_blob_len_and_mime(&hash).unwrap(), Some((1, Some("text/plain".to_string()))));

        db.delete_blob(&hash).unwrap();
        assert_eq!(db.get_blob_len_and_mime(&hash).unwrap(), None);
    }

    #[test]
    fn video_job_record_roundtrip() {
        let db = Db::in_memory().unwrap();
        assert!(db.get_video_job("video_missing").unwrap().is_none());
        let running = serde_json::json!({"id": "video_1", "status": "running", "fakeProvider": true});
        db.put_video_job(&running).unwrap();
        assert_eq!(db.get_video_job("video_1").unwrap(), Some(running));
        let completed = serde_json::json!({"id": "video_1", "status": "completed", "fakeProvider": true, "blobs": [{"id": "blob_x"}]});
        db.put_video_job(&completed).unwrap();
        assert_eq!(db.get_video_job("video_1").unwrap(), Some(completed));
        db.delete_video_job("video_1").unwrap();
        assert!(db.get_video_job("video_1").unwrap().is_none());
    }

    #[test]
    fn blob_catalog_roundtrip() {
        let db = Db::in_memory().unwrap();
        assert!(db.get_catalog("blob_missing").unwrap().is_none());
        assert!(db.list_catalog().unwrap().is_empty());
        assert!(!db.patch_catalog("blob_missing", Some(&serde_json::json!({"x": 1}))).unwrap());
        assert_eq!(db.delete_catalog("blob_missing").unwrap(), None);
        assert_eq!(db.refcount("blob_missing").unwrap(), 0);
        assert!(db.refs_for_blob("blob_missing").unwrap().is_empty());

        let hash_a = sha256_hex(b"hello");
        let hash_b = sha256_hex(b"");
        db.put_catalog(
            "blob_aaaaaaaaaaaaaaaaaaaaaaaaaa",
            &hash_a,
            "image/png",
            3,
            Some(&serde_json::json!({"starred": true})),
        )
        .unwrap();
        db.put_catalog("blob_bbbbbbbbbbbbbbbbbbbbbbbbbb", &hash_b, "text/plain", 0, None)
            .unwrap();

        let a = db.get_catalog("blob_aaaaaaaaaaaaaaaaaaaaaaaaaa").unwrap().unwrap();
        assert_eq!(a["id"], "blob_aaaaaaaaaaaaaaaaaaaaaaaaaa");
        assert_eq!(a["hash"], hash_a);
        assert_eq!(a["mime"], "image/png");
        assert_eq!(a["size"], 3);
        assert!(a["time"]["created"].as_i64().is_some_and(|t| t > 0));
        assert_eq!(a["metadata"], serde_json::json!({"starred": true}));

        // No metadata stored -> key omitted entirely.
        let b = db.get_catalog("blob_bbbbbbbbbbbbbbbbbbbbbbbbbb").unwrap().unwrap();
        assert_eq!(b["hash"], hash_b);
        assert_eq!(b["size"], 0);
        assert!(b.get("metadata").is_none());
        assert!(b.get("metadata_json").is_none());

        // Oldest first (insertion order, even within one millisecond).
        let listed = db.list_catalog().unwrap();
        let ids: Vec<&str> = listed.iter().filter_map(|v| v["id"].as_str()).collect();
        assert_eq!(ids, vec!["blob_aaaaaaaaaaaaaaaaaaaaaaaaaa", "blob_bbbbbbbbbbbbbbbbbbbbbbbbbb"]);

        // Patch replaces metadata, preserves created; None clears it.
        let created = a["time"]["created"].clone();
        assert!(
            db.patch_catalog("blob_aaaaaaaaaaaaaaaaaaaaaaaaaa", Some(&serde_json::json!({"note": "hi"})),)
                .unwrap()
        );
        let patched = db.get_catalog("blob_aaaaaaaaaaaaaaaaaaaaaaaaaa").unwrap().unwrap();
        assert_eq!(patched["metadata"], serde_json::json!({"note": "hi"}));
        assert_eq!(patched["time"]["created"], created);
        assert_eq!(patched["size"], 3);
        assert!(db.patch_catalog("blob_aaaaaaaaaaaaaaaaaaaaaaaaaa", None).unwrap());
        let cleared = db.get_catalog("blob_aaaaaaaaaaaaaaaaaaaaaaaaaa").unwrap().unwrap();
        assert!(cleared.get("metadata").is_none());

        // Refs: PK-triple insert is idempotent, counts and listing follow.
        db.add_ref("blob_aaaaaaaaaaaaaaaaaaaaaaaaaa", "ses_1", "msg_1").unwrap();
        db.add_ref("blob_aaaaaaaaaaaaaaaaaaaaaaaaaa", "ses_1", "msg_2").unwrap();
        db.add_ref("blob_aaaaaaaaaaaaaaaaaaaaaaaaaa", "ses_1", "msg_1").unwrap();
        db.add_ref("blob_bbbbbbbbbbbbbbbbbbbbbbbbbb", "ses_1", "msg_1").unwrap();
        assert_eq!(db.refcount("blob_aaaaaaaaaaaaaaaaaaaaaaaaaa").unwrap(), 2);
        assert_eq!(db.refcount("blob_bbbbbbbbbbbbbbbbbbbbbbbbbb").unwrap(), 1);
        let refs = db.refs_for_blob("blob_aaaaaaaaaaaaaaaaaaaaaaaaaa").unwrap();
        assert_eq!(refs.len(), 2);
        assert_eq!(refs[0]["blobID"], "blob_aaaaaaaaaaaaaaaaaaaaaaaaaa");
        assert_eq!(refs[0]["sessionID"], "ses_1");
        assert_eq!(refs[0]["messageID"], "msg_1");
        assert_eq!(refs[1]["messageID"], "msg_2");
    }

    #[test]
    fn blob_catalog_delete_refcount() {
        let db = Db::in_memory().unwrap();
        let hash = sha256_hex(b"shared-bytes");
        // Two catalog rows share one bytes row (same hash).
        db.put_catalog("blob_11111111111111111111111111", &hash, "video/mp4", 12, None)
            .unwrap();
        db.put_catalog("blob_22222222222222222222222222", &hash, "video/mp4", 12, None)
            .unwrap();
        db.add_ref("blob_11111111111111111111111111", "ses_1", "msg_1").unwrap();
        db.add_ref("blob_11111111111111111111111111", "ses_1", "msg_2").unwrap();
        assert_eq!(db.refcount("blob_11111111111111111111111111").unwrap(), 2);

        // Deleting the first row removes its row + refs (refcount drops to
        // 0) but returns no hash: the second catalog row still names it.
        assert_eq!(db.delete_catalog("blob_11111111111111111111111111").unwrap(), None);
        assert!(db.get_catalog("blob_11111111111111111111111111").unwrap().is_none());
        assert_eq!(db.refcount("blob_11111111111111111111111111").unwrap(), 0);
        assert!(db.refs_for_blob("blob_11111111111111111111111111").unwrap().is_empty());
        assert!(db.get_catalog("blob_22222222222222222222222222").unwrap().is_some());

        db.put_blob(&hash, b"shared-bytes", "video/mp4").unwrap();
        db.delete_catalog("blob_11111111111111111111111111").unwrap();
        assert!(
            db.get_blob(&hash).unwrap().is_some(),
            "shared bytes remain while catalog row survives"
        );

        // Deleting the last row naming the hash atomically drops the shared
        // `blobs` row inside the same transaction.
        assert_eq!(db.delete_catalog("blob_22222222222222222222222222").unwrap(), Some(hash.clone()));
        assert!(db.get_blob(&hash).unwrap().is_none(), "bytes dropped with last catalog row");
        assert_eq!(db.delete_catalog("blob_22222222222222222222222222").unwrap(), None);
        assert!(db.list_catalog().unwrap().is_empty());

        // Sole catalog row with refs: refs drop to 0 together with the row,
        // so the hash is returned.
        let solo_hash = sha256_hex(b"solo");
        db.put_catalog("blob_33333333333333333333333333", &solo_hash, "image/png", 4, None)
            .unwrap();
        db.add_ref("blob_33333333333333333333333333", "ses_2", "msg_9").unwrap();
        assert_eq!(db.delete_catalog("blob_33333333333333333333333333").unwrap(), Some(solo_hash));
        assert_eq!(db.refcount("blob_33333333333333333333333333").unwrap(), 0);
    }

    #[test]
    fn blob_catalog_wire_roundtrip_and_full_patch() {
        let db = Db::in_memory().unwrap();
        assert!(db.get_catalog_wire("blob_missing").unwrap().is_none());
        assert!(db.list_catalog_wire().unwrap().is_empty());
        assert!(!db.patch_catalog_full("blob_missing", Some(Some("x.png")), None, 123).unwrap());

        // Extended row: type omitted -> derived from mime and stored.
        let hash = sha256_hex(b"wire-bytes");
        db.put_catalog2(
            "blob_wire",
            &hash,
            "image/png",
            68,
            Some("gone.png"),
            Some("ses_1"),
            None,
            Some(&serde_json::json!({"starred": true})),
        )
        .unwrap();
        // Legacy row via the old API: no wire fields stored at all.
        db.put_catalog("blob_legacy", &sha256_hex(b"old"), "text/plain", 3, None).unwrap();

        let wire = db.get_catalog_wire("blob_wire").unwrap().unwrap();
        assert_eq!(wire["id"], "blob_wire");
        assert_eq!(wire["hash"], hash);
        assert_eq!(wire["type"], "image");
        assert_eq!(wire["mime"], "image/png");
        assert_eq!(wire["bytes"], 68);
        assert_eq!(wire["size"], 68);
        assert_eq!(wire["name"], "gone.png");
        assert_eq!(wire["sessionID"], "ses_1");
        assert_eq!(wire["metadata"], serde_json::json!({"starred": true}));
        let created = wire["time"]["created"].as_i64().unwrap();
        assert!(created > 0);
        assert_eq!(wire["time"]["updated"], created);

        let legacy = db.get_catalog_wire("blob_legacy").unwrap().unwrap();
        assert_eq!(legacy["type"], "file", "derived from mime for legacy row");
        assert_eq!(legacy["time"]["updated"], legacy["time"]["created"]);
        assert!(legacy.get("name").is_none());
        assert!(legacy.get("sessionID").is_none());
        assert!(legacy.get("metadata").is_none());

        // Wire list: oldest first, same order as `list_catalog`.
        let listed = db.list_catalog_wire().unwrap();
        let ids: Vec<&str> = listed.iter().filter_map(|v| v["id"].as_str()).collect();
        assert_eq!(ids, vec!["blob_wire", "blob_legacy"]);

        // Empty patch (both outer None): exists, but no bump, nothing changes.
        assert!(db.patch_catalog_full("blob_wire", None, None, created + 9999).unwrap());
        let wire = db.get_catalog_wire("blob_wire").unwrap().unwrap();
        assert_eq!(wire["time"]["updated"], created);
        assert_eq!(wire["name"], "gone.png");

        // Set name only (metadata untouched), updated bumps to `now`.
        assert!(
            db.patch_catalog_full("blob_wire", Some(Some("new.png")), None, created + 5000)
                .unwrap()
        );
        let wire = db.get_catalog_wire("blob_wire").unwrap().unwrap();
        assert_eq!(wire["name"], "new.png");
        assert_eq!(wire["metadata"], serde_json::json!({"starred": true}));
        assert_eq!(wire["time"]["created"], created);
        assert_eq!(wire["time"]["updated"], created + 5000);

        // Clear metadata (outer Some, inner None); name untouched.
        assert!(db.patch_catalog_full("blob_wire", None, Some(None), created + 6000).unwrap());
        let wire = db.get_catalog_wire("blob_wire").unwrap().unwrap();
        assert!(wire.get("metadata").is_none());
        assert_eq!(wire["name"], "new.png");
        assert_eq!(wire["time"]["updated"], created + 6000);

        // Clear name, set metadata; null metadata also clears (old semantics).
        assert!(
            db.patch_catalog_full(
                "blob_wire",
                Some(None),
                Some(Some(&serde_json::json!({"note": "hi"}))),
                created + 7000,
            )
            .unwrap()
        );
        let wire = db.get_catalog_wire("blob_wire").unwrap().unwrap();
        assert!(wire.get("name").is_none());
        assert_eq!(wire["metadata"], serde_json::json!({"note": "hi"}));
        let null_value = Value::Null;
        assert!(
            db.patch_catalog_full("blob_wire", None, Some(Some(&null_value)), created + 8000)
                .unwrap()
        );
        let wire = db.get_catalog_wire("blob_wire").unwrap().unwrap();
        assert!(wire.get("metadata").is_none());
        assert_eq!(wire["time"]["updated"], created + 8000);

        // Old API shape is unchanged by the new columns/patch.
        let old = db.get_catalog("blob_wire").unwrap().unwrap();
        assert_eq!(old["hash"], hash);
        assert_eq!(old["size"], 68);
        assert!(old["time"]["updated"].is_null());
        assert!(old.get("name").is_none());
    }

    #[test]
    fn blob_catalog_atomic_blob_and_content_fetch() {
        let db = Db::in_memory().unwrap();
        let id_a = "blob_000000000011aaaaaaaaaaaaaa";
        let id_b = "blob_000000000012bbbbbbbbbbbbbb";
        let id_missing_bytes = "blob_000000000013cccccccccccccc";
        let bytes = b"shared-bytes";
        let hash = sha256_hex(bytes);

        db.put_catalog2_with_blob(id_a, &hash, bytes, "image/png", Some("a.png"), Some("ses_1"), None, None)
            .unwrap();
        // Same bytes under a second catalog id: the shared byte row keeps the
        // first mime/created while the second catalog row carries its own wire
        // fields/type from its mime.
        db.put_catalog2_with_blob(id_b, &hash, bytes, "text/plain", Some("b.txt"), None, None, None)
            .unwrap();
        assert_eq!(db.get_blob(&hash).unwrap(), Some((bytes.to_vec(), "image/png".to_string())));
        let wire_a = db.get_catalog_wire(id_a).unwrap().unwrap();
        assert_eq!(wire_a["type"], "image");
        assert_eq!(wire_a["mime"], "image/png");
        assert_eq!(wire_a["name"], "a.png");
        let wire_b = db.get_catalog_wire(id_b).unwrap().unwrap();
        assert_eq!(wire_b["type"], "file");
        assert_eq!(wire_b["mime"], "text/plain");
        assert_eq!(wire_b["name"], "b.txt");

        let (content_wire, content_bytes) = db.get_catalog_content_wire(id_a).unwrap().unwrap();
        assert_eq!(content_wire["id"], id_a);
        assert_eq!(content_bytes, bytes);
        assert_eq!(db.get_catalog_content_wire(id_b).unwrap().unwrap().1, bytes);
        assert!(db.get_catalog_content_wire("blob_missing").unwrap().is_none());

        // Catalog row with no byte row reads as missing content.
        db.put_catalog2(id_missing_bytes, &sha256_hex(b"gone"), "video/mp4", 4, None, None, None, None)
            .unwrap();
        assert!(db.get_catalog_wire(id_missing_bytes).unwrap().is_some());
        assert!(db.get_catalog_content_wire(id_missing_bytes).unwrap().is_none());
    }

    #[test]
    fn blob_catalog_file_insert_atomic_shared_empty_and_rollback() {
        let db = Db::in_memory().unwrap();
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        let dir = std::env::temp_dir().join(format!("opencode-rust-storage-blob-file-{}-{nanos}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let bytes = b"file-streamed-bytes";
        let hash = sha256_hex(bytes);
        let file_a = dir.join("a.bin");
        std::fs::write(&file_a, bytes).unwrap();

        db.put_catalog2_with_blob_file(
            "blob_file_a",
            &hash,
            &file_a,
            bytes.len() as i64,
            "image/png",
            Some("a.png"),
            Some("ses_1"),
            None,
            Some(&serde_json::json!({"k": 1})),
        )
        .unwrap();
        assert_eq!(db.get_blob(&hash).unwrap(), Some((bytes.to_vec(), "image/png".to_string())));
        let wire_a = db.get_catalog_wire("blob_file_a").unwrap().unwrap();
        assert_eq!(wire_a["hash"], hash);
        assert_eq!(wire_a["type"], "image");
        assert_eq!(wire_a["mime"], "image/png");
        assert_eq!(wire_a["bytes"], bytes.len());
        assert_eq!(wire_a["metadata"], serde_json::json!({"k": 1}));
        assert_eq!(db.get_catalog_content_wire("blob_file_a").unwrap().unwrap().1, bytes);

        // Sharing the hash keeps the first blob row's mime/created; the
        // second catalog row carries its own wire fields.
        let file_b = dir.join("b.bin");
        std::fs::write(&file_b, bytes).unwrap();
        db.put_catalog2_with_blob_file(
            "blob_file_b",
            &hash,
            &file_b,
            bytes.len() as i64,
            "text/plain",
            Some("b.txt"),
            None,
            None,
            None,
        )
        .unwrap();
        assert_eq!(db.get_blob(&hash).unwrap(), Some((bytes.to_vec(), "image/png".to_string())));
        let wire_b = db.get_catalog_wire("blob_file_b").unwrap().unwrap();
        assert_eq!(wire_b["mime"], "text/plain");
        assert_eq!(wire_b["type"], "file");
        assert_eq!(wire_b["name"], "b.txt");

        // Empty file stores an empty blob distinct from absent.
        let empty_hash = sha256_hex(b"");
        let empty_file = dir.join("empty.bin");
        std::fs::write(&empty_file, b"").unwrap();
        db.put_catalog2_with_blob_file(
            "blob_file_empty",
            &empty_hash,
            &empty_file,
            0,
            "application/octet-stream",
            None,
            None,
            None,
            None,
        )
        .unwrap();
        assert_eq!(
            db.get_blob(&empty_hash).unwrap(),
            Some((Vec::new(), "application/octet-stream".to_string()))
        );
        assert_eq!(db.get_catalog_content_wire("blob_file_empty").unwrap().unwrap().1, Vec::<u8>::new());

        // Missing file fails without creating catalog/blob rows.
        let missing_hash = sha256_hex(b"missing");
        assert!(
            db.put_catalog2_with_blob_file(
                "blob_file_missing",
                &missing_hash,
                &dir.join("missing.bin"),
                7,
                "text/plain",
                None,
                None,
                None,
                None,
            )
            .is_err()
        );
        assert!(db.get_catalog("blob_file_missing").unwrap().is_none());
        assert!(db.get_blob(&missing_hash).unwrap().is_none());

        // A catalog-insert failure rolls back the already-written blob row
        // (bytes + catalog are one transaction).
        let rollback_hash = sha256_hex(b"rollback-file-bytes");
        let rollback_file = dir.join("rollback.bin");
        std::fs::write(&rollback_file, b"rollback-file-bytes").unwrap();
        db.conn
            .lock()
            .unwrap()
            .execute_batch(
                "CREATE TRIGGER fail_catalog_file BEFORE INSERT ON blob_catalog \
                 WHEN NEW.id = 'blob_file_fail' BEGIN SELECT RAISE(ABORT, 'forced catalog failure'); END",
            )
            .unwrap();
        assert!(
            db.put_catalog2_with_blob_file(
                "blob_file_fail",
                &rollback_hash,
                &rollback_file,
                19,
                "text/plain",
                None,
                None,
                None,
                None,
            )
            .is_err()
        );
        assert!(db.get_catalog("blob_file_fail").unwrap().is_none());
        assert!(
            db.get_blob(&rollback_hash).unwrap().is_none(),
            "catalog failure must roll back the blob write"
        );

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn blob_catalog_wire_page_orders_filters_and_pages_by_anchor() {
        let db = Db::in_memory().unwrap();
        let ids = [
            "blob_000000000001aaaaaaaaaaaaaa",
            "blob_000000000002bbbbbbbbbbbbbb",
            "blob_000000000003cccccccccccccc",
            "blob_000000000004dddddddddddddd",
            "blob_000000000005eeeeeeeeeeeeee",
        ];
        let rows = [
            (ids[0], "video/mp4", "ses_a", 100_i64),
            (ids[1], "image/png", "ses_b", 200),
            (ids[2], "video/webm", "ses_a", 300),
            (ids[3], "text/x-%*", "ses_a", 300),
            (ids[4], "Video/MP4", "ses_b", 300),
        ];
        for (id, mime, session, created) in rows {
            db.put_catalog2(id, &sha256_hex(id.as_bytes()), mime, 1, None, Some(session), None, None)
                .unwrap();
            db.conn
                .lock()
                .unwrap()
                .execute(
                    "UPDATE blob_catalog SET created = ?1, updated = ?1 WHERE id = ?2",
                    rusqlite::params![created, id],
                )
                .unwrap();
        }
        let page_ids =
            |rows: Vec<Value>| -> Vec<String> { rows.iter().map(|row| row["id"].as_str().unwrap().to_string()).collect::<Vec<_>>() };

        // Newest first: created DESC, id ASC tiebreak.
        let all = db.list_catalog_wire_page(None, None, 50, None).unwrap();
        assert_eq!(page_ids(all), vec![ids[2], ids[3], ids[4], ids[1], ids[0]]);

        // Forward paging with next anchor, and backward paging from the
        // second page's first/last rows restoring newest-first order.
        let page1 = db.list_catalog_wire_page(None, None, 2, None).unwrap();
        assert_eq!(page_ids(page1), vec![ids[2], ids[3]]);
        let next1 = BlobListAnchor {
            session_id: None,
            mime: None,
            time: 300,
            id: ids[3].to_string(),
            previous: false,
        };
        let page2 = db.list_catalog_wire_page(None, None, 2, Some(&next1)).unwrap();
        assert_eq!(page_ids(page2), vec![ids[4], ids[1]]);
        let prev2 = BlobListAnchor {
            session_id: None,
            mime: None,
            time: 300,
            id: ids[4].to_string(),
            previous: true,
        };
        let back = db.list_catalog_wire_page(None, None, 2, Some(&prev2)).unwrap();
        assert_eq!(page_ids(back), vec![ids[2], ids[3]]);
        // Previous from the newest row yields an empty page.
        let prev_newest = BlobListAnchor {
            session_id: None,
            mime: None,
            time: 300,
            id: ids[2].to_string(),
            previous: true,
        };
        assert!(db.list_catalog_wire_page(None, None, 2, Some(&prev_newest)).unwrap().is_empty());

        // Case-sensitive literal mime prefix; wildcard characters are literal.
        let video = db.list_catalog_wire_page(None, Some("video/"), 50, None).unwrap();
        assert_eq!(page_ids(video), vec![ids[2], ids[0]]);
        let odd = db.list_catalog_wire_page(None, Some("text/x-%*"), 50, None).unwrap();
        assert_eq!(page_ids(odd), vec![ids[3]]);
        assert!(db.list_catalog_wire_page(None, Some("%"), 50, None).unwrap().is_empty());
        assert!(db.list_catalog_wire_page(None, Some("*"), 50, None).unwrap().is_empty());

        let session_a = db.list_catalog_wire_page(Some("ses_a"), None, 50, None).unwrap();
        assert_eq!(page_ids(session_a), vec![ids[2], ids[3], ids[0]]);

        // Anchor's carried filter overrides passed filters.
        let carried = BlobListAnchor {
            session_id: Some("ses_a".to_string()),
            mime: Some("video/".to_string()),
            time: 300,
            id: ids[2].to_string(),
            previous: false,
        };
        let filtered_page = db
            .list_catalog_wire_page(Some("ses_b"), Some("image/png"), 50, Some(&carried))
            .unwrap();
        assert_eq!(page_ids(filtered_page), vec![ids[0]]);
    }

    #[test]
    fn blob_referenced_and_refs_for_hash_bridge_keyings() {
        let db = Db::in_memory().unwrap();
        let shared = sha256_hex(b"shared");
        let direct = sha256_hex(b"direct");
        let orphan = sha256_hex(b"orphan");
        db.put_catalog("blob_shared_a", &shared, "video/mp4", 12, None).unwrap();
        db.put_catalog("blob_shared_b", &shared, "video/mp4", 12, None).unwrap();

        assert!(!db.blob_referenced(&shared));
        assert!(!db.blob_referenced(&direct));
        assert!(!db.blob_referenced(""));
        assert!(db.refs_for_hash(&shared).is_empty());
        assert!(db.refs_for_hash("").is_empty());

        // Ref keyed by a catalog id naming the hash (blob-path keying).
        db.add_ref("blob_shared_b", "ses_1", "msg_1").unwrap();
        assert!(db.blob_referenced(&shared));
        let refs = db.refs_for_hash(&shared);
        assert_eq!(refs.len(), 1);
        assert_eq!(refs[0]["blobID"], "blob_shared_b");
        assert_eq!(refs[0]["sessionID"], "ses_1");
        assert_eq!(refs[0]["messageID"], "msg_1");

        // Ref keyed directly by the hash (media-path keying), no catalog row.
        db.add_ref(&direct, "ses_2", "msg_9").unwrap();
        assert!(db.blob_referenced(&direct));
        let refs = db.refs_for_hash(&direct);
        assert_eq!(refs.len(), 1);
        assert_eq!(refs[0]["blobID"], direct);
        assert_eq!(refs[0]["sessionID"], "ses_2");

        // A ref via the other catalog id sharing the hash appends in order.
        db.add_ref("blob_shared_a", "ses_1", "msg_2").unwrap();
        let refs = db.refs_for_hash(&shared);
        let keys: Vec<&str> = refs.iter().filter_map(|v| v["blobID"].as_str()).collect();
        assert_eq!(keys, vec!["blob_shared_b", "blob_shared_a"]);

        assert!(!db.blob_referenced(&orphan));
        assert!(db.refs_for_hash(&orphan).is_empty());

        // Deleting one sharing row drops only its refs; the hash stays
        // referenced through the surviving catalog id.
        db.delete_catalog("blob_shared_b").unwrap();
        assert!(db.blob_referenced(&shared));
        let refs = db.refs_for_hash(&shared);
        assert_eq!(refs.len(), 1);
        assert_eq!(refs[0]["blobID"], "blob_shared_a");
    }

    #[test]
    fn delete_session_releases_unreferenced_blobs_keeps_shared_and_catalogued() {
        let db = Db::in_memory().unwrap();
        db.upsert_session(&sample_session("ses_1", 100)).unwrap();
        db.upsert_session(&sample_session("ses_2", 200)).unwrap();

        // Shared by both sessions (bare-hash keying): survives ses_1.
        let shared = sha256_hex(b"shared-media");
        db.put_blob(&shared, b"shared-media", "image/png").unwrap();
        db.add_ref(&shared, "ses_1", "msg_1").unwrap();
        db.add_ref(&shared, "ses_2", "msg_2").unwrap();

        // Solo to ses_1: released with ses_1.
        let solo = sha256_hex(b"solo-media");
        db.put_blob(&solo, b"solo-media", "image/png").unwrap();
        db.add_ref(&solo, "ses_1", "msg_3").unwrap();

        // Referenced by ses_1 but also named by a catalog row: the
        // catalog row keeps the bytes (session delete never drops
        // catalog rows).
        let catalogued = sha256_hex(b"catalogued-media");
        db.put_blob(&catalogued, b"catalogued-media", "image/png").unwrap();
        db.put_catalog("blob_cat_1", &catalogued, "image/png", 16, None).unwrap();
        db.add_ref(&catalogued, "ses_1", "msg_4").unwrap();

        db.delete_session("ses_1").unwrap();

        assert!(matches!(db.get_blob(&shared), Ok(Some(_))), "shared blob retained for ses_2");
        assert!(db.blob_referenced(&shared));
        assert!(matches!(db.get_blob(&solo), Ok(None)), "solo blob released with ses_1");
        assert!(!db.blob_referenced(&solo));
        assert!(matches!(db.get_blob(&catalogued), Ok(Some(_))), "catalog row keeps bytes alive");
        assert!(
            db.get_catalog("blob_cat_1").unwrap().is_some(),
            "catalog row itself survives session delete"
        );

        db.delete_session("ses_2").unwrap();
        assert!(matches!(db.get_blob(&shared), Ok(None)), "shared blob released with last session");
        assert!(!db.blob_referenced(&shared));
    }

    /// `release_refs_for_message(s)` (upstream `releaseMessage` /
    /// `releaseFrom`): refs of the named messages go, and a blob row
    /// goes with them iff no ref under either keying and no catalog
    /// row names its hash anymore.
    #[test]
    fn release_refs_for_messages_releases_unshared_keeps_shared_and_catalogued() {
        let db = Db::in_memory().unwrap();

        // Solo, bare-hash keying, only on the dropped message: released.
        let solo = sha256_hex(b"release-solo");
        db.put_blob(&solo, b"release-solo", "image/png").unwrap();
        db.add_ref(&solo, "ses_1", "msg_drop").unwrap();

        // Shared bare-hash ref: ses_1's dropped ref goes, ses_2's keeps
        // the blob (under either keying `blob_referenced` still sees it).
        let shared = sha256_hex(b"release-shared");
        db.put_blob(&shared, b"release-shared", "image/png").unwrap();
        db.add_ref(&shared, "ses_1", "msg_drop").unwrap();
        db.add_ref(&shared, "ses_2", "msg_keep").unwrap();

        // Named by a catalog row: bare-hash ref on the dropped message
        // goes, but the catalog row keeps the bytes.
        let catalogued = sha256_hex(b"release-catalogued");
        db.put_blob(&catalogued, b"release-catalogued", "image/png").unwrap();
        db.put_catalog("blob_cat_rel", &catalogued, "image/png", 16, None).unwrap();
        db.add_ref(&catalogued, "ses_1", "msg_drop").unwrap();

        // Catalog-id keying only on the dropped message: that ref goes
        // too, and the catalog row still keeps the bytes.
        let cat_keyed = sha256_hex(b"release-cat-keyed");
        db.put_blob(&cat_keyed, b"release-cat-keyed", "image/png").unwrap();
        db.put_catalog("blob_cat_rel2", &cat_keyed, "image/png", 17, None).unwrap();
        db.add_ref("blob_cat_rel2", "ses_1", "msg_drop2").unwrap();

        // Catalog-id keying shared with a kept message: blob stays
        // referenced through the surviving ref.
        let cat_shared = sha256_hex(b"release-cat-shared");
        db.put_blob(&cat_shared, b"release-cat-shared", "image/png").unwrap();
        db.put_catalog("blob_cat_rel3", &cat_shared, "image/png", 18, None).unwrap();
        db.add_ref("blob_cat_rel3", "ses_1", "msg_drop").unwrap();
        db.add_ref("blob_cat_rel3", "ses_1", "msg_keep").unwrap();

        // Same message id in another session is not the dropped one.
        db.add_ref(&solo, "ses_2", "msg_drop").unwrap();

        db.release_refs_for_messages("ses_1", &["msg_drop", "msg_drop2"]).unwrap();

        // Solo ref for ses_1 gone; ses_2's same-id ref keeps it alive.
        assert_eq!(db.refcount(&solo).unwrap(), 1);
        let refs = db.refs_for_hash(&solo);
        assert_eq!(refs.len(), 1);
        assert_eq!(refs[0]["sessionID"], serde_json::json!("ses_2"));
        assert!(matches!(db.get_blob(&solo), Ok(Some(_))), "surviving session ref keeps solo blob");

        assert!(matches!(db.get_blob(&shared), Ok(Some(_))), "shared blob retained for ses_2");
        assert!(db.blob_referenced(&shared));
        assert_eq!(db.refcount(&shared).unwrap(), 1);

        assert!(matches!(db.get_blob(&catalogued), Ok(Some(_))), "catalog row keeps bytes alive");
        assert!(!db.blob_referenced(&catalogued), "ses_1 bare-hash ref released");
        assert!(
            db.get_catalog("blob_cat_rel").unwrap().is_some(),
            "catalog row itself survives release"
        );

        assert!(
            matches!(db.get_blob(&cat_keyed), Ok(Some(_))),
            "catalog row keeps cat-keyed bytes alive"
        );
        assert!(db.refs_for_hash(&cat_keyed).is_empty(), "catalog-id ref released with msg_drop2");
        assert!(!db.blob_referenced(&cat_keyed));

        assert!(matches!(db.get_blob(&cat_shared), Ok(Some(_))), "shared catalog-id blob retained");
        assert!(db.blob_referenced(&cat_shared));
        assert_eq!(db.refcount("blob_cat_rel3").unwrap(), 1);

        // Single-message release (inbox-cancel shape): the last ref
        // goes and the unshared blob row is deleted with it.
        db.release_refs_for_message("ses_2", "msg_drop").unwrap();
        assert!(matches!(db.get_blob(&solo), Ok(None)), "solo blob released with last ref");
        assert!(!db.blob_referenced(&solo));

        // Unknown message / empty list are no-ops.
        db.release_refs_for_message("ses_1", "msg_nope").unwrap();
        db.release_refs_for_messages("ses_1", &[]).unwrap();
        assert!(matches!(db.get_blob(&shared), Ok(Some(_))), "no-op releases keep blobs");
    }

    #[test]
    fn blob_catalog_migration_on_preexisting_schema() {
        let path = std::env::temp_dir().join(format!(
            "opencode-storage-blob-catalog-migration-{}-{}.db",
            std::process::id(),
            now_ms()
        ));
        for suffix in ["", "-wal", "-shm", "-journal"] {
            let _ = std::fs::remove_file(format!("{}{suffix}", path.display()));
        }

        // Simulate a pre-r10 DB file: old blob_catalog/blob_refs columns only.
        let legacy_hash = sha256_hex(b"legacy-bytes");
        let legacy_created = 1_717_171_717_171_i64;
        {
            let conn = Connection::open(&path).unwrap();
            conn.execute_batch(
                "CREATE TABLE blob_catalog (id TEXT PRIMARY KEY, hash TEXT, mime TEXT, size INTEGER, created INTEGER, metadata_json TEXT);
                 CREATE TABLE blob_refs (blob_id TEXT, session_id TEXT, message_id TEXT, PRIMARY KEY(blob_id, session_id, message_id));",
            )
            .unwrap();
            conn.execute(
                "INSERT INTO blob_catalog(id, hash, mime, size, created, metadata_json) VALUES(?1, ?2, ?3, ?4, ?5, ?6)",
                rusqlite::params![
                    "blob_legacy",
                    legacy_hash,
                    "video/mp4",
                    20_i64,
                    legacy_created,
                    "{\"starred\":true}"
                ],
            )
            .unwrap();
            conn.execute(
                "INSERT INTO blob_refs(blob_id, session_id, message_id) VALUES(?1, ?2, ?3)",
                rusqlite::params!["blob_legacy", "ses_old", "msg_old"],
            )
            .unwrap();
        }

        // `open` migrates in place; legacy row reads back in wire shape with
        // derived type/updated and omitted name/sessionID.
        let db = Db::open(&path).unwrap();
        let old = db.get_catalog("blob_legacy").unwrap().unwrap();
        assert_eq!(old["hash"], legacy_hash);
        assert_eq!(old["time"]["created"], legacy_created);
        let wire = db.get_catalog_wire("blob_legacy").unwrap().unwrap();
        assert_eq!(wire["type"], "video", "derived from stored mime");
        assert_eq!(wire["bytes"], 20);
        assert_eq!(wire["time"]["created"], legacy_created);
        assert_eq!(wire["time"]["updated"], legacy_created, "updated falls back to created");
        assert_eq!(wire["metadata"], serde_json::json!({"starred": true}));
        assert!(wire.get("name").is_none());
        assert!(wire.get("sessionID").is_none());
        assert!(db.blob_referenced(&legacy_hash), "pre-existing ref survives migration");

        // Full patch + extended insert work on the migrated schema.
        assert!(
            db.patch_catalog_full("blob_legacy", Some(Some("clip.mp4")), None, legacy_created + 42)
                .unwrap()
        );
        db.put_catalog2(
            "blob_new",
            &sha256_hex(b"new-bytes"),
            "audio/mpeg",
            9,
            Some("a.mp3"),
            Some("ses_new"),
            None,
            None,
        )
        .unwrap();
        let wire = db.get_catalog_wire("blob_legacy").unwrap().unwrap();
        assert_eq!(wire["name"], "clip.mp4");
        assert_eq!(wire["time"]["updated"], legacy_created + 42);
        let wire_new = db.get_catalog_wire("blob_new").unwrap().unwrap();
        assert_eq!(wire_new["type"], "audio");
        assert_eq!(wire_new["sessionID"], "ses_new");
        drop(db);

        // Reopen (restart): guarded ALTERs are idempotent, rows intact.
        let reopened = Db::open(&path).unwrap();
        let wire = reopened.get_catalog_wire("blob_legacy").unwrap().unwrap();
        assert_eq!(wire["name"], "clip.mp4");
        assert_eq!(wire["time"]["updated"], legacy_created + 42);
        assert!(reopened.get_catalog_wire("blob_new").unwrap().is_some());
        drop(reopened);
        for suffix in ["", "-wal", "-shm", "-journal"] {
            let _ = std::fs::remove_file(format!("{}{suffix}", path.display()));
        }
    }

    fn sample_automation(id: &str) -> Value {
        serde_json::json!({
            "id": id, "name": "nightly", "projectID": "global", "directory": "/tmp",
            "trigger": {"type": "every", "every": "1h"}, "tz": "UTC",
            "action": {"type": "shell", "command": "echo hi"},
            "status": "active", "runCount": 0, "nextDueAt": 200,
            "_failures": 2,
            "time": {"created": 100, "updated": 100},
        })
    }

    #[test]
    fn automation_roundtrip() {
        let db = Db::in_memory().unwrap();
        assert!(db.get_automation("aut_missing").unwrap().is_none());
        assert!(db.list_automations().unwrap().is_empty());
        assert!(!db.delete_automation("aut_missing").unwrap());

        let a = sample_automation("aut_aaa");
        let b = sample_automation("aut_bbb");
        db.put_automation(&a).unwrap();
        db.put_automation(&b).unwrap();

        // Wire shape is the stored object as-is: every field round-trips
        // verbatim, including the internal `_failures` key that
        // `routes_misc` strips only when serving HTTP.
        assert_eq!(db.get_automation("aut_aaa").unwrap().expect("stored"), a);
        assert_eq!(db.get_automation("aut_bbb").unwrap().expect("stored"), b);
        // List is insertion order.
        assert_eq!(db.list_automations().unwrap(), vec![a.clone(), b.clone()]);
        // The `updated` bookkeeping column is stamped (and not leaked
        // into the returned Value above, which equals `a`/`b` exactly).
        {
            let c = db.conn.lock().unwrap();
            let updated: i64 = c
                .query_row("SELECT updated FROM automations WHERE id = ?1", ["aut_bbb"], |r| r.get::<_, i64>(0))
                .unwrap();
            assert!(updated > 0, "updated stamped, got {updated}");
        }

        // Re-put updates in place: new value, no duplicate row, original
        // list position kept.
        let mut a2 = a.clone();
        a2["status"] = serde_json::json!("paused");
        a2["runCount"] = serde_json::json!(3);
        db.put_automation(&a2).unwrap();
        assert_eq!(db.get_automation("aut_aaa").unwrap().expect("stored"), a2);
        assert_eq!(db.list_automations().unwrap(), vec![a2, b.clone()]);

        // Missing/empty/non-object `id` is rejected and stores nothing.
        for bad in [
            serde_json::json!({"name": "x"}),
            serde_json::json!({"id": ""}),
            serde_json::json!({"id": 7}),
            serde_json::json!("aut_nope"),
        ] {
            assert!(db.put_automation(&bad).is_err(), "expected Err for {bad}");
        }
        assert_eq!(db.list_automations().unwrap().len(), 2);

        assert!(db.delete_automation("aut_aaa").unwrap());
        assert!(!db.delete_automation("aut_aaa").unwrap());
        assert!(db.get_automation("aut_aaa").unwrap().is_none());
        assert_eq!(db.list_automations().unwrap(), vec![b]);
    }

    #[test]
    fn automation_roundtrip_survives_reopen_and_migrates_old_db() {
        let path = std::env::temp_dir().join(format!("opencode-storage-automation-{}-{}.db", std::process::id(), now_ms()));
        for suffix in ["", "-wal", "-shm", "-journal"] {
            let _ = std::fs::remove_file(format!("{}{suffix}", path.display()));
        }

        // A pre-automations DB file, as created by an older binary: no
        // `automations` table at all. `Db::open`'s CREATE TABLE IF NOT
        // EXISTS batch must migrate it in place.
        {
            let conn = Connection::open(&path).unwrap();
            conn.execute_batch(
                "CREATE TABLE sessions (id TEXT PRIMARY KEY, title TEXT); \
                 INSERT INTO sessions(id, title) VALUES('ses_old', 'old');",
            )
            .unwrap();
        }

        let automation = sample_automation("aut_persist");
        {
            let db = Db::open(&path).unwrap();
            assert!(db.list_automations().unwrap().is_empty());
            db.put_automation(&automation).unwrap();
            assert_eq!(db.get_automation("aut_persist").unwrap().expect("stored"), automation);
        }

        // Reopen (restart): the automation is still there, verbatim.
        let reopened = Db::open(&path).unwrap();
        assert_eq!(reopened.get_automation("aut_persist").unwrap().expect("stored"), automation);
        assert_eq!(reopened.list_automations().unwrap(), vec![automation.clone()]);
        assert!(reopened.delete_automation("aut_persist").unwrap());
        drop(reopened);

        // The delete is durable too.
        let again = Db::open(&path).unwrap();
        assert!(again.get_automation("aut_persist").unwrap().is_none());
        assert!(again.list_automations().unwrap().is_empty());
        drop(again);
        for suffix in ["", "-wal", "-shm", "-journal"] {
            let _ = std::fs::remove_file(format!("{}{suffix}", path.display()));
        }
    }

    /// One `pty_ws::PersistentPtyHub::export_state` row, verbatim shape:
    /// `buffer` is standard base64 (`aGVsbG8=` is `hello`).
    fn sample_pty_state(id: &str, session_id: &str) -> Value {
        serde_json::json!({
            "id": id, "session_id": session_id, "sessionID": session_id,
            "cols": 80, "rows": 24, "title": "term", "checkpoint": null,
            "buffer": "aGVsbG8=", "cmd": ["/bin/sh"], "cwd": "/tmp",
            "head": 5, "tail": 0, "pid": 1234, "created_ms": 100,
            "controller": null,
        })
    }

    #[test]
    fn pty_state_roundtrip() {
        let db = Db::in_memory().unwrap();
        assert!(db.get_pty_state("pty_persistent_missing").unwrap().is_none());
        assert!(db.list_pty_states().unwrap().is_empty());
        assert!(!db.delete_pty_state("pty_persistent_missing").unwrap());

        let a = sample_pty_state("pty_persistent_1", "ses_1");
        let mut b = sample_pty_state("pty_persistent_2", "ses_2");
        b["checkpoint"] = serde_json::json!("cp1");
        b["buffer"] = serde_json::json!("");
        b["head"] = serde_json::json!(0);
        b["pid"] = Value::Null;
        b["controller"] = serde_json::json!("stream-1");
        db.put_pty_state("pty_persistent_1", &a).unwrap();
        db.put_pty_state("pty_persistent_2", &b).unwrap();

        // Export-row shape round-trips verbatim, nulls included; the
        // `updated` bookkeeping column is stamped but never leaked in.
        assert_eq!(db.get_pty_state("pty_persistent_1").unwrap().expect("stored"), a);
        assert_eq!(db.get_pty_state("pty_persistent_2").unwrap().expect("stored"), b);
        assert_eq!(db.list_pty_states().unwrap(), vec![a.clone(), b.clone()]);
        {
            let c = db.conn.lock().unwrap();
            let updated: i64 = c
                .query_row("SELECT updated FROM pty_state WHERE id = ?1", ["pty_persistent_2"], |r| {
                    r.get::<_, i64>(0)
                })
                .unwrap();
            assert!(updated > 0, "updated stamped, got {updated}");
        }

        // Re-put under the same id updates the singleton row in place:
        // new buffer/head, no duplicate, original list position kept.
        let mut a2 = a.clone();
        a2["buffer"] = serde_json::json!("aGVsbG8gd29ybGQ=");
        a2["head"] = serde_json::json!(11);
        a2["tail"] = serde_json::json!(0);
        db.put_pty_state("pty_persistent_1", &a2).unwrap();
        assert_eq!(db.get_pty_state("pty_persistent_1").unwrap().expect("stored"), a2);
        assert_eq!(db.list_pty_states().unwrap(), vec![a2, b.clone()]);

        // Empty id is rejected and stores nothing.
        assert!(db.put_pty_state("", &a).is_err());
        assert_eq!(db.list_pty_states().unwrap().len(), 2);

        assert!(db.delete_pty_state("pty_persistent_1").unwrap());
        assert!(!db.delete_pty_state("pty_persistent_1").unwrap());
        assert!(db.get_pty_state("pty_persistent_1").unwrap().is_none());
        assert_eq!(db.list_pty_states().unwrap(), vec![b]);
    }

    #[test]
    fn pty_state_roundtrip_survives_reopen_and_migrates_old_db() {
        let path = std::env::temp_dir().join(format!("opencode-storage-pty-state-{}-{}.db", std::process::id(), now_ms()));
        for suffix in ["", "-wal", "-shm", "-journal"] {
            let _ = std::fs::remove_file(format!("{}{suffix}", path.display()));
        }

        // A pre-pty_state DB file, as created by an older binary: no
        // `pty_state` table at all. `Db::open`'s CREATE TABLE IF NOT
        // EXISTS batch must migrate it in place.
        {
            let conn = Connection::open(&path).unwrap();
            conn.execute_batch(
                "CREATE TABLE sessions (id TEXT PRIMARY KEY, title TEXT); \
                 INSERT INTO sessions(id, title) VALUES('ses_old', 'old');",
            )
            .unwrap();
        }

        let state = sample_pty_state("pty_persistent_1", "ses_1");
        {
            let db = Db::open(&path).unwrap();
            assert!(db.list_pty_states().unwrap().is_empty());
            db.put_pty_state("pty_persistent_1", &state).unwrap();
            assert_eq!(db.get_pty_state("pty_persistent_1").unwrap().expect("stored"), state);
        }

        // Reopen (restart): the row is still there, verbatim — available
        // for an explicit handoff import, never auto-listed by a server.
        let reopened = Db::open(&path).unwrap();
        assert_eq!(reopened.get_pty_state("pty_persistent_1").unwrap().expect("stored"), state);
        assert_eq!(reopened.list_pty_states().unwrap(), vec![state.clone()]);
        assert!(reopened.delete_pty_state("pty_persistent_1").unwrap());
        drop(reopened);

        // The delete is durable too.
        let again = Db::open(&path).unwrap();
        assert!(again.get_pty_state("pty_persistent_1").unwrap().is_none());
        assert!(again.list_pty_states().unwrap().is_empty());
        drop(again);
        for suffix in ["", "-wal", "-shm", "-journal"] {
            let _ = std::fs::remove_file(format!("{}{suffix}", path.display()));
        }
    }

    /// `(seq, time_created, time_updated)` as read back through the
    /// `session_message` compat view, or `None` when no such row exists.
    fn compat_row(db: &Db, id: &str) -> Option<(i64, Option<i64>, Option<i64>)> {
        let c = db.conn.lock().unwrap();
        c.query_row(
            "SELECT seq, time_created, time_updated FROM session_message WHERE id = ?1",
            [id],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
        )
        .optional()
        .unwrap()
    }

    /// Insert one row through the upstream-shaped `session_message`
    /// compat view (the `media.test.ts` seeding shape).
    fn compat_insert(
        db: &Db,
        id: &str,
        session_id: Option<&str>,
        seq: Option<i64>,
        time_created: Option<i64>,
        time_updated: Option<i64>,
        data: &str,
    ) -> Result<usize, rusqlite::Error> {
        let c = db.conn.lock().unwrap();
        c.execute(
            "INSERT INTO session_message(id, session_id, type, seq, time_created, time_updated, data) VALUES(?1, ?2, 'user', ?3, ?4, ?5, ?6)",
            rusqlite::params![id, session_id, seq, time_created, time_updated, data],
        )
    }

    #[test]
    fn compat_seq_time_updated_roundtrip_media_shape() {
        let db = Db::in_memory().unwrap();
        db.upsert_session(&sample_session("ses_1", 100)).unwrap();

        // Upstream `media.test.ts` seeding, verbatim shapes: a `blob` row,
        // then two `session_message` rows (`seq` 1001 inserted before
        // 1000; `data` JSON omits `id`/`type` — the trigger injects them).
        {
            let c = db.conn.lock().unwrap();
            c.execute(
                "INSERT INTO blob (hash, mime, bytes, data, time_created) VALUES (?1, 'image/png', 3, ?2, 1)",
                rusqlite::params!["d".repeat(64), b"abc".as_slice()],
            )
            .unwrap();
            let bytes: i64 = c
                .query_row("SELECT bytes FROM blob WHERE hash = ?1", ["d".repeat(64)], |r| r.get(0))
                .unwrap();
            assert_eq!(bytes, 3);
        }
        let orphan_data = serde_json::json!({
            "text": "orphan",
            "files": [{"uri": format!("media:{}", "d".repeat(64)), "mime": "image/png", "name": "gone.png", "source": {"type": "inline"}}],
            "time": {"created": 1001},
        })
        .to_string();
        compat_insert(
            &db,
            "msg_orphan_media",
            Some("ses_1"),
            Some(1001),
            Some(1001),
            Some(1001),
            &orphan_data,
        )
        .unwrap();
        let gone_data = serde_json::json!({"text": "gone", "time": {"created": 1000}}).to_string();
        compat_insert(&db, "msg_gone_media", Some("ses_1"), Some(1000), Some(1000), Some(1000), &gone_data).unwrap();

        // Provided seq/time_updated survive the round-trip (not rowid /
        // time_created derivations) ...
        assert_eq!(compat_row(&db, "msg_orphan_media"), Some((1001, Some(1001), Some(1001))));
        assert_eq!(compat_row(&db, "msg_gone_media"), Some((1000, Some(1000), Some(1000))));
        // ... the trigger still injects id/type into the stored JSON ...
        {
            let c = db.conn.lock().unwrap();
            let (mid, ty): (String, String) = c
                .query_row(
                    "SELECT json_extract(data_json, '$.id'), json_extract(data_json, '$.type') FROM messages WHERE id = 'msg_orphan_media'",
                    [],
                    |r| Ok((r.get(0)?, r.get(1)?)),
                )
                .unwrap();
            assert_eq!((mid.as_str(), ty.as_str()), ("msg_orphan_media", "user"));
        }
        // ... and the Rust readers see the seeded messages.
        assert_eq!(
            message_ids(&db.list_messages("ses_1").unwrap()),
            ["msg_gone_media", "msg_orphan_media"]
        );

        // Omitted seq/time_updated: seq auto-assigns past the session max,
        // time_updated falls back to time_created (old compatible shape).
        compat_insert(&db, "msg_noseq", Some("ses_1"), None, Some(1100), None, &gone_data).unwrap();
        assert_eq!(compat_row(&db, "msg_noseq"), Some((1002, Some(1100), Some(1100))));

        // Re-inserting the same message id with its own seq updates in
        // place (INSERT OR REPLACE semantics preserved), it is not a dup.
        compat_insert(
            &db,
            "msg_gone_media",
            Some("ses_1"),
            Some(1000),
            Some(1000),
            Some(3000),
            &orphan_data,
        )
        .unwrap();
        assert_eq!(compat_row(&db, "msg_gone_media"), Some((1000, Some(1000), Some(3000))));
        assert_eq!(db.count_messages("ses_1").unwrap(), 3);
    }

    #[test]
    fn compat_duplicate_seq_rejected() {
        let db = Db::in_memory().unwrap();
        db.upsert_session(&sample_session("ses_1", 100)).unwrap();
        db.upsert_session(&sample_session("ses_2", 100)).unwrap();
        let data = serde_json::json!({"text": "hi", "time": {"created": 1}}).to_string();

        compat_insert(&db, "msg_a", Some("ses_1"), Some(7000), Some(1), Some(1), &data).unwrap();
        let err = compat_insert(&db, "msg_b", Some("ses_1"), Some(7000), Some(2), Some(2), &data).unwrap_err();
        assert!(err.to_string().contains("UNIQUE"), "dup seq error: {err}");
        // Statement rolled back: no partial row, original untouched.
        assert_eq!(compat_row(&db, "msg_b"), None);
        assert_eq!(compat_row(&db, "msg_a"), Some((7000, Some(1), Some(1))));
        assert_eq!(db.count_messages("ses_1").unwrap(), 1);

        // Uniqueness is per-session: the same seq under ses_2 is fine.
        compat_insert(&db, "msg_c", Some("ses_2"), Some(7000), Some(1), Some(1), &data).unwrap();

        // A Rust-written row (seq column NULL, view seq = rowid) also
        // blocks a compat insert claiming that effective seq.
        db.insert_message("ses_1", &sample_message("msg_rust", 50)).unwrap();
        let rust_rowid = db.message_seq("ses_1", "msg_rust").unwrap().expect("stored");
        let err = compat_insert(&db, "msg_dup_rust", Some("ses_1"), Some(rust_rowid), Some(3), Some(3), &data).unwrap_err();
        assert!(err.to_string().contains("UNIQUE"), "rust-row dup seq error: {err}");
        assert_eq!(compat_row(&db, "msg_dup_rust"), None);

        // Backstop: direct table writes bypassing the view hit the
        // unique index on messages(session_id, seq).
        let c = db.conn.lock().unwrap();
        let err = c
            .execute(
                "INSERT INTO messages(id, session_id, data_json, time_created, seq) VALUES('msg_direct', 'ses_1', '{}', 1, 7000)",
                [],
            )
            .unwrap_err();
        assert!(err.to_string().contains("UNIQUE"), "index dup seq error: {err}");
    }

    #[test]
    fn compat_orphan_session_rejected() {
        let db = Db::in_memory().unwrap();
        db.upsert_session(&sample_session("ses_1", 100)).unwrap();
        let data = serde_json::json!({"text": "hi", "time": {"created": 1}}).to_string();

        let err = compat_insert(&db, "msg_orphan", Some("ses_missing"), Some(1), Some(1), Some(1), &data).unwrap_err();
        assert!(err.to_string().contains("FOREIGN KEY"), "orphan error: {err}");
        assert_eq!(compat_row(&db, "msg_orphan"), None);
        assert_eq!(db.count_messages("ses_missing").unwrap(), 0);

        // NULL session_id is an orphan too (rejected by the FK guard
        // before the NOT NULL column check).
        let err = compat_insert(&db, "msg_nullsess", None, Some(1), Some(1), Some(1), &data).unwrap_err();
        assert!(err.to_string().contains("FOREIGN KEY"), "null-session error: {err}");
        assert_eq!(compat_row(&db, "msg_nullsess"), None);

        // The aborted statements do not poison the connection: a valid
        // insert for an existing session still lands afterwards.
        compat_insert(&db, "msg_ok", Some("ses_1"), Some(1), Some(1), Some(1), &data).unwrap();
        assert_eq!(db.count_messages("ses_1").unwrap(), 1);
    }

    #[test]
    fn compat_time_updated_preserved() {
        let db = Db::in_memory().unwrap();
        db.upsert_session(&sample_session("ses_1", 100)).unwrap();
        let data = serde_json::json!({"text": "hi", "time": {"created": 1000}}).to_string();

        // time_updated distinct from time_created proves it is stored,
        // not derived at read time.
        compat_insert(&db, "msg_tu", Some("ses_1"), Some(42), Some(1000), Some(2500), &data).unwrap();
        assert_eq!(compat_row(&db, "msg_tu"), Some((42, Some(1000), Some(2500))));

        // Omitted time_updated falls back to time_created.
        compat_insert(&db, "msg_tu_fb", Some("ses_1"), Some(43), Some(1100), None, &data).unwrap();
        assert_eq!(compat_row(&db, "msg_tu_fb"), Some((43, Some(1100), Some(1100))));

        // The Rust write path likewise persists seq/time.updated when a
        // value carries them.
        db.insert_message(
            "ses_1",
            &serde_json::json!({"id": "msg_rust_tu", "type": "user", "text": "hi", "seq": 77, "time": {"created": 500, "updated": 900}}),
        )
        .unwrap();
        assert_eq!(compat_row(&db, "msg_rust_tu"), Some((77, Some(500), Some(900))));
    }

    #[test]
    fn compat_migration_old_schema_db_gains_seq_columns() {
        let path = std::env::temp_dir().join(format!("opencode-storage-compat-seq-{}-{}.db", std::process::id(), now_ms()));
        for suffix in ["", "-wal", "-shm", "-journal"] {
            let _ = std::fs::remove_file(format!("{}{suffix}", path.display()));
        }
        // Simulate a DB file created by the pre-G4 binary: old `messages`
        // shape (no seq/time_updated) and the old lossy compat
        // view/trigger definitions.
        let (old_rowid, seeded_rowid) = {
            let raw = Connection::open(&path).unwrap();
            raw.execute_batch(
                "CREATE TABLE sessions (id TEXT PRIMARY KEY, title TEXT);
                 CREATE TABLE messages (id TEXT PRIMARY KEY, session_id TEXT NOT NULL, data_json TEXT NOT NULL, time_created INTEGER);
                 CREATE INDEX idx_messages_session ON messages(session_id, time_created);
                 CREATE TABLE blobs (hash TEXT PRIMARY KEY, mime TEXT, data BLOB, created INTEGER);
                 INSERT INTO sessions(id, title) VALUES('ses_old', 'old');
                 INSERT INTO messages(id, session_id, data_json, time_created)
                   VALUES('msg_old', 'ses_old', '{\"id\":\"msg_old\",\"type\":\"user\",\"text\":\"hi\",\"time\":{\"created\":100}}', 100);
                 CREATE VIEW blob AS SELECT hash, mime, length(data) AS bytes, data, created AS time_created FROM blobs;
                 CREATE TRIGGER blob_insert_compat INSTEAD OF INSERT ON blob BEGIN
                   INSERT OR REPLACE INTO blobs(hash, mime, data, created) VALUES(NEW.hash, NEW.mime, NEW.data, NEW.time_created);
                 END;
                 CREATE VIEW session_message AS SELECT id, session_id, json_extract(data_json, '$.type') AS type, rowid AS seq, time_created, time_created AS time_updated, data_json AS data FROM messages;
                 CREATE TRIGGER session_message_insert_compat INSTEAD OF INSERT ON session_message BEGIN
                   INSERT OR REPLACE INTO messages(id, session_id, data_json, time_created) VALUES(NEW.id, NEW.session_id, json_set(NEW.data, '$.id', NEW.id, '$.type', NEW.type), NEW.time_created);
                 END;
                 INSERT INTO session_message(id, session_id, type, seq, time_created, time_updated, data)
                   VALUES('msg_old_seeded', 'ses_old', 'user', 9999, 200, 200, '{\"text\":\"seeded\",\"time\":{\"created\":200}}');",
            )
            .unwrap();
            let rowid = |id: &str| {
                raw.query_row("SELECT rowid FROM messages WHERE id = ?1", [id], |r| r.get::<_, i64>(0))
                    .unwrap()
            };
            (rowid("msg_old"), rowid("msg_old_seeded"))
        };

        {
            let db = Db::open(&path).unwrap();
            // Additive migration: columns + unique index now exist ...
            {
                let c = db.conn.lock().unwrap();
                let mut stmt = c.prepare("PRAGMA table_info(messages)").unwrap();
                let cols: Vec<String> = stmt
                    .query_map([], |r| r.get::<_, String>(1))
                    .unwrap()
                    .collect::<Result<_, _>>()
                    .unwrap();
                assert!(cols.iter().any(|col| col == "seq"), "messages cols: {cols:?}");
                assert!(cols.iter().any(|col| col == "time_updated"), "messages cols: {cols:?}");
                let index: Option<String> = c
                    .query_row(
                        "SELECT name FROM sqlite_master WHERE type = 'index' AND name = 'idx_messages_session_seq'",
                        [],
                        |r| r.get(0),
                    )
                    .optional()
                    .unwrap();
                assert_eq!(index.as_deref(), Some("idx_messages_session_seq"));
            }
            // ... existing rows backfilled with exactly what the old view
            // derived (the historically discarded seq=9999 is gone; the
            // rowid it landed as is what the old view showed) ...
            assert_eq!(compat_row(&db, "msg_old"), Some((old_rowid, Some(100), Some(100))));
            assert_eq!(compat_row(&db, "msg_old_seeded"), Some((seeded_rowid, Some(200), Some(200))));
            assert_eq!(message_ids(&db.list_messages("ses_old").unwrap()), ["msg_old", "msg_old_seeded"]);

            // ... and the recreated view/trigger are live (not the stale
            // IF NOT EXISTS definitions): new compat inserts persist
            // seq/time_updated and enforce dup/orphan rules.
            let data = serde_json::json!({"text": "new", "time": {"created": 1001}}).to_string();
            compat_insert(&db, "msg_new", Some("ses_old"), Some(1001), Some(1001), Some(1001), &data).unwrap();
            assert_eq!(compat_row(&db, "msg_new"), Some((1001, Some(1001), Some(1001))));
            let err = compat_insert(&db, "msg_new_dup", Some("ses_old"), Some(1001), Some(1002), Some(1002), &data).unwrap_err();
            assert!(err.to_string().contains("UNIQUE"), "migrated dup error: {err}");
            let err = compat_insert(&db, "msg_new_orphan", Some("ses_missing"), Some(5), Some(5), Some(5), &data).unwrap_err();
            assert!(err.to_string().contains("FOREIGN KEY"), "migrated orphan error: {err}");
        }

        // Reopen: migration is idempotent, stored seqs are not rewritten.
        {
            let reopened = Db::open(&path).unwrap();
            assert_eq!(compat_row(&reopened, "msg_old"), Some((old_rowid, Some(100), Some(100))));
            assert_eq!(compat_row(&reopened, "msg_new"), Some((1001, Some(1001), Some(1001))));
            assert_eq!(reopened.count_messages("ses_old").unwrap(), 3);
        }
        for suffix in ["", "-wal", "-shm", "-journal"] {
            let _ = std::fs::remove_file(format!("{}{suffix}", path.display()));
        }
    }

    fn credential_test_path(tag: &str) -> std::path::PathBuf {
        std::env::temp_dir().join(format!("opencode-rust-credential-{tag}-{}-{}.db", std::process::id(), now_ms()))
    }

    fn cleanup_db_path(path: &std::path::Path) {
        for suffix in ["", "-wal", "-shm", "-journal"] {
            let _ = std::fs::remove_file(format!("{}{suffix}", path.display()));
        }
    }

    #[test]
    fn credentials_persist_across_reopen_and_crud() {
        let path = credential_test_path("crud");
        cleanup_db_path(&path);

        let db = Db::open(&path).unwrap();
        assert!(db.list_credentials().unwrap().is_empty());
        assert!(db.get_credential("missing").unwrap().is_none());
        assert!(db.active_credential("openai").unwrap().is_none());

        let created = db
            .create_credential(&serde_json::json!({
                "id": "cred_work",
                "integrationID": "openai",
                "label": "Work",
                "value": {"type": "key", "key": "secret"}
            }))
            .unwrap();
        assert_eq!(
            created,
            serde_json::json!({
                "id": "cred_work",
                "integrationID": "openai",
                "label": "Work",
                "active": true,
                "value": {"type": "key", "key": "secret"}
            })
        );
        assert_eq!(db.get_credential("cred_work").unwrap(), Some(created.clone()));
        assert_eq!(db.list_credentials().unwrap(), vec![created.clone()]);
        assert_eq!(db.list_credentials_for("openai").unwrap(), vec![created.clone()]);
        assert!(db.list_credentials_for("anthropic").unwrap().is_empty());
        assert_eq!(db.active_credential("openai").unwrap(), Some(created.clone()));
        assert_eq!(db.active_credentials_map().unwrap().get("openai"), Some(&created));

        // String values normalize to key credentials; default label is "default".
        let string_value = db
            .create_credential(&serde_json::json!({
                "id": "cred_raw",
                "integrationID": "anthropic",
                "value": "raw-secret"
            }))
            .unwrap();
        assert_eq!(string_value["label"], "default");
        assert_eq!(string_value["value"], serde_json::json!({"type": "key", "key": "raw-secret"}));
        assert_eq!(string_value["active"], true);

        db.update_credential("cred_work", Some("Personal")).unwrap();
        let updated = db.get_credential("cred_work").unwrap().expect("updated credential");
        assert_eq!(updated["label"], "Personal");
        assert_eq!(updated["value"], serde_json::json!({"type": "key", "key": "secret"}));
        // Unknown id is a silent no-op.
        db.update_credential("cred_missing", Some("Nope")).unwrap();
        // Generic patch updates label and/or value.
        db.patch_credential("cred_work", &serde_json::json!({"value": {"type": "key", "key": "rotated"}}))
            .unwrap();
        let rotated = db.get_credential("cred_work").unwrap().expect("rotated credential");
        assert_eq!(rotated["label"], "Personal");
        assert_eq!(rotated["value"], serde_json::json!({"type": "key", "key": "rotated"}));
        drop(db);

        // Persistence across reopen.
        let reopened = Db::open(&path).unwrap();
        assert_eq!(reopened.list_credentials().unwrap().len(), 2);
        let persisted = reopened.get_credential("cred_work").unwrap().expect("persisted");
        assert_eq!(persisted, rotated);
        assert!(reopened.delete_credential("cred_work").unwrap());
        assert!(!reopened.delete_credential("cred_work").unwrap());
        assert!(reopened.get_credential("cred_work").unwrap().is_none());
        assert!(reopened.active_credential("openai").unwrap().is_none());
        drop(reopened);

        let after_delete = Db::open(&path).unwrap();
        assert!(after_delete.get_credential("cred_work").unwrap().is_none());
        assert_eq!(
            after_delete
                .list_credentials()
                .unwrap()
                .iter()
                .map(|c| c["id"].as_str().unwrap())
                .collect::<Vec<_>>(),
            vec!["cred_raw"]
        );
        drop(after_delete);
        cleanup_db_path(&path);
    }

    #[test]
    fn credential_activation_is_scoped_and_unknown_is_noop() {
        let db = Db::in_memory().unwrap();
        let older = db
            .create_credential(&serde_json::json!({
                "id": "cred_openai_older",
                "integrationID": "openai",
                "value": {"type": "key", "key": "older"}
            }))
            .unwrap();
        let newer = db
            .create_credential(&serde_json::json!({
                "id": "cred_openai_newer",
                "integrationID": "openai",
                "value": {"type": "key", "key": "newer"}
            }))
            .unwrap();
        let other_older = db
            .create_credential(&serde_json::json!({
                "id": "cred_anthropic_older",
                "integrationID": "anthropic",
                "value": {"type": "key", "key": "other-older"}
            }))
            .unwrap();
        let other_newer = db
            .create_credential(&serde_json::json!({
                "id": "cred_anthropic_newer",
                "integrationID": "anthropic",
                "value": {"type": "key", "key": "other-newer"}
            }))
            .unwrap();

        assert_eq!(older["active"], true);
        assert_eq!(newer["active"], true);
        assert_eq!(other_older["active"], true);
        assert_eq!(other_newer["active"], true);

        // Upstream order: inactive credentials first, selected credential last.
        let openai = db.list_credentials_for("openai").unwrap();
        assert_eq!(
            openai,
            vec![
                serde_json::json!({"id": "cred_openai_older", "integrationID": "openai", "label": "default", "active": false, "value": {"type": "key", "key": "older"}}),
                serde_json::json!({"id": "cred_openai_newer", "integrationID": "openai", "label": "default", "active": true, "value": {"type": "key", "key": "newer"}}),
            ]
        );
        let anthropic = db.list_credentials_for("anthropic").unwrap();
        assert_eq!(anthropic[0]["id"], "cred_anthropic_older");
        assert_eq!(anthropic[0]["active"], false);
        assert_eq!(anthropic[1]["id"], "cred_anthropic_newer");
        assert_eq!(anthropic[1]["active"], true);

        // Activating an older credential switches only its integration.
        assert!(db.activate_credential("cred_openai_older").unwrap());
        let openai = db.list_credentials_for("openai").unwrap();
        assert_eq!(openai[0]["id"], "cred_openai_newer");
        assert_eq!(openai[0]["active"], false);
        assert_eq!(openai[1]["id"], "cred_openai_older");
        assert_eq!(openai[1]["active"], true);
        let anthropic = db.list_credentials_for("anthropic").unwrap();
        assert_eq!(anthropic[0]["id"], "cred_anthropic_older");
        assert_eq!(anthropic[0]["active"], false);
        assert_eq!(anthropic[1]["id"], "cred_anthropic_newer");
        assert_eq!(anthropic[1]["active"], true);

        // Unknown id and re-activating the current selection are no-ops.
        assert!(!db.activate_credential("cred_missing").unwrap());
        assert!(!db.activate_credential("cred_openai_older").unwrap());
        assert_eq!(db.active_credential("openai").unwrap().unwrap()["id"], "cred_openai_older");

        assert!(db.activate_credential("cred_anthropic_older").unwrap());
        let anthropic = db.list_credentials_for("anthropic").unwrap();
        assert_eq!(anthropic[0]["id"], "cred_anthropic_newer");
        assert_eq!(anthropic[0]["active"], false);
        assert_eq!(anthropic[1]["id"], "cred_anthropic_older");
        assert_eq!(anthropic[1]["active"], true);
        assert_eq!(db.active_credential("openai").unwrap().unwrap()["id"], "cred_openai_older");

        // Deleting active credentials promotes the newest remaining row for
        // that integration only.
        assert!(db.delete_credential("cred_openai_older").unwrap());
        let openai = db.list_credentials_for("openai").unwrap();
        assert_eq!(openai.len(), 1);
        assert_eq!(openai[0]["id"], "cred_openai_newer");
        assert_eq!(openai[0]["active"], true);
        let anthropic = db.list_credentials_for("anthropic").unwrap();
        assert_eq!(anthropic[1]["id"], "cred_anthropic_older");
        assert_eq!(anthropic[1]["active"], true);

        assert!(db.delete_credential("cred_anthropic_older").unwrap());
        assert_eq!(db.active_credential("anthropic").unwrap().unwrap()["id"], "cred_anthropic_newer");
    }

    #[test]
    fn credential_deleting_active_promotes_newest_remaining_legacy_rows() {
        let db = Db::in_memory().unwrap();
        let oldest = db
            .create_credential(&serde_json::json!({
                "integrationID": "openai",
                "value": {"type": "key", "key": "oldest"}
            }))
            .unwrap();
        let newer = db
            .create_credential(&serde_json::json!({
                "integrationID": "openai",
                "value": {"type": "key", "key": "newer"}
            }))
            .unwrap();
        let newest = db
            .create_credential(&serde_json::json!({
                "integrationID": "openai",
                "value": {"type": "key", "key": "newest"}
            }))
            .unwrap();
        let (oldest_id, newer_id, newest_id) = (
            oldest["id"].as_str().unwrap().to_owned(),
            newer["id"].as_str().unwrap().to_owned(),
            newest["id"].as_str().unwrap().to_owned(),
        );
        db.conn
            .lock()
            .unwrap()
            .execute("UPDATE credential SET active = NULL WHERE integration_id = 'openai'", [])
            .unwrap();

        // Newest legacy row is already the effective selection.
        assert_eq!(db.active_credential("openai").unwrap().unwrap()["id"], newest_id);
        assert!(!db.activate_credential(&newest_id).unwrap());
        assert!(db.delete_credential(&oldest_id).unwrap());
        assert_eq!(db.active_credential("openai").unwrap().unwrap()["id"], newest_id);

        assert!(db.delete_credential(&newest_id).unwrap());
        let remaining = db.list_credentials_for("openai").unwrap();
        assert_eq!(remaining.len(), 1);
        assert_eq!(remaining[0]["id"], newer_id);
        assert_eq!(remaining[0]["active"], true);
        assert_eq!(
            db.conn
                .lock()
                .unwrap()
                .query_row("SELECT active FROM credential WHERE id = ?1", [&newer_id], |r| r.get::<_, i64>(0))
                .unwrap(),
            1
        );
    }

    #[test]
    fn credential_create_activate_false_keeps_existing_selection_and_conflicts() {
        let db = Db::in_memory().unwrap();
        let first = db
            .create_credential(&serde_json::json!({
                "id": "cred_0000imported",
                "integrationID": "openai",
                "value": {"type": "key", "key": "first"},
                "activate": false
            }))
            .unwrap();
        assert_eq!(first["id"], "cred_0000imported");
        assert_eq!(first["active"], true, "first credential always activates");

        let legacy = db
            .create_credential(&serde_json::json!({
                "integrationID": "openai",
                "value": {"type": "key", "key": "legacy"}
            }))
            .unwrap();
        let imported = {
            db.conn
                .lock()
                .unwrap()
                .execute("UPDATE credential SET active = NULL WHERE integration_id = 'openai'", [])
                .unwrap();
            db.create_credential(&serde_json::json!({
                "integrationID": "openai",
                "value": {"type": "key", "key": "imported"},
                "activate": false
            }))
            .unwrap()
        };
        assert_eq!(imported["active"], false);

        let list = db.list_credentials_for("openai").unwrap();
        let ids: Vec<&str> = list.iter().map(|c| c["id"].as_str().unwrap()).collect();
        assert_eq!(
            ids,
            vec![
                "cred_0000imported",
                imported["id"].as_str().unwrap(),
                legacy["id"].as_str().unwrap()
            ]
        );
        assert_eq!(list[0]["active"], false);
        assert_eq!(list[1]["active"], false);
        assert_eq!(list[2]["active"], true, "legacy current row is pinned active");
        assert_eq!(db.active_credential("openai").unwrap().unwrap()["id"], legacy["id"]);

        let duplicate = db
            .create_credential(&serde_json::json!({
                "id": "cred_0000imported",
                "integrationID": "other",
                "value": {"type": "key", "key": "dup"}
            }))
            .unwrap_err();
        let conflict = duplicate.downcast_ref::<CredentialConflict>().expect("typed conflict");
        assert_eq!(conflict.id, "cred_0000imported");
        assert_eq!(duplicate.to_string(), "Credential already exists: cred_0000imported");
        // Conflict created nothing and changed nothing.
        assert_eq!(db.list_credentials_for("openai").unwrap(), list);
        assert!(db.list_credentials_for("other").unwrap().is_empty());
    }

    #[test]
    fn credential_legacy_value_configuration_becomes_metadata() {
        let db = Db::in_memory().unwrap();
        let legacy = serde_json::json!({
            "type": "key",
            "key": "secret",
            "metadata": {"imported": true, "resourceName": "older"},
            "configuration": {"resourceName": "answered"}
        });
        db.conn
            .lock()
            .unwrap()
            .execute(
                "INSERT INTO credential (id, integration_id, label, value, active, time_created, time_updated) \
                 VALUES ('cred_legacy', 'azure', 'Legacy', ?1, 1, 0, 0)",
                [legacy.to_string()],
            )
            .unwrap();
        let entry = db.get_credential("cred_legacy").unwrap().expect("legacy row");
        assert_eq!(
            entry["value"],
            serde_json::json!({
                "type": "key",
                "key": "secret",
                "metadata": {"imported": true, "resourceName": "answered"}
            })
        );
        assert_eq!(entry["active"], true);
    }
}
