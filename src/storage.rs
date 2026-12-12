use anyhow::Context;
use rusqlite::Connection;
use serde_json::Value;
use std::path::Path;
use std::sync::Mutex;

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
            "PRAGMA journal_mode=WAL;
             CREATE TABLE IF NOT EXISTS sessions (
               id TEXT PRIMARY KEY, project_id TEXT, directory TEXT, agent TEXT,
               model_json TEXT, title TEXT, cost REAL DEFAULT 0, tokens_json TEXT DEFAULT '{}',
               time_created INTEGER, time_updated INTEGER, archived INTEGER DEFAULT 0);
             CREATE TABLE IF NOT EXISTS messages (
               id TEXT PRIMARY KEY, session_id TEXT NOT NULL, data_json TEXT NOT NULL, time_created INTEGER);
             CREATE INDEX IF NOT EXISTS idx_messages_session ON messages(session_id, time_created);
             CREATE TABLE IF NOT EXISTS events (
               seq INTEGER PRIMARY KEY AUTOINCREMENT, session_id TEXT, type TEXT, data_json TEXT, time_created INTEGER);",
        )?;
        Ok(Self {
            conn: Mutex::new(conn),
        })
    }

    pub fn in_memory() -> anyhow::Result<Self> {
        let conn = Connection::open_in_memory()?;
        conn.execute_batch(
            "CREATE TABLE sessions (id TEXT PRIMARY KEY, project_id TEXT, directory TEXT, agent TEXT, model_json TEXT, title TEXT, cost REAL DEFAULT 0, tokens_json TEXT DEFAULT '{}', time_created INTEGER, time_updated INTEGER, archived INTEGER DEFAULT 0);
             CREATE TABLE messages (id TEXT PRIMARY KEY, session_id TEXT NOT NULL, data_json TEXT NOT NULL, time_created INTEGER);
             CREATE TABLE events (seq INTEGER PRIMARY KEY AUTOINCREMENT, session_id TEXT, type TEXT, data_json TEXT, time_created INTEGER);",
        )?;
        Ok(Self {
            conn: Mutex::new(conn),
        })
    }

    pub fn upsert_session(&self, s: &Value) -> anyhow::Result<()> {
        let c = self.conn.lock().unwrap();
        c.execute(
            "INSERT INTO sessions(id,project_id,directory,agent,model_json,title,cost,tokens_json,time_created,time_updated)
             VALUES(?1,?2,?3,?4,?5,?6,?7,?8,?9,?10)
             ON CONFLICT(id) DO UPDATE SET agent=excluded.agent, model_json=excluded.model_json, title=excluded.title, tokens_json=excluded.tokens_json, time_updated=excluded.time_updated",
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
            ],
        )?;
        Ok(())
    }

    pub fn list_sessions(&self) -> anyhow::Result<Vec<Value>> {
        let c = self.conn.lock().unwrap();
        let mut stmt = c.prepare("SELECT id,project_id,directory,agent,model_json,title,cost,tokens_json,time_created,time_updated FROM sessions ORDER BY time_created DESC")?;
        let rows = stmt.query_map([], |r| {
            Ok((
                r.get::<_, String>(0)?,
                r.get::<_, Option<String>>(1)?,
                r.get::<_, Option<String>>(2)?,
                r.get::<_, Option<String>>(3)?,
                r.get::<_, Option<String>>(4)?,
                r.get::<_, Option<String>>(5)?,
                r.get::<_, f64>(6)?,
                r.get::<_, String>(7)?,
                r.get::<_, i64>(8)?,
                r.get::<_, i64>(9)?,
            ))
        })?;
        let mut out = Vec::new();
        for row in rows {
            let (id, pid, dir, agent, model, title, cost, tokens, created, updated) = row?;
            out.push(serde_json::json!({
                "id": id, "projectID": pid, "directory": dir, "agent": agent,
                "model": model.and_then(|m| serde_json::from_str::<Value>(&m).ok()),
                "title": title, "cost": cost,
                "tokens": serde_json::from_str::<Value>(&tokens).unwrap_or(serde_json::json!({})),
                "time": {"created": created, "updated": updated}
            }));
        }
        Ok(out)
    }

    pub fn delete_session(&self, id: &str) -> anyhow::Result<()> {
        let c = self.conn.lock().unwrap();
        c.execute("DELETE FROM sessions WHERE id=?1", [id])?;
        c.execute("DELETE FROM messages WHERE session_id=?1", [id])?;
        Ok(())
    }

    pub fn insert_message(&self, session_id: &str, msg: &Value) -> anyhow::Result<()> {
        let c = self.conn.lock().unwrap();
        c.execute("INSERT OR REPLACE INTO messages(id,session_id,data_json,time_created) VALUES(?1,?2,?3,?4)",
            rusqlite::params![msg.get("id").and_then(|v| v.as_str()), session_id, msg.to_string(), msg.pointer("/time/created").and_then(|v| v.as_i64()).unwrap_or(0)])?;
        Ok(())
    }

    pub fn list_messages(&self, session_id: &str) -> anyhow::Result<Vec<Value>> {
        let c = self.conn.lock().unwrap();
        let mut stmt = c.prepare(
            "SELECT data_json FROM messages WHERE session_id=?1 ORDER BY time_created, id",
        )?;
        let rows = stmt.query_map([session_id], |r| r.get::<_, String>(0))?;
        let mut out = Vec::new();
        for r in rows {
            out.push(serde_json::from_str::<Value>(&r?).unwrap_or(Value::Null));
        }
        Ok(out)
    }
}
