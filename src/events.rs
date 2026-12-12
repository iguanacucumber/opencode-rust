use serde_json::Value;
use tokio::sync::broadcast;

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
    pub fn session_event(&self, event_type: &str, session_id: &str, data: Value) {
        self.publish(serde_json::json!({
            "type": event_type,
            "data": { "sessionID": session_id, "data": data }
        }));
    }
}
