use crate::events::EventBus;
use crate::providers::Registry;
use crate::storage::Db;
use crate::tools;
use crate::types::*;
use anyhow::Context;
use futures_util::StreamExt;
use serde_json::Value;
use std::collections::{HashMap, HashSet};
use std::path::PathBuf;
use std::sync::{Arc, Mutex};

pub struct SessionState {
    pub info: Value,
    pub messages: Vec<Value>,
}

/// Session-scoped failure mirroring the wire errors the HTTP layer maps:
/// `NotFound` to `404 {"_tag": "SessionNotFoundError", "sessionID": ...}`,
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
}

impl std::fmt::Display for SessionError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            SessionError::NotFound(id) => write!(f, "session not found: {id}"),
            SessionError::DirMissing(abs) => write!(f, "Directory does not exist: {abs}"),
            SessionError::NotDir(abs) => write!(f, "Not a directory: {abs}"),
        }
    }
}

impl std::error::Error for SessionError {}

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
        }
    }

    pub fn default_model(&self) -> (String, String) {
        if let Some(m) = crate::config::load(&self.directory).model {
            if let Some((p, id)) = m.split_once('/') {
                return (p.into(), id.into());
            }
        }
        match self.registry.models.first() {
            Some(m) => (m.provider_id.clone(), m.model_id.clone()),
            None => ("openrouter".into(), String::new()),
        }
    }

    pub fn create_session(&self, agent: Option<String>, model: Option<Value>, title: Option<String>) -> Value {
        self.create_session_with(CreateSessionInput {
            agent,
            model,
            title,
            ..Default::default()
        })
        .expect("create_session without a parent cannot fail with NotFound")
    }

    /// Create a session. With `parent_id`, the parent must exist (otherwise
    /// [`SessionError::NotFound`]) and the child inherits the parent's
    /// location (and `directory`), agent, model, metadata and permissions
    /// for any of those the caller did not supply explicitly. A supplied
    /// `location` is ignored when a parent is given, matching upstream.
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
            .unwrap_or_else(|| "global".into());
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
        self.db.upsert_session(&info).ok();
        self.sessions.lock().unwrap().insert(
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
        if self.sessions.lock().unwrap().contains_key(id) {
            return;
        }
        let messages = self.db.list_messages(id).unwrap_or_default();
        self.sessions.lock().unwrap().entry(id.to_string()).or_insert(SessionState {
            info: info.clone(),
            messages,
        });
    }

    pub fn get(&self, id: &str) -> Option<Value> {
        self.sessions.lock().unwrap().get(id).map(|s| s.info.clone())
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
        let mut out: Vec<Value> = self.sessions.lock().unwrap().values().map(|s| s.info.clone()).collect();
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
    /// Returns whether the session existed (memory or DB).
    pub fn delete(&self, id: &str) -> bool {
        let children: Vec<String> = {
            let guard = self.sessions.lock().unwrap();
            guard
                .values()
                .filter(|s| s.info.get("parentID").and_then(|v| v.as_str()) == Some(id))
                .filter_map(|s| s.info.get("id").and_then(|v| v.as_str()).map(|x| x.to_string()))
                .collect()
        };
        let existed = self.sessions.lock().unwrap().contains_key(id) || self.db.get_session(id).ok().flatten().is_some();
        if !existed {
            return false;
        }
        self.db.delete_session(id).ok();
        self.sessions.lock().unwrap().remove(id);
        self.cancelled.lock().unwrap().remove(id);
        for child in &children {
            self.delete(child);
        }
        true
    }

    pub fn messages(&self, id: &str) -> Vec<Value> {
        if let Some(s) = self.sessions.lock().unwrap().get(id) {
            return s.messages.clone();
        }
        self.db.list_messages(id).unwrap_or_default()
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
    /// (DB inserts are swallowed with `.ok()` in `push_message`) are
    /// appended in memory order.
    fn durable_messages(&self, session_id: &str) -> Vec<Value> {
        let mut out = self.db_messages_in_seq_order(session_id);
        if out.is_empty() {
            return self.messages(session_id);
        }
        let mut seen: HashSet<String> = out
            .iter()
            .filter_map(|m| m.get("id").and_then(|v| v.as_str()).map(|s| s.to_string()))
            .collect();
        if let Some(state) = self.sessions.lock().unwrap().get(session_id) {
            for m in &state.messages {
                match m.get("id").and_then(|v| v.as_str()) {
                    Some(id) if !seen.insert(id.to_string()) => {}
                    _ => out.push(m.clone()),
                }
            }
        }
        out
    }

    fn db_messages_in_seq_order(&self, session_id: &str) -> Vec<Value> {
        let result = (|| -> rusqlite::Result<Vec<Value>> {
            let conn = self.db.conn.lock().unwrap();
            let mut stmt = conn.prepare("SELECT data_json FROM messages WHERE session_id = ?1 ORDER BY rowid ASC")?;
            let rows = stmt.query_map([session_id], |r| r.get::<_, String>(0))?;
            Ok(rows
                .map(|r| r.map(|s| serde_json::from_str::<Value>(&s).unwrap_or(Value::Null)))
                .collect::<rusqlite::Result<Vec<_>>>()?)
        })();
        match result {
            Ok(v) => v,
            Err(_) => self.db.list_messages(session_id).unwrap_or_default(),
        }
    }

    /// Load `(info, messages)` from memory, falling back to the DB and
    /// populating memory so DB-only sessions are visible to `get`/`messages`.
    fn load_or_get(&self, id: &str) -> anyhow::Result<(Value, Vec<Value>)> {
        if let Some(s) = self.sessions.lock().unwrap().get(id) {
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
        self.sessions.lock().unwrap().insert(
            id.to_string(),
            SessionState {
                info: info.clone(),
                messages: messages.clone(),
            },
        );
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
            self.db.insert_message(&new_id, m).ok();
        }
        self.sessions.lock().unwrap().insert(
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
            let mut guard = self.sessions.lock().unwrap();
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
            .map_err(|_| SessionError::NotFound(id.to_string()))?;
        if let Some(want) = patch.get("archived").and_then(|v| v.as_bool()) {
            self.db.set_archived(id, want).ok();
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
    /// logged and skipped. Returns the moved session info.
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
            .map_err(|_| SessionError::NotFound(id.to_string()))?;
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
        self.push_message(id, msg.clone());
        self.bus.session_event("session.synthetic", id, msg.clone());
        self.record_event(id, "session.synthetic", &msg);
        Ok(msg)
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

    fn record_event(&self, session_id: &str, ty: &str, data: &Value) {
        self.db.insert_event(Some(session_id), ty, data).ok();
    }

    fn push_message(&self, session_id: &str, msg: Value) {
        self.db.insert_message(session_id, &msg).ok();
        if let Some(s) = self.sessions.lock().unwrap().get_mut(session_id) {
            s.messages.push(msg);
        }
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
                    if let Some(parts) = m.get("content").and_then(|v| v.as_array()) {
                        let joined = parts
                            .iter()
                            .filter_map(|p| p.get("text").and_then(|t| t.as_str()))
                            .collect::<Vec<_>>()
                            .join("\n");
                        out.push(ChatMessage::text("user", if joined.is_empty() { text } else { joined }));
                    } else {
                        out.push(ChatMessage::text("user", text));
                    }
                }
                "assistant" => {
                    let text = m.pointer("/content/0/text").and_then(|v| v.as_str()).unwrap_or("");
                    let mut cm = ChatMessage::text("assistant", text.to_string());
                    if let Some(parts) = m.get("content").and_then(|v| v.as_array()) {
                        let calls: Vec<Value> = parts
                            .iter()
                            .filter(|p| p.get("type").and_then(|t| t.as_str()) == Some("tool"))
                            .map(|p| {
                                serde_json::json!({"id": p.get("id"), "type":"function",
                                "function":{"name": p.get("name"), "arguments": p.get("input").map(|i| i.to_string()).unwrap_or_default()}})
                            })
                            .collect();
                        if !calls.is_empty() {
                            cm.tool_calls = Some(Value::Array(calls));
                        }
                    }
                    out.push(cm);
                }
                "tool" => {
                    let text = m.pointer("/content/0/text").and_then(|v| v.as_str()).unwrap_or("").to_string();
                    let mut cm = ChatMessage::text("tool", text);
                    cm.tool_call_id = m.pointer("/content/0/id").and_then(|v| v.as_str()).map(|s| s.to_string());
                    cm.name = m.pointer("/content/0/name").and_then(|v| v.as_str()).map(|s| s.to_string());
                    out.push(cm);
                }
                "system" => {
                    out.push(ChatMessage::text("system", content_text(&m)));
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
        self.cancelled.lock().unwrap().remove(session_id);
        let info = self.get(session_id).context("session not found")?;
        let agent = info.get("agent").and_then(|v| v.as_str()).unwrap_or("build").to_string();
        let (pid, mid) = {
            let m = info.get("model").cloned().unwrap_or(Value::Null);
            (
                m.get("providerID").and_then(|v| v.as_str()).unwrap_or("openrouter").to_string(),
                m.get("id").and_then(|v| v.as_str()).unwrap_or("").to_string(),
            )
        };
        let model = self.registry.model(&pid, &mid).context("model not found")?;
        let provider = self.registry.get(&pid).context("provider not found")?;
        let cwd = PathBuf::from(&self.directory);

        let user_msg = serde_json::json!({
            "id": gen_id("msg"), "sessionID": session_id, "role": "user",
            "type": "user", "text": text,
            "agent": agent, "model": {"id": mid, "providerID": pid},
            "content": [{"type":"text","text": text}],
            "time": {"created": now_ms()}
        });
        self.push_message(session_id, user_msg);
        self.bus.session_event("session.inbox.delivered", session_id, serde_json::json!({}));
        self.record_event(session_id, "session.inbox.delivered", &serde_json::json!({}));

        let tool_defs = tools::tool_defs();
        let max_steps = max_steps_from_env();
        let system = system_prompt(&self.directory);
        let mut last_assistant = Value::Null;

        for step in 0..max_steps {
            if self.cancelled.lock().unwrap().contains(session_id) {
                break;
            }
            let mut msgs = self.to_chat(session_id);
            if !system.is_empty() {
                msgs.insert(0, ChatMessage::text("system", system.clone()));
            }
            let mut stream = match provider.stream_chat(&model, &msgs, &tool_defs, session_id).await {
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
            let mut stream_err: Option<anyhow::Error> = None;
            while let Some(ev) = stream.next().await {
                match ev {
                    Ok(StreamEvent::TextDelta(t)) => {
                        text_out.push_str(&t);
                        self.bus
                            .session_event("session.text.delta", session_id, serde_json::json!({"delta": t}));
                        self.record_event(session_id, "session.text.delta", &serde_json::json!({"delta": t}));
                    }
                    Ok(StreamEvent::ReasoningDelta(t)) => {
                        reasoning_out.push_str(&t);
                    }
                    Ok(StreamEvent::ToolCallDelta {
                        index,
                        id,
                        name,
                        args_delta,
                    }) => {
                        let e = calls.entry(index).or_insert_with(|| (String::new(), String::new(), String::new()));
                        if let Some(i) = id {
                            e.0 = i;
                        }
                        if let Some(n) = name {
                            e.1 = n;
                        }
                        e.2.push_str(&args_delta);
                    }
                    Ok(StreamEvent::Usage(u)) => usage = u,
                    Ok(StreamEvent::Done { .. }) => {}
                    Err(e) => {
                        stream_err = Some(e);
                        break;
                    }
                }
            }
            if let Some(e) = stream_err {
                let e = e.context(format!("provider stream failed at step {} for session {session_id}", step + 1));
                self.push_provider_error(session_id, &agent, &pid, &mid, &e);
                return Err(e);
            }

            let mut content: Vec<Value> = Vec::new();
            if !reasoning_out.is_empty() {
                content.push(serde_json::json!({"type":"reasoning","text":reasoning_out}));
            }
            if !text_out.is_empty() {
                content.push(serde_json::json!({"type":"text","text":text_out}));
            }
            let mut ordered: Vec<_> = calls.into_iter().collect();
            ordered.sort_by_key(|(i, _)| *i);
            // (id, name, args, parse_error) — malformed args are surfaced to the
            // model as a tool error, never executed as empty-object arguments.
            let mut call_list: Vec<(String, String, Value, Option<String>)> = Vec::new();
            for (_, (cid, name, args)) in ordered {
                let (aval, perr) = match serde_json::from_str::<Value>(&args) {
                    Ok(v) => (v, None),
                    Err(e) => (serde_json::json!({}), Some(format!("invalid tool arguments: {e}: {args}"))),
                };
                let id = if cid.is_empty() { gen_id("call") } else { cid };
                call_list.push((id, name, aval, perr));
            }
            for (cid, name, aval, _) in &call_list {
                content.push(serde_json::json!({"type":"tool","id":cid,"name":name,"input":aval,"state":{"status":"pending"}}));
            }

            let assistant = serde_json::json!({
                "id": gen_id("msg"), "sessionID": session_id, "role": "assistant",
                "type": "assistant",
                "finish": if call_list.is_empty() { "stop" } else { "tool-calls" },
                "agent": agent, "model": {"id": mid, "providerID": pid},
                "content": content, "cost": 0,
                "tokens": {"input": usage.get("prompt_tokens").cloned().unwrap_or(serde_json::json!(0)),
                           "output": usage.get("completion_tokens").cloned().unwrap_or(serde_json::json!(0))},
                "time": {"created": now_ms(), "completed": now_ms()}
            });
            self.push_message(session_id, assistant.clone());
            last_assistant = assistant;

            if call_list.is_empty() {
                break;
            }
            for (cid, name, aval, perr) in &call_list {
                let result = match perr {
                    Some(e) => format!("Error: {e}"),
                    None => tools::execute(name, aval, &cwd),
                };
                let tool_msg = serde_json::json!({
                    "id": gen_id("msg"), "sessionID": session_id, "role": "tool",
                    "content": [{"type":"tool-result","id":cid,"name":name,"text":result,"input":aval}],
                    "time": {"created": now_ms()}
                });
                self.push_message(session_id, tool_msg);
                self.bus
                    .session_event("session.tool.success", session_id, serde_json::json!({"tool": name, "callID": cid}));
                self.record_event(
                    session_id,
                    "session.tool.success",
                    &serde_json::json!({"tool": name, "callID": cid}),
                );
            }
        }
        Ok(last_assistant)
    }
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

/// `AGENTS.md` contents from filesystem root down to `directory`, joined.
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
    parts.join("\n\n")
}

fn max_steps_from_env() -> usize {
    std::env::var("OPENCODE_RUST_MAX_STEPS")
        .ok()
        .and_then(|v| v.trim().parse::<usize>().ok())
        .unwrap_or(50)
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
                models: Vec::new(),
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
                models: Vec::new(),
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
}
