//! What the server tells its clients (#1359): one broadcast bus, read by the
//! WebSocket stream (`GET /api/events`) and by the webhook dispatcher
//! ([`crate::webhooks`]), so both see the same events in the same order.
//!
//! Event types:
//!
//! | Type | When | `data` |
//! |---|---|---|
//! | `collection.sync_started` | a collection's sync begins | `{trigger}` |
//! | `source.change_detected` | a sync found changes | `{added, changed, deleted}` |
//! | `document.queued` | a file waits to be (re)indexed | `{path}` |
//! | `document.started` | its conversion began | `{path}` |
//! | `document.progress` | a stage advanced | `{stage, chunks?}` |
//! | `document.indexed` | stored, searchable | `{path, chunks, renamed?}` |
//! | `document.failed` | it could not be indexed | `{path, error}` |
//! | `document.deleted` | removed with its chunks | `{path}` |
//! | `collection.sync_finished` | the sync ended | `{indexed, failed, deleted, unchanged, seconds, error?}` |
//! | `settings.changed` | settings were updated | `{keys}` |
//!
//! A slow subscriber that falls more than [`CAPACITY`] events behind loses
//! the oldest ones (the WebSocket says so with a `stream.lagged` event).

use serde::Serialize;
use serde_json::Value;
use tokio::sync::broadcast;

/// Events buffered per subscriber before the oldest are dropped.
pub const CAPACITY: usize = 4096;

/// One event as clients receive it (JSON).
#[derive(Debug, Clone, Serialize)]
pub struct Event {
    /// Unique per event (a webhook delivery carries it too).
    pub id: String,
    /// The event type, e.g. `document.indexed`.
    #[serde(rename = "type")]
    pub kind: String,
    /// RFC-3339 time it was published.
    pub ts: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub collection_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub document_id: Option<String>,
    /// The source URI the event is about.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub uri: Option<String>,
    /// Type-specific fields (see the module table).
    pub data: Value,
}

impl Event {
    /// A new event of `kind` with `data`.
    pub fn new(kind: &str, data: Value) -> Self {
        Event {
            id: crate::model::new_id(),
            kind: kind.to_string(),
            ts: crate::model::now_rfc3339(),
            collection_id: None,
            document_id: None,
            uri: None,
            data,
        }
    }

    /// Attach the collection.
    pub fn collection(mut self, id: impl Into<String>) -> Self {
        self.collection_id = Some(id.into());
        self
    }

    /// Attach the document.
    pub fn document(mut self, id: impl Into<String>) -> Self {
        self.document_id = Some(id.into());
        self
    }

    /// Attach the source URI.
    pub fn uri(mut self, uri: impl Into<String>) -> Self {
        self.uri = Some(uri.into());
        self
    }
}

/// Whether `kind` matches a subscription pattern: `*` (everything), an exact
/// type, or a family such as `document.*`.
pub fn matches(pattern: &str, kind: &str) -> bool {
    let pattern = pattern.trim();
    pattern == "*"
        || pattern == kind
        || pattern
            .strip_suffix(".*")
            .is_some_and(|family| kind.split('.').next() == Some(family))
}

/// The broadcast bus. Cloning shares the bus.
#[derive(Clone)]
pub struct EventBus {
    tx: broadcast::Sender<Event>,
}

impl Default for EventBus {
    fn default() -> Self {
        Self::new()
    }
}

impl EventBus {
    /// A bus buffering [`CAPACITY`] events per subscriber.
    pub fn new() -> Self {
        let (tx, _) = broadcast::channel(CAPACITY);
        EventBus { tx }
    }

    /// Publish; with no subscriber the event is simply dropped.
    pub fn publish(&self, event: Event) {
        tracing::debug!(kind = %event.kind, uri = ?event.uri, "event");
        let _ = self.tx.send(event);
    }

    /// A new subscription, starting with the next event published.
    pub fn subscribe(&self) -> broadcast::Receiver<Event> {
        self.tx.subscribe()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn patterns_match_types_and_families() {
        assert!(matches("*", "document.indexed"));
        assert!(matches("document.*", "document.indexed"));
        assert!(matches("document.indexed", "document.indexed"));
        assert!(!matches("document.*", "collection.sync_started"));
        assert!(!matches("document.failed", "document.indexed"));
        assert!(!matches("doc.*", "document.indexed"));
    }

    #[tokio::test]
    async fn subscribers_receive_in_order() {
        let bus = EventBus::new();
        let mut rx = bus.subscribe();
        bus.publish(Event::new("a.one", json!({})).collection("c"));
        bus.publish(Event::new("a.two", json!({"n": 2})));
        let first = rx.recv().await.unwrap();
        assert_eq!(first.kind, "a.one");
        assert_eq!(first.collection_id.as_deref(), Some("c"));
        let v = serde_json::to_value(rx.recv().await.unwrap()).unwrap();
        assert_eq!(v["type"], "a.two");
        assert_eq!(v["data"]["n"], 2);
        assert!(v.get("document_id").is_none());
    }
}
