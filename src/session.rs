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
        let id = gen_id("ses");
        let (pid, mid) = model
            .as_ref()
            .and_then(|m| Some((m.get("providerID")?.as_str()?.to_string(), m.get("id")?.as_str()?.to_string())))
            .unwrap_or_else(|| self.default_model());
        let now = now_ms();
        let info = serde_json::json!({
            "id": id, "projectID": "global", "directory": self.directory,
            "location": {"directory": self.directory},
            "agent": agent.unwrap_or_else(|| "build".into()),
            "model": {"id": mid, "providerID": pid},
            "title": title.unwrap_or_default(), "cost": 0,
            "tokens": {"input":0,"output":0,"reasoning":0,"cache":{"read":0,"write":0}},
            "time": {"created": now, "updated": now}
        });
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
        info
    }

    pub fn get(&self, id: &str) -> Option<Value> {
        self.sessions.lock().unwrap().get(id).map(|s| s.info.clone())
    }

    pub fn list(&self) -> Vec<Value> {
        // memory first, then db-only sessions
        let mut out: Vec<Value> = self.sessions.lock().unwrap().values().map(|s| s.info.clone()).collect();
        let have: std::collections::HashSet<String> = out.iter().filter_map(|s| s.get("id").and_then(|v| v.as_str()).map(|x| x.to_string())).collect();
        for s in self.db.list_sessions().unwrap_or_default() {
            let id = s.get("id").and_then(|v| v.as_str()).unwrap_or("");
            if !have.contains(id) { out.push(s); }
        }
        out.sort_by_key(|s| -(s.pointer("/time/created").and_then(|v| v.as_i64()).unwrap_or(0)));
        out
    }

    pub fn delete(&self, id: &str) -> bool {
        self.db.delete_session(id).ok();
        self.sessions.lock().unwrap().remove(id).is_some()
    }

    pub fn messages(&self, id: &str) -> Vec<Value> {
        if let Some(s) = self.sessions.lock().unwrap().get(id) {
            return s.messages.clone();
        }
        self.db.list_messages(id).unwrap_or_default()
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
