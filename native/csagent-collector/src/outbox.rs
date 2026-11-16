//! Persistent, bounded disk outbox for failed event deliveries.

use std::collections::VecDeque;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use csagent_proto::PlatformEvent;

use crate::logging;

/// Current active outbox size.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct OutboxStats {
    pub files: usize,
    pub bytes: u64,
}

/// Persistent outbox backed by one JSON file per event.
#[derive(Debug)]
pub struct OutboxStore {
    directory: PathBuf,
    max_files: usize,
    max_bytes: u64,
    state: Mutex<OutboxState>,
}

#[derive(Debug, Default)]
struct OutboxState {
    initialized: bool,
    count: usize,
    bytes: u64,
}

impl OutboxStore {
    /// Create the directory and size limits. Minimums avoid unbounded growth.
    pub fn new(directory: impl Into<PathBuf>, max_files: usize, max_bytes: u64) -> Self {
        let directory = directory.into();
        let _ = std::fs::create_dir_all(&directory);
        Self {
            directory,
            max_files: max_files.max(1),
            max_bytes: max_bytes.max(1024 * 1024),
            state: Mutex::new(OutboxState::default()),
        }
    }

    /// Current file and byte totals.
    pub fn stats(&self) -> OutboxStats {
        let mut state = self.lock();
        self.ensure_initialized(&mut state);
        OutboxStats {
            files: state.count,
            bytes: state.bytes,
        }
    }

    /// Atomically persist one event. Existing event IDs are ignored.
    pub fn save(&self, event: &PlatformEvent) {
        let Ok(payload) = serde_json::to_vec(event) else {
            logging::warn("outbox.serialize_failed", &[("event_id", &event.event_id)]);
            return;
        };
        let path = self.event_path(&event.event_id);
        if path.exists() {
            return;
        }
        let mut state = self.lock();
        self.ensure_initialized(&mut state);
        let temp = path.with_file_name(format!(
            "{}.tmp",
            path.file_name()
                .map(|name| name.to_string_lossy().into_owned())
                .unwrap_or_else(|| "event.json".to_string())
        ));
        if std::fs::write(&temp, &payload).is_err() {
            logging::warn("outbox.save_failed", &[("event_id", &event.event_id)]);
            return;
        }
        if std::fs::rename(&temp, &path).is_err() {
            let _ = std::fs::remove_file(&temp);
            logging::warn("outbox.save_failed", &[("event_id", &event.event_id)]);
            return;
        }
        state.count = state.count.saturating_add(1);
        state.bytes = state.bytes.saturating_add(payload.len() as u64);
        self.enforce_limits(&mut state, &path, payload.len() as u64);
    }

    /// Delete a successfully delivered event.
    pub fn delete(&self, event_id: &str) {
        let mut state = self.lock();
        self.ensure_initialized(&mut state);
        let path = self.event_path(event_id);
        let Ok(metadata) = std::fs::metadata(&path) else {
            return;
        };
        if std::fs::remove_file(&path).is_err() {
            return;
        }
        state.count = state.count.saturating_sub(1);
        state.bytes = state.bytes.saturating_sub(metadata.len());
    }

    /// Load persisted events oldest-first for retry after a restart.
    pub fn load(&self) -> Vec<PlatformEvent> {
        let Ok(entries) = std::fs::read_dir(&self.directory) else {
            return Vec::new();
        };
        let mut files: Vec<(PathBuf, std::time::SystemTime)> = entries
            .flatten()
            .map(|entry| entry.path())
            .filter(|path| path.extension().and_then(|value| value.to_str()) == Some("json"))
            .map(|path| {
                let modified = std::fs::metadata(&path)
                    .and_then(|metadata| metadata.modified())
                    .unwrap_or(std::time::UNIX_EPOCH);
                (path, modified)
            })
            .collect();
        files.sort_by_key(|(_, modified)| *modified);

        let mut events = Vec::new();
        for (path, _) in files {
            let parsed = std::fs::read(&path)
                .ok()
                .and_then(|bytes| serde_json::from_slice::<PlatformEvent>(&bytes).ok());
            match parsed {
                Some(event) => events.push(event),
                None => {
                    let file_name = path.to_string_lossy().into_owned();
                    logging::warn("outbox.load_failed", &[("file", &file_name)]);
                }
            }
        }
        events
    }

    fn enforce_limits(&self, state: &mut OutboxState, current: &Path, current_size: u64) {
        if state.count <= self.max_files && state.bytes <= self.max_bytes {
            return;
        }
        let overflow = self.directory.join("overflow");
        if std::fs::create_dir_all(&overflow).is_err() {
            return;
        }

        while state.count > self.max_files || state.bytes > self.max_bytes {
            let Some((oldest, oldest_size)) = self.oldest_file() else {
                break;
            };
            let mut destination = overflow.join(
                oldest
                    .file_name()
                    .unwrap_or_else(|| std::ffi::OsStr::new("event.json")),
            );
            if destination.exists() {
                let unique = format!(
                    "{}_{:x}.json",
                    oldest
                        .file_stem()
                        .map(|value| value.to_string_lossy().into_owned())
                        .unwrap_or_else(|| "event".to_string()),
                    crate::sender::uuid_like()
                );
                destination = overflow.join(unique);
            }
            if std::fs::rename(&oldest, &destination).is_err() {
                break;
            }
            state.count = state.count.saturating_sub(1);
            state.bytes = state.bytes.saturating_sub(oldest_size);
            let file_name = oldest.to_string_lossy().into_owned();
            let count_text = state.count.to_string();
            let bytes_text = state.bytes.to_string();
            logging::warn(
                "outbox.overflow_moved",
                &[
                    ("event_file", &file_name),
                    ("count", &count_text),
                    ("bytes", &bytes_text),
                ],
            );
            if oldest == current {
                break;
            }
            let _ = current_size;
        }
    }

    fn oldest_file(&self) -> Option<(PathBuf, u64)> {
        let entries = std::fs::read_dir(&self.directory).ok()?;
        let mut oldest: Option<(PathBuf, std::time::SystemTime, u64)> = None;
        for path in entries.flatten().map(|entry| entry.path()) {
            if path.extension().and_then(|value| value.to_str()) != Some("json") {
                continue;
            }
            let Ok(metadata) = std::fs::metadata(&path) else {
                continue;
            };
            let modified = metadata.modified().unwrap_or(std::time::UNIX_EPOCH);
            if oldest
                .as_ref()
                .map(|(_, old_time, _)| modified < *old_time)
                .unwrap_or(true)
            {
                oldest = Some((path, modified, metadata.len()));
            }
        }
        oldest.map(|(path, _, size)| (path, size))
    }

    fn ensure_initialized(&self, state: &mut OutboxState) {
        if state.initialized || !self.directory.exists() {
            return;
        }
        let Ok(entries) = std::fs::read_dir(&self.directory) else {
            state.initialized = true;
            return;
        };
        for path in entries.flatten().map(|entry| entry.path()) {
            if path.extension().and_then(|value| value.to_str()) != Some("json") {
                continue;
            }
            if let Ok(metadata) = std::fs::metadata(&path) {
                state.count = state.count.saturating_add(1);
                state.bytes = state.bytes.saturating_add(metadata.len());
            }
        }
        state.initialized = true;
    }

    fn event_path(&self, event_id: &str) -> PathBuf {
        self.directory
            .join(format!("{:032x}.json", hash_128(event_id.as_bytes())))
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, OutboxState> {
        self.state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }
}

fn hash_128(bytes: &[u8]) -> u128 {
    let mut high = 0xcbf2_9ce4_8422_2325u64;
    let mut low = 0x9e37_79b9_7f4a_7c15u64;
    for byte in bytes {
        high ^= u64::from(*byte);
        high = high.wrapping_mul(0x0000_0100_0000_01b3);
        low ^= u64::from(*byte).rotate_left(17);
        low = low.wrapping_mul(0x100_0000_00b3);
    }
    ((high as u128) << 64) | low as u128
}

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
