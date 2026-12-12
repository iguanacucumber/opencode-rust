//! Event bus plus the V2 wire envelope.
//!
//! Matched schema: `V2Event` in the live server's
//! `GET /openapi.json` (`components/schemas/V2Event`), a discriminated
//! `anyOf` union of 107 variants. Every variant requires top-level
//! `id` (`Event.ID`, pattern `^evt_`), `type` (enum literal) and
//! `data` (object); 106 of 107 also require `created` (number), and
//! 48 durable variants additionally require
//! `durable: {aggregateID, seq, version}`. There is no top-level
//! `seq` on any variant — `seq` exists only inside `durable`.
//!
//! [`EventBus::envelope`] therefore emits exactly the common required
//! core `id` + `created` + `type` + `data`, with `sessionID` inside
//! `data` for session-scoped events. It omits `durable`, `metadata`
//! and `location`: the envelope has no inputs for them, and inventing
//! an aggregate ID or seq would fabricate durable state.

use serde_json::{Map, Value};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};
use tokio::sync::broadcast;

static EVENT_CTR: AtomicU64 = AtomicU64::new(0);

/// Fresh `Event.ID`: `evt_` prefix plus time/counter suffix.
fn event_id() -> String {
    let ctr = EVENT_CTR.fetch_add(1, Ordering::Relaxed);
    let stamp = SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_nanos()).unwrap_or(0);
    format!("evt_{stamp:032x}{ctr:016x}")
}

/// Milliseconds since the Unix epoch, as a JSON number (`created`).
fn created_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| i64::try_from(d.as_millis()).unwrap_or(i64::MAX))
        .unwrap_or(0)
}

#[derive(Clone)]
pub struct EventBus {
    tx: broadcast::Sender<Value>,
}

impl Default for EventBus {
    fn default() -> Self {
        Self::new()
    }
}

impl EventBus {
    pub fn new() -> Self {
        let (tx, _) = broadcast::channel(1024);
        Self { tx }
    }
    pub fn publish(&self, event: Value) {
        let _ = self.tx.send(event);
    }
    pub fn subscribe(&self) -> broadcast::Receiver<Value> {
        self.tx.subscribe()
    }

    /// Build a V2-shaped envelope without publishing it.
    ///
    /// `data` becomes the envelope's `data` object; when `session_id`
    /// is present it is merged in as `data.sessionID` (the explicit
    /// argument wins over any `sessionID` already in `data`). A
    /// non-object payload is preserved under a nested `data` key so
    /// the envelope `data` stays an object, and `Value::Null` becomes
    /// an empty object (plus `sessionID` when given).
    #[must_use]
    pub fn envelope(&self, ty: &str, session_id: Option<&str>, data: Value) -> Value {
        let mut inner = match data {
            Value::Object(map) => map,
            Value::Null => Map::new(),
            other => {
                let mut map = Map::new();
                map.insert("data".to_string(), other);
                map
            }
        };
        if let Some(session_id) = session_id {
            inner.insert("sessionID".to_string(), Value::String(session_id.to_string()));
        }
        serde_json::json!({
            "id": event_id(),
            "created": created_ms(),
            "type": ty,
            "data": Value::Object(inner),
        })
    }

    /// Build the initial `server.connected` payload sent as the first
    /// frame of every `GET /api/event` stream. Upstream's handler
    /// (`packages/server/src/handlers/event.ts`) frames exactly
    /// `{id, type, data: {stream}}` — this variant is the one `V2Event`
    /// member with no `created` field, so it bypasses [`Self::envelope`].
    /// The caller still has to seed it as the stream's first item.
    #[must_use]
    pub fn connected_envelope(&self, stream: &str) -> Value {
        serde_json::json!({
            "id": event_id(),
            "type": "server.connected",
            "data": {"stream": stream},
        })
    }

    pub fn session_event(&self, event_type: &str, session_id: &str, data: Value) {
        self.publish(self.envelope(event_type, Some(session_id), data));
    }

    /// Publish `session.text.delta`; `data` should carry the variant's
    /// required fields (`assistantMessageID`, `ordinal`, `delta`).
    pub fn text_delta(&self, session_id: &str, data: Value) {
        self.session_event("session.text.delta", session_id, data);
    }

    /// Publish `session.tool.success`; `data` should carry the
    /// variant's required fields (`assistantMessageID`, `id`,
    /// `content`, `executed`).
    pub fn tool_success(&self, session_id: &str, data: Value) {
        self.session_event("session.tool.success", session_id, data);
    }

    /// Publish `session.step.ended`; `data` should carry the variant's
    /// required fields (`assistantMessageID`, `finish`, `cost`,
    /// `tokens`).
    pub fn step_ended(&self, session_id: &str, data: Value) {
        self.session_event("session.step.ended", session_id, data);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn sorted_keys(v: &Value) -> Vec<String> {
        let mut keys: Vec<String> = v.as_object().expect("value is an object").keys().cloned().collect();
        keys.sort();
        keys
    }

    #[test]
    fn envelope_with_session_merges_session_id_into_object_data() {
        let bus = EventBus::new();
        let ev = bus.envelope("session.text.delta", Some("ses_1"), serde_json::json!({"delta": "hi"}));
        // Exact top-level keys: common V2 core only, no top-level seq/durable.
        assert_eq!(sorted_keys(&ev), ["created", "data", "id", "type"]);
        assert!(
            ev["id"].as_str().expect("id is a string").starts_with("evt_"),
            "id matches Event.ID pattern ^evt_"
        );
        assert!(ev["created"].is_number(), "created is a number");
        assert_eq!(ev["type"], "session.text.delta");
        assert_eq!(sorted_keys(&ev["data"]), ["delta", "sessionID"]);
        assert_eq!(ev["data"]["sessionID"], "ses_1");
        assert_eq!(ev["data"]["delta"], "hi");
    }

    #[test]
    fn envelope_without_session_leaves_data_untouched() {
        let bus = EventBus::new();
        let ev = bus.envelope("server.connected", None, serde_json::json!({"stream": "s1"}));
        assert_eq!(sorted_keys(&ev), ["created", "data", "id", "type"]);
        assert_eq!(ev["type"], "server.connected");
        assert_eq!(sorted_keys(&ev["data"]), ["stream"]);
        assert_eq!(ev["data"]["stream"], "s1");
    }

    #[test]
    fn envelope_wraps_non_object_payload_under_data_key() {
        let bus = EventBus::new();
        let ev = bus.envelope("session.text.delta", Some("ses_1"), json!("hi"));
        assert_eq!(sorted_keys(&ev), ["created", "data", "id", "type"]);
        assert_eq!(sorted_keys(&ev["data"]), ["data", "sessionID"]);
        assert_eq!(ev["data"]["data"], "hi");
        assert_eq!(ev["data"]["sessionID"], "ses_1");
    }

    #[test]
    fn envelope_null_payload_becomes_empty_object() {
        let bus = EventBus::new();
        let ev = bus.envelope("session.idle", None, Value::Null);
        assert_eq!(sorted_keys(&ev["data"]), Vec::<String>::new());
        let ev = bus.envelope("session.idle", Some("ses_1"), Value::Null);
        assert_eq!(sorted_keys(&ev["data"]), ["sessionID"]);
    }

    #[test]
    fn envelope_explicit_session_id_wins_over_payload() {
        let bus = EventBus::new();
        let ev = bus.envelope(
            "session.text.delta",
            Some("ses_new"),
            serde_json::json!({"sessionID": "ses_old", "delta": "x"}),
        );
        assert_eq!(sorted_keys(&ev["data"]), ["delta", "sessionID"]);
        assert_eq!(ev["data"]["sessionID"], "ses_new");
    }

    #[test]
    fn connected_envelope_matches_upstream_initial_frame() {
        let bus = EventBus::new();
        let ev = bus.connected_envelope("stream-1");
        // Exact upstream initial frame: id + type + data.stream, no created.
        assert_eq!(sorted_keys(&ev), ["data", "id", "type"]);
        assert!(ev["id"].as_str().expect("id is a string").starts_with("evt_"));
        assert_eq!(ev["type"], "server.connected");
        assert_eq!(sorted_keys(&ev["data"]), ["stream"]);
        assert_eq!(ev["data"]["stream"], "stream-1");
    }

    #[test]
    fn session_event_publishes_envelope() {
        let bus = EventBus::new();
        let mut rx = bus.subscribe();
        bus.session_event("session.created", "ses_9", serde_json::json!({"slug": "a"}));
        let ev = rx.try_recv().expect("session_event published");
        assert_eq!(sorted_keys(&ev), ["created", "data", "id", "type"]);
        assert_eq!(ev["type"], "session.created");
        assert_eq!(sorted_keys(&ev["data"]), ["sessionID", "slug"]);
        assert_eq!(ev["data"]["sessionID"], "ses_9");
    }

    #[test]
    fn typed_helpers_publish_spec_type_strings() {
        let bus = EventBus::new();
        let mut rx = bus.subscribe();

        bus.text_delta("ses_1", serde_json::json!({"delta": "hi"}));
        let ev = rx.try_recv().expect("text_delta published");
        assert_eq!(ev["type"], "session.text.delta");
        assert_eq!(sorted_keys(&ev), ["created", "data", "id", "type"]);
        assert_eq!(sorted_keys(&ev["data"]), ["delta", "sessionID"]);
        assert_eq!(ev["data"]["sessionID"], "ses_1");

        bus.tool_success("ses_1", serde_json::json!({"id": "call_1"}));
        let ev = rx.try_recv().expect("tool_success published");
        assert_eq!(ev["type"], "session.tool.success");
        assert_eq!(sorted_keys(&ev["data"]), ["id", "sessionID"]);
        assert_eq!(ev["data"]["sessionID"], "ses_1");

        bus.step_ended("ses_1", serde_json::json!({"finish": "stop"}));
        let ev = rx.try_recv().expect("step_ended published");
        assert_eq!(ev["type"], "session.step.ended");
        assert_eq!(sorted_keys(&ev["data"]), ["finish", "sessionID"]);
        assert_eq!(ev["data"]["sessionID"], "ses_1");
    }
}
