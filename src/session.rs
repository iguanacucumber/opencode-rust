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
        Self { registry, bus, db, directory, sessions: Mutex::new(HashMap::new()), cancelled: Mutex::new(HashSet::new()) }
    }

    pub fn default_model(&self) -> (String, String) {
        if let Some(m) = crate::config::load(&self.directory).model {
            if let Some((p, id)) = m.split_once('/') { return (p.into(), id.into()); }
        }
        match self.registry.models.first() {
            Some(m) => (m.provider_id.clone(), m.model_id.clone()),
            None => ("openrouter".into(), String::new()),
        }
    }

    pub fn create_session(&self, agent: Option<String>, model: Option<Value>, title: Option<String>) -> Value {
        let id = gen_id("ses");
        let (pid, mid) = model.as_ref()
            .and_then(|m| Some((m.get("providerID")?.as_str()?.to_string(), m.get("id")?.as_str()?.to_string())))
            .unwrap_or_else(|| self.default_model());
        let now = now_ms();
        let info = serde_json::json!({
            "id": id, "projectID": "global", "directory": self.directory,
            "agent": agent.unwrap_or_else(|| "build".into()),
            "model": {"id": mid, "providerID": pid},
            "title": title.unwrap_or_default(), "cost": 0,
            "tokens": {"input":0,"output":0,"reasoning":0,"cache":{"read":0,"write":0}},
            "time": {"created": now, "updated": now}
        });
        self.db.upsert_session(&info).ok();
        self.sessions.lock().unwrap().insert(id.clone(), SessionState { info: info.clone(), messages: Vec::new() });
        self.bus.session_event("session.created", &id, info.clone());
        info
    }

    pub fn get(&self, id: &str) -> Option<Value> {
        self.sessions.lock().unwrap().get(id).map(|s| s.info.clone())
    }

    pub fn list(&self) -> Vec<Value> {
        // memory first, then db-only sessions
        let mut out: Vec<Value> = self.sessions.lock().unwrap().values().map(|s| s.info.clone()).collect();
        if out.is_empty() { out = self.db.list_sessions().unwrap_or_default(); }
        out.sort_by_key(|s| -(s.pointer("/time/created").and_then(|v| v.as_i64()).unwrap_or(0)));
        out
    }

    pub fn delete(&self, id: &str) -> bool {
        self.db.delete_session(id).ok();
        self.sessions.lock().unwrap().remove(id).is_some()
    }

    pub fn messages(&self, id: &str) -> Vec<Value> {
        if let Some(s) = self.sessions.lock().unwrap().get(id) { return s.messages.clone(); }
        self.db.list_messages(id).unwrap_or_default()
    }

    fn push_message(&self, session_id: &str, msg: Value) {
        self.db.insert_message(session_id, &msg).ok();
        if let Some(s) = self.sessions.lock().unwrap().get_mut(session_id) { s.messages.push(msg); }
    }

    fn to_chat(&self, session_id: &str) -> Vec<ChatMessage> {
        let mut out = Vec::new();
        for m in self.messages(session_id) {
            let role = m.get("role").and_then(|v| v.as_str()).unwrap_or("user").to_string();
            match role.as_str() {
                "user" => {
                    let text = m.pointer("/content/0/text").and_then(|v| v.as_str()).unwrap_or("").to_string();
                    // parts may hold multiple texts
                    if let Some(parts) = m.get("content").and_then(|v| v.as_array()) {
                        let joined = parts.iter().filter_map(|p| p.get("text").and_then(|t| t.as_str())).collect::<Vec<_>>().join("\n");
                        out.push(ChatMessage::text("user", if joined.is_empty() { text } else { joined }));
                    } else { out.push(ChatMessage::text("user", text)); }
                }
                "assistant" => {
                    let text = m.pointer("/content/0/text").and_then(|v| v.as_str()).unwrap_or("");
                    let mut cm = ChatMessage::text("assistant", text.to_string());
                    if let Some(parts) = m.get("content").and_then(|v| v.as_array()) {
                        let calls: Vec<Value> = parts.iter().filter(|p| p.get("type").and_then(|t| t.as_str()) == Some("tool"))
                            .map(|p| serde_json::json!({"id": p.get("id"), "type":"function",
                                "function":{"name": p.get("name"), "arguments": p.get("input").map(|i| i.to_string()).unwrap_or_default()}})).collect();
                        if !calls.is_empty() { cm.tool_calls = Some(Value::Array(calls)); }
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
                _ => {}
            }
        }
        out
    }

    /// Run prompt: executes tool loop server-side until model stops calling tools.
    pub async fn run_prompt(&self, session_id: &str, text: String) -> anyhow::Result<Value> {
        let info = self.get(session_id).context("session not found")?;
        let agent = info.get("agent").and_then(|v| v.as_str()).unwrap_or("build").to_string();
        let (pid, mid) = {
            let m = info.get("model").cloned().unwrap_or(Value::Null);
            (m.get("providerID").and_then(|v| v.as_str()).unwrap_or("openrouter").to_string(),
             m.get("id").and_then(|v| v.as_str()).unwrap_or("").to_string())
        };
        let model = self.registry.model(&pid, &mid).context("model not found")?;
        let provider = self.registry.get(&pid).context("provider not found")?;
        let cwd = PathBuf::from(&self.directory);

        let user_msg = serde_json::json!({
            "id": gen_id("msg"), "sessionID": session_id, "role": "user",
            "agent": agent, "model": {"id": mid, "providerID": pid},
            "content": [{"type":"text","text": text}],
            "time": {"created": now_ms()}
        });
        self.push_message(session_id, user_msg);
        self.bus.session_event("session.inbox.delivered", session_id, serde_json::json!({}));

        let tool_defs = tools::tool_defs();
        let mut last_assistant = Value::Null;

        for _step in 0..50 {
            if self.cancelled.lock().unwrap().contains(session_id) { break; }
            let msgs = self.to_chat(session_id);
            let mut stream = provider.stream_chat(&model, &msgs, &tool_defs, session_id).await?;
            let mut text_out = String::new();
            let mut reasoning_out = String::new();
            let mut calls: HashMap<usize, (String, String, String)> = HashMap::new(); // idx -> (id,name,args)
            let mut usage = Value::Null;
            while let Some(ev) = stream.next().await {
                match ev? {
                    StreamEvent::TextDelta(t) => { text_out.push_str(&t); self.bus.session_event("session.text.delta", session_id, serde_json::json!({"delta": t})); }
                    StreamEvent::ReasoningDelta(t) => { reasoning_out.push_str(&t); }
                    StreamEvent::ToolCallDelta { index, id, name, args_delta } => {
                        let e = calls.entry(index).or_insert_with(|| (String::new(), String::new(), String::new()));
                        if let Some(i) = id { e.0 = i; }
                        if let Some(n) = name { e.1 = n; }
                        e.2.push_str(&args_delta);
                    }
                    StreamEvent::Usage(u) => usage = u,
                    StreamEvent::Done { .. } => {}
                }
            }

            let mut content: Vec<Value> = Vec::new();
            if !reasoning_out.is_empty() { content.push(serde_json::json!({"type":"reasoning","text":reasoning_out})); }
            if !text_out.is_empty() { content.push(serde_json::json!({"type":"text","text":text_out})); }
            let mut ordered: Vec<_> = calls.into_iter().collect();
            ordered.sort_by_key(|(i, _)| *i);
            let mut call_list: Vec<(String, String, Value)> = Vec::new();
            for (_, (cid, name, args)) in ordered {
                let aval: Value = serde_json::from_str(&args).unwrap_or(Value::Object(Default::default()));
                if cid.is_empty() { call_list.push((gen_id("call"), name, aval)); }
                else { call_list.push((cid, name, aval)); }
            }
            for (cid, name, aval) in &call_list {
                content.push(serde_json::json!({"type":"tool","id":cid,"name":name,"input":aval,"state":{"status":"pending"}}));
            }

            let assistant = serde_json::json!({
                "id": gen_id("msg"), "sessionID": session_id, "role": "assistant",
                "agent": agent, "model": {"id": mid, "providerID": pid},
                "content": content, "cost": 0,
                "tokens": {"input": usage.get("prompt_tokens").cloned().unwrap_or(serde_json::json!(0)),
                           "output": usage.get("completion_tokens").cloned().unwrap_or(serde_json::json!(0))},
                "time": {"created": now_ms(), "completed": now_ms()}
            });
            self.push_message(session_id, assistant.clone());
            last_assistant = assistant;

            if call_list.is_empty() { break; }
            for (cid, name, aval) in &call_list {
                let result = tools::execute(name, aval, &cwd);
                let tool_msg = serde_json::json!({
                    "id": gen_id("msg"), "sessionID": session_id, "role": "tool",
                    "content": [{"type":"tool-result","id":cid,"name":name,"text":result,"input":aval}],
                    "time": {"created": now_ms()}
                });
                self.push_message(session_id, tool_msg);
                self.bus.session_event("session.tool.success", session_id, serde_json::json!({"tool": name, "callID": cid}));
            }
        }
        Ok(last_assistant)
    }
}
