//! Outbound event persistence and delivery: the crash-safe store, the
//! in-memory queue feeding the sender, and the authenticated HTTP client.

pub mod sender;
pub mod store;

pub use sender::Sender;
pub use store::{OutboxStats, OutboxStore};

use std::collections::VecDeque;
use std::sync::{Arc, Mutex};

use csagent_proto::PlatformEvent;

/// In-memory FIFO paired with the persistent outbox.
#[derive(Debug)]
pub struct EventQueue {
    queue: Mutex<VecDeque<PlatformEvent>>,
    outbox: Arc<OutboxStore>,
}

impl EventQueue {
    /// Create a queue paired with `outbox`.
    pub fn new(outbox: Arc<OutboxStore>) -> Self {
        Self {
            queue: Mutex::new(VecDeque::new()),
            outbox,
        }
    }

    /// Current in-memory queue length.
    pub fn len(&self) -> usize {
        self.queue
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .len()
    }

    /// Whether no event is waiting in memory.
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// Persist and enqueue a newly discovered event.
    pub fn enqueue_persisted(&self, event: PlatformEvent) {
        self.outbox.save(&event);
        self.push(event);
    }

    /// Enqueue an already-persisted startup event.
    pub fn enqueue_memory(&self, event: PlatformEvent) {
        self.push(event);
    }

    /// Put a failed event back at the end of the queue.
    pub fn requeue(&self, event: PlatformEvent) {
        self.push(event);
    }

    /// Remove one event for delivery.
    pub fn try_dequeue(&self) -> Option<PlatformEvent> {
        self.queue
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .pop_front()
    }

    /// Remove up to `max` events for one batched delivery, preserving FIFO order.
    pub fn try_dequeue_batch(&self, max: usize) -> Vec<PlatformEvent> {
        if max == 0 {
            return Vec::new();
        }
        let mut queue = self
            .queue
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let count = max.min(queue.len());
        queue.drain(..count).collect()
    }

    /// Current persistent outbox statistics.
    pub fn stats(&self) -> OutboxStats {
        self.outbox.stats()
    }

    /// Delete an event after successful delivery.
    pub fn delete(&self, event_id: &str) {
        self.outbox.delete(event_id);
    }

    /// Reload all persisted events into memory, replacing any pending items.
    pub fn load_persisted(&self) -> usize {
        self.clear();
        let mut loaded = 0;
        for event in self.outbox.load() {
            self.enqueue_memory(event);
            loaded += 1;
        }
        loaded
    }

    /// Remove all in-memory pending events without deleting their files.
    pub fn clear(&self) {
        self.queue
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clear();
    }

    fn push(&self, event: PlatformEvent) {
        self.queue
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .push_back(event);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use csagent_proto::{Actor, MessageContent, PlatformEventPayload};
    use std::path::PathBuf;

    fn event(id: &str) -> PlatformEvent {
        PlatformEvent {
            schema_version: csagent_proto::PROTOCOL_VERSION.to_string(),
            event_id: id.to_string(),
            message_type: "platform.message.created".to_string(),
            producer: "csagent-native-collector".to_string(),
            producer_instance: "test".to_string(),
            trace_id: None,
            causation_id: None,
            occurred_at: "2026-01-01T00:00:00.000Z".to_string(),
            sent_at: "2026-01-01T00:00:00.000Z".to_string(),
            sequence: 1,
            idempotency_key: id.to_string(),
            payload: PlatformEventPayload {
                platform: "taobao".to_string(),
                shop_id: "shop-1".to_string(),
                account_id: Some("op-1".to_string()),
                buyer_id: None,
                customer_profile: None,
                conversation_id: Some("conv-1".to_string()),
                actor: Some(Actor {
                    actor_type: "customer".to_string(),
                    id: "buyer-1".to_string(),
                }),
                message: Some(MessageContent {
                    source_message_id: id.to_string(),
                    message_type: "text".to_string(),
                    text: "hello".to_string(),
                    attachments: None,
                }),
                order: None,
                logistics: None,
                source: None,
            },
        }
    }

    fn temp_dir(name: &str) -> PathBuf {
        let path = std::env::temp_dir().join(format!(
            "csagent-outbox-{name}-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap_or_default()
                .as_nanos()
        ));
        let _ = std::fs::remove_dir_all(&path);
        path
    }

    #[test]
    fn saves_loads_and_deletes_events() {
        let root = temp_dir("basic");
        let outbox = OutboxStore::new(&root, 10, 1024 * 1024);
        outbox.save(&event("evt-1"));
        outbox.save(&event("evt-1"));
        std::thread::sleep(std::time::Duration::from_millis(5));
        outbox.save(&event("evt-2"));

        assert_eq!(outbox.stats().files, 2);
        let loaded = outbox.load();
        assert_eq!(loaded.len(), 2);
        assert_eq!(loaded[0].event_id, "evt-1");
        assert_eq!(loaded[1].event_id, "evt-2");

        outbox.delete("evt-1");
        assert_eq!(outbox.stats().files, 1);
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn moves_oldest_event_to_overflow_when_full() {
        let root = temp_dir("overflow");
        let outbox = OutboxStore::new(&root, 1, 1024 * 1024);
        outbox.save(&event("old"));
        std::thread::sleep(std::time::Duration::from_millis(5));
        outbox.save(&event("new"));

        assert_eq!(outbox.stats().files, 1);
        assert!(root.join("overflow").read_dir().unwrap().count() >= 1);
        assert_eq!(outbox.load()[0].event_id, "new");
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn try_dequeue_batch_respects_limit_and_fifo_order() {
        let root = temp_dir("batch");
        let outbox = Arc::new(OutboxStore::new(&root, 10, 1024 * 1024));
        let queue = EventQueue::new(outbox);
        for id in ["evt-1", "evt-2", "evt-3"] {
            queue.enqueue_memory(event(id));
        }
        let batch = queue.try_dequeue_batch(2);
        assert_eq!(
            batch
                .iter()
                .map(|item| item.event_id.as_str())
                .collect::<Vec<_>>(),
            vec!["evt-1", "evt-2"]
        );
        assert_eq!(queue.len(), 1);
        let rest = queue.try_dequeue_batch(10);
        assert_eq!(rest.len(), 1);
        assert_eq!(rest[0].event_id, "evt-3");
        assert!(queue.try_dequeue_batch(10).is_empty());
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn queue_persists_new_events_and_requeues_memory_only() {
        let root = temp_dir("queue");
        let outbox = Arc::new(OutboxStore::new(&root, 10, 1024 * 1024));
        let queue = EventQueue::new(outbox);
        queue.enqueue_persisted(event("queued"));
        assert_eq!(queue.len(), 1);
        assert_eq!(queue.load_persisted(), 1);
        let delivered = queue.try_dequeue().unwrap();
        queue.requeue(delivered);
        assert_eq!(queue.len(), 1);
        assert_eq!(queue.load_persisted(), 1);
        let _ = std::fs::remove_dir_all(&root);
    }
}
