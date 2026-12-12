use anyhow::Context;
use rusqlite::{Connection, OptionalExtension};
use serde_json::Value;
use std::path::Path;
use std::sync::Mutex;

const SESSION_COLUMNS: &str = "id, project_id, directory, agent, model_json, title, cost, tokens_json, time_created, time_updated, parent_id, location_json, metadata_json, permissions_json, time_archived";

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
    let parse = |i: usize| -> Option<Value> { row.get::<_, Option<String>>(i).ok().flatten().and_then(|m| serde_json::from_str::<Value>(&m).ok()) };
    let time_archived: Option<i64> = row.get(14)?;
    let mut v = serde_json::json!({
        "id": id, "projectID": project_id, "directory": directory, "agent": agent,
        "model": model, "title": title, "cost": cost, "tokens": tokens,
        "time": {"created": created, "updated": updated}
    });
    if let Some(pid) = parent_id { v["parentID"] = Value::String(pid); }
    if let Some(loc) = parse(11) { v["location"] = loc; }
    if let Some(md) = parse(12) { v["metadata"] = md; }
    if let Some(perms) = parse(13) { v["permissions"] = perms; }
    if let Some(ta) = time_archived { v["time"]["archived"] = Value::from(ta); }
    Ok(v)
}

/// Own SQLite DB (not upstream's). Sessions/messages/events persistence.
pub struct Db {
    pub conn: Mutex<Connection>,
}

impl Db {
    pub fn open(path: &Path) -> anyhow::Result<Self> {
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent).ok();
        }
        let conn = Connection::open(path).context("open sqlite")?;
        conn.execute_batch(
            "PRAGMA busy_timeout=5000;
             PRAGMA journal_mode=WAL;
             CREATE TABLE IF NOT EXISTS sessions (
               id TEXT PRIMARY KEY, project_id TEXT, directory TEXT, agent TEXT,
               model_json TEXT, title TEXT, cost REAL DEFAULT 0, tokens_json TEXT DEFAULT '{}',
               time_created INTEGER, time_updated INTEGER, archived INTEGER DEFAULT 0, parent_id TEXT, location_json TEXT, metadata_json TEXT, permissions_json TEXT, time_archived INTEGER);
             CREATE TABLE IF NOT EXISTS messages (
               id TEXT PRIMARY KEY, session_id TEXT NOT NULL, data_json TEXT NOT NULL, time_created INTEGER);
             CREATE INDEX IF NOT EXISTS idx_messages_session ON messages(session_id, time_created);
             CREATE TABLE IF NOT EXISTS events (
               seq INTEGER PRIMARY KEY AUTOINCREMENT, session_id TEXT, type TEXT, data_json TEXT, time_created INTEGER);",
        )?;
        // DBs created before `archived` existed: add the column (no-op if present).
        let _ = conn.execute("ALTER TABLE sessions ADD COLUMN archived INTEGER DEFAULT 0", []);
        for col in ["parent_id TEXT", "location_json TEXT", "metadata_json TEXT", "permissions_json TEXT", "time_archived INTEGER"] {
            let _ = conn.execute(&format!("ALTER TABLE sessions ADD COLUMN {col}"), []);
        }
        Ok(Self { conn: Mutex::new(conn) })
    }

    pub fn in_memory() -> anyhow::Result<Self> {
        let conn = Connection::open_in_memory()?;
        conn.execute_batch(
            "PRAGMA busy_timeout=5000;
             CREATE TABLE sessions (id TEXT PRIMARY KEY, project_id TEXT, directory TEXT, agent TEXT, model_json TEXT, title TEXT, cost REAL DEFAULT 0, tokens_json TEXT DEFAULT '{}', time_created INTEGER, time_updated INTEGER, archived INTEGER DEFAULT 0, parent_id TEXT, location_json TEXT, metadata_json TEXT, permissions_json TEXT, time_archived INTEGER);
             CREATE TABLE messages (id TEXT PRIMARY KEY, session_id TEXT NOT NULL, data_json TEXT NOT NULL, time_created INTEGER);
             CREATE TABLE events (seq INTEGER PRIMARY KEY AUTOINCREMENT, session_id TEXT, type TEXT, data_json TEXT, time_created INTEGER);",
        )?;
        Ok(Self { conn: Mutex::new(conn) })
    }

    pub fn upsert_session(&self, s: &Value) -> anyhow::Result<()> {
        let c = self.conn.lock().unwrap();
        c.execute(
            "INSERT INTO sessions(id,project_id,directory,agent,model_json,title,cost,tokens_json,time_created,time_updated,parent_id,location_json,metadata_json,permissions_json,time_archived)
             VALUES(?1,?2,?3,?4,?5,?6,?7,?8,?9,?10,?11,?12,?13,?14,?15)
             ON CONFLICT(id) DO UPDATE SET agent=excluded.agent, model_json=excluded.model_json, title=excluded.title, tokens_json=excluded.tokens_json, time_updated=excluded.time_updated, parent_id=excluded.parent_id, location_json=excluded.location_json, metadata_json=excluded.metadata_json, permissions_json=excluded.permissions_json, time_archived=excluded.time_archived",
            rusqlite::params![
                s.get("id").and_then(|v| v.as_str()),
                s.get("projectID").and_then(|v| v.as_str()),
                s.get("directory").and_then(|v| v.as_str()),
                s.get("agent").and_then(|v| v.as_str()),
                s.get("model").map(|v| v.to_string()),
                s.get("title").and_then(|v| v.as_str()),
                s.get("cost").and_then(|v| v.as_f64()).unwrap_or(0.0),
                s.get("tokens").map(|v| v.to_string()),
                s.pointer("/time/created").and_then(|v| v.as_i64()).unwrap_or(0),
                s.pointer("/time/updated").and_then(|v| v.as_i64()).unwrap_or(0),
                s.get("parentID").and_then(|v| v.as_str()),
                s.get("location").map(|v| v.to_string()),
                s.get("metadata").map(|v| v.to_string()),
                s.get("permissions").map(|v| v.to_string()),
                s.pointer("/time/archived").and_then(|v| v.as_i64()),
            ],
        )?;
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

    /// Same JSON shape as `list_sessions` entries. Archived sessions are still
    /// returned here; only listing hides them.
    pub fn get_session(&self, id: &str) -> anyhow::Result<Option<Value>> {
        let c = self.conn.lock().unwrap();
        let sql = format!("SELECT {SESSION_COLUMNS} FROM sessions WHERE id = ?1");
        let mut stmt = c.prepare(&sql)?;
        let mut rows = stmt.query_map([id], session_from_row)?;
        Ok(rows.next().transpose()?)
    }

    /// Export a session as `{info, messages}`. `Ok(None)` when absent.
    pub fn export_session(&self, id: &str) -> anyhow::Result<Option<Value>> {
        let Some(info) = self.get_session(id)? else {
            return Ok(None);
        };
        let messages = self.list_messages(id)?;
        Ok(Some(serde_json::json!({"info": info, "messages": messages})))
    }

    /// Import an exported session (`{info, messages}`), returning its id.
    /// Idempotent by id: an existing `info.id` is returned unchanged, with
    /// neither the session row nor its messages modified. The payload is
    /// fully validated before anything is written, so a malformed import
    /// (missing `info`/`id`, non-array `messages`, a message without a
    /// string `id`, or a duplicated/already-stored message id) creates
    /// nothing.
    pub fn import_session(&self, data: &Value) -> anyhow::Result<String> {
        let info = data
            .get("info")
            .filter(|info| info.is_object())
            .context("import payload missing object `info`")?;
        let id = info
            .get("id")
            .and_then(|v| v.as_str())
            .filter(|id| !id.is_empty())
            .context("import `info` missing non-empty string `id`")?
            .to_owned();
        if data.get("messages").is_some_and(|messages| !messages.is_array()) {
            anyhow::bail!("import `messages` must be an array");
        }
        let messages: Vec<Value> = data.get("messages").and_then(|v| v.as_array()).cloned().unwrap_or_default();
        let mut seen = std::collections::HashSet::new();
        for message in &messages {
            let message_id = message
                .get("id")
                .and_then(|v| v.as_str())
                .filter(|mid| !mid.is_empty())
                .context("import message missing non-empty string `id`")?;
            if !seen.insert(message_id.to_owned()) {
                anyhow::bail!("import messages contain duplicate id `{message_id}`");
            }
        }

        if self.get_session(&id)?.is_some() {
            return Ok(id);
        }

        // `messages.id` is the global primary key: ids already stored
        // under another session would be stolen by INSERT OR REPLACE.
        if !seen.is_empty() {
            let conn = self.conn.lock().unwrap();
            for message_id in &seen {
                let owner: Option<String> = conn
                    .query_row("SELECT session_id FROM messages WHERE id = ?1", [message_id.as_str()], |r| {
                        r.get::<_, String>(0)
                    })
                    .optional()?;
                if owner.is_some() {
                    anyhow::bail!("import message id `{message_id}` already exists");
                }
            }
        }

        self.upsert_session(info)?;
        for message in &messages {
            self.insert_message(&id, message)?;
        }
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

    pub fn delete_session(&self, id: &str) -> anyhow::Result<()> {
        let c = self.conn.lock().unwrap();
        c.execute("DELETE FROM sessions WHERE id=?1", [id])?;
        c.execute("DELETE FROM messages WHERE session_id=?1", [id])?;
        Ok(())
    }

    pub fn insert_message(&self, session_id: &str, msg: &Value) -> anyhow::Result<()> {
        let c = self.conn.lock().unwrap();
        c.execute(
            "INSERT OR REPLACE INTO messages(id,session_id,data_json,time_created) VALUES(?1,?2,?3,?4)",
            rusqlite::params![
                msg.get("id").and_then(|v| v.as_str()),
                session_id,
                msg.to_string(),
                msg.pointer("/time/created").and_then(|v| v.as_i64()).unwrap_or(0)
            ],
        )?;
        Ok(())
    }

    pub fn list_messages(&self, session_id: &str) -> anyhow::Result<Vec<Value>> {
        let c = self.conn.lock().unwrap();
        let mut stmt = c.prepare("SELECT data_json FROM messages WHERE session_id=?1 ORDER BY time_created, id")?;
        let rows = stmt.query_map([session_id], |r| r.get::<_, String>(0))?;
        Ok(rows
            .map(|r| r.map(|s| serde_json::from_str::<Value>(&s).unwrap_or(Value::Null)))
            .collect::<rusqlite::Result<Vec<_>>>()?)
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

    pub fn insert_event(&self, session_id: Option<&str>, ty: &str, data: &Value) -> anyhow::Result<i64> {
        let created = data
            .pointer("/time/created")
            .and_then(|v| v.as_i64())
            .or_else(|| data.get("time_created").and_then(|v| v.as_i64()))
            .unwrap_or_else(now_ms);
        let c = self.conn.lock().unwrap();
        c.execute(
            "INSERT INTO events(session_id, type, data_json, time_created) VALUES(?1, ?2, ?3, ?4)",
            rusqlite::params![session_id, ty, data.to_string(), created],
        )?;
        Ok(c.last_insert_rowid())
    }

    /// Events with `seq > since_seq`, ASC by `seq`, at most `limit` of them.
    /// Shape: `{"seq", "sessionID", "type", "data", "time": {"created"}}`.
    pub fn list_events(&self, since_seq: i64, limit: usize) -> anyhow::Result<Vec<Value>> {
        let c = self.conn.lock().unwrap();
        let mut stmt = c.prepare(
            "SELECT seq, session_id, type, data_json, time_created FROM events \
             WHERE seq > ?1 ORDER BY seq ASC LIMIT ?2",
        )?;
        let limit = i64::try_from(limit).unwrap_or(i64::MAX);
        let rows = stmt.query_map(rusqlite::params![since_seq, limit], |r| {
            let seq: i64 = r.get(0)?;
            let session_id: Option<String> = r.get(1)?;
            let ty: Option<String> = r.get(2)?;
            let data: Value = r
                .get::<_, Option<String>>(3)?
                .and_then(|s| serde_json::from_str::<Value>(&s).ok())
                .unwrap_or(Value::Null);
            let created: i64 = r.get::<_, Option<i64>>(4)?.unwrap_or(0);
            Ok(serde_json::json!({
                "seq": seq, "sessionID": session_id, "type": ty, "data": data,
                "time": {"created": created}
            }))
        })?;
        Ok(rows.collect::<rusqlite::Result<Vec<_>>>()?)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_session(id: &str, created: i64) -> Value {
        serde_json::json!({
            "id": id, "projectID": "global", "directory": "/tmp", "agent": "build",
            "model": {"id": "m1", "providerID": "p1"}, "title": "hello", "cost": 0.5,
            "tokens": {"input": 1, "output": 2},
            "time": {"created": created, "updated": created + 10}
        })
    }

    fn sample_message(id: &str, created: i64) -> Value {
        serde_json::json!({"id": id, "time": {"created": created}})
    }

    fn message_ids(msgs: &[Value]) -> Vec<&str> {
        msgs.iter().filter_map(|m| m.get("id").and_then(|v| v.as_str())).collect()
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
        assert_eq!(target.get_session("ses_1").unwrap(), source.get_session("ses_1").unwrap());
        assert_eq!(target.list_messages("ses_1").unwrap(), source.list_messages("ses_1").unwrap());
        assert_eq!(target.export_session("ses_1").unwrap(), Some(exported));
    }

    #[test]
    fn import_is_idempotent_by_id() {
        let db = Db::in_memory().unwrap();
        let first = serde_json::json!({
            "info": sample_session("ses_1", 100),
            "messages": [sample_message("msg_1", 1)],
        });
        assert_eq!(db.import_session(&first).unwrap(), "ses_1");

        // Same id, different title/message: existing session wins, unchanged.
        let mut changed_info = sample_session("ses_1", 100);
        changed_info["title"] = serde_json::json!("changed");
        let second = serde_json::json!({
            "info": changed_info,
            "messages": [sample_message("msg_2", 2)],
        });
        assert_eq!(db.import_session(&second).unwrap(), "ses_1");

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
        assert!(db.import_session(&clone).is_err());
        assert!(db.get_session("ses_2").unwrap().is_none());
        assert_eq!(message_ids(&db.list_messages("ses_1").unwrap()), ["msg_1"]);
    }
}
