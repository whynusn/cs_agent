//! Crash-safe disk outbox for relay deliveries (T4 event uplink).
//!
//! Mirrors the collector outbox: one JSON file per item, written via a
//! `.tmp` + rename so a crash never leaves a truncated record behind.

use std::collections::VecDeque;
use std::path::{Path, PathBuf};
use std::sync::Mutex;

#[derive(Debug, Default)]
struct OutboxState {
    index: VecDeque<PathBuf>,
}

/// Bounded file-per-item outbox used by the relay uplink.
///
/// The on-disk files stay the source of truth for crash safety, while an
/// in-memory FIFO index keeps `pop_oldest` O(1) instead of rescanning the
/// directory on every delivery attempt.
#[derive(Debug)]
pub struct RelayOutbox {
    directory: PathBuf,
    max_files: usize,
    state: Mutex<OutboxState>,
}

impl RelayOutbox {
    /// Create the outbox and index any persisted items oldest-first.
    pub fn new(directory: impl Into<PathBuf>, max_files: usize) -> Self {
        let directory = directory.into();
        let _ = std::fs::create_dir_all(&directory);
        let mut indexed: Vec<(PathBuf, std::time::SystemTime)> = std::fs::read_dir(&directory)
            .map(|entries| {
                entries
                    .flatten()
                    .map(|entry| entry.path())
                    .filter(|path| {
                        path.extension().and_then(|value| value.to_str()) == Some("json")
                    })
                    .map(|path| {
                        let modified = std::fs::metadata(&path)
                            .and_then(|metadata| metadata.modified())
                            .unwrap_or(std::time::UNIX_EPOCH);
                        (path, modified)
                    })
                    .collect()
            })
            .unwrap_or_default();
        indexed.sort_by(|left, right| left.1.cmp(&right.1).then_with(|| left.0.cmp(&right.0)));
        let index = indexed.into_iter().map(|(path, _)| path).collect();
        Self {
            directory,
            max_files: max_files.max(1),
            state: Mutex::new(OutboxState { index }),
        }
    }

    /// Atomically persist one JSON payload. Existing payloads are ignored.
    pub fn push(&self, value: &serde_json::Value) {
        let Ok(payload) = serde_json::to_vec(value) else {
            return;
        };
        let mut state = self
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let path = self.item_path(&payload);
        if path.exists() {
            return;
        }
        if let Some(position) = state.index.iter().position(|item| item == &path) {
            state.index.remove(position);
        }
        let temp = path.with_file_name(format!(
            "{}.tmp",
            path.file_name()
                .map(|name| name.to_string_lossy().into_owned())
                .unwrap_or_else(|| "item.json".to_string())
        ));
        if std::fs::write(&temp, &payload).is_err() {
            let _ = std::fs::remove_file(&temp);
            return;
        }
        if std::fs::rename(&temp, &path).is_err() {
            let _ = std::fs::remove_file(&temp);
            return;
        }
        state.index.push_back(path);
        self.enforce_limits(&mut state);
    }

    /// Return the oldest pending payload together with its file path.
    ///
    /// The item remains at the front of the index until `delete` or
    /// `dead_letter` is called, so a failed delivery retries the same item.
    pub fn pop_oldest(&self) -> Option<(PathBuf, serde_json::Value)> {
        let mut state = self
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        loop {
            let path = state.index.front()?.clone();
            let bytes = match std::fs::read(&path) {
                Ok(bytes) => bytes,
                Err(_) => {
                    state.index.pop_front();
                    continue;
                }
            };
            let value = serde_json::from_slice(&bytes).ok()?;
            return Some((path, value));
        }
    }

    /// Delete a successfully delivered item.
    pub fn delete(&self, path: &Path) {
        let mut state = self
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let _ = std::fs::remove_file(path);
        state.index.retain(|item| item != path);
    }

    /// Move an undeliverable item (rejected by the server) out of the queue.
    pub fn dead_letter(&self, path: &Path, status: u16) {
        let mut state = self
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let dir = self.directory.join("dead-letter");
        if std::fs::create_dir_all(&dir).is_err() {
            return;
        }
        let destination = dir.join(format!(
            "{}-{status}{}",
            path.file_stem()
                .map(|value| value.to_string_lossy().into_owned())
                .unwrap_or_else(|| "item".to_string()),
            path.extension()
                .map(|value| format!(".{}", value.to_string_lossy()))
                .unwrap_or_default()
        ));
        let _ = std::fs::rename(path, destination);
        state.index.retain(|item| item != path);
    }

    /// Number of pending items.
    pub fn len(&self) -> usize {
        let mut state = self
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        state.index.retain(|path| path.exists());
        state.index.len()
    }

    fn enforce_limits(&self, state: &mut OutboxState) {
        if state.index.len() <= self.max_files {
            return;
        }
        let overflow = self.directory.join("overflow");
        if std::fs::create_dir_all(&overflow).is_err() {
            return;
        }
        while state.index.len() > self.max_files {
            let Some(path) = state.index.pop_front() else {
                break;
            };
            if !path.exists() {
                continue;
            }
            let destination = overflow.join(
                path.file_name()
                    .unwrap_or_else(|| std::ffi::OsStr::new("item.json")),
            );
            if std::fs::rename(&path, &destination).is_err() {
                state.index.push_back(path);
                break;
            }
        }
    }

    fn item_path(&self, payload: &[u8]) -> PathBuf {
        self.directory
            .join(format!("{:032x}.json", hash_128(payload)))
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

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn temp_dir(name: &str) -> PathBuf {
        let path = std::env::temp_dir().join(format!(
            "csagent-relay-outbox-{name}-{}-{}",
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
    fn push_pop_delete_roundtrip() {
        let root = temp_dir("basic");
        let outbox = RelayOutbox::new(&root, 10);
        outbox.push(&json!({"batch_id": "b1"}));
        std::thread::sleep(std::time::Duration::from_millis(5));
        outbox.push(&json!({"batch_id": "b2"}));

        assert_eq!(outbox.len(), 2);
        let (path, value) = outbox.pop_oldest().expect("oldest");
        assert_eq!(value["batch_id"], "b1");
        outbox.delete(&path);
        assert_eq!(outbox.len(), 1);
        let (_, value) = outbox.pop_oldest().expect("second");
        assert_eq!(value["batch_id"], "b2");
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn pop_oldest_stays_at_front_until_deleted() {
        let root = temp_dir("retry");
        let outbox = RelayOutbox::new(&root, 10);
        outbox.push(&json!({"batch_id": "b1"}));
        std::thread::sleep(std::time::Duration::from_millis(5));
        outbox.push(&json!({"batch_id": "b2"}));

        let (first_path, first_value) = outbox.pop_oldest().expect("oldest");
        assert_eq!(first_value["batch_id"], "b1");
        let (again_path, again_value) = outbox.pop_oldest().expect("still oldest");
        assert_eq!(again_path, first_path);
        assert_eq!(again_value["batch_id"], "b1");
        outbox.delete(&first_path);
        let (_, second_value) = outbox.pop_oldest().expect("second");
        assert_eq!(second_value["batch_id"], "b2");
        assert_eq!(outbox.len(), 1);
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn dead_letter_and_missing_files_advance_without_rescanning_state() {
        let root = temp_dir("advance");
        let outbox = RelayOutbox::new(&root, 10);
        outbox.push(&json!({"batch_id": "b1"}));
        std::thread::sleep(std::time::Duration::from_millis(5));
        outbox.push(&json!({"batch_id": "b2"}));
        std::thread::sleep(std::time::Duration::from_millis(5));
        outbox.push(&json!({"batch_id": "b3"}));

        let (first_path, _) = outbox.pop_oldest().expect("oldest");
        outbox.dead_letter(&first_path, 400);
        let (second_path, second) = outbox.pop_oldest().expect("second");
        assert_eq!(second["batch_id"], "b2");
        std::fs::remove_file(&second_path).expect("simulate external cleanup");
        let (_, third) = outbox.pop_oldest().expect("third");
        assert_eq!(third["batch_id"], "b3");
        assert_eq!(outbox.len(), 1);
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn externally_removed_item_can_be_pushed_again() {
        let root = temp_dir("repush");
        let outbox = RelayOutbox::new(&root, 10);
        outbox.push(&json!({"batch_id": "b1"}));
        let (path, _) = outbox.pop_oldest().expect("oldest");
        std::fs::remove_file(&path).expect("remove file");
        outbox.push(&json!({"batch_id": "b1"}));
        assert_eq!(outbox.len(), 1);
        let (_, value) = outbox.pop_oldest().expect("repushed");
        assert_eq!(value["batch_id"], "b1");
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn reload_indexes_existing_files_oldest_first() {
        let root = temp_dir("reload");
        {
            let outbox = RelayOutbox::new(&root, 10);
            outbox.push(&json!({"batch_id": "b1"}));
            std::thread::sleep(std::time::Duration::from_millis(5));
            outbox.push(&json!({"batch_id": "b2"}));
        }
        let reopened = RelayOutbox::new(&root, 10);
        assert_eq!(reopened.len(), 2);
        let (_, first) = reopened.pop_oldest().expect("first after reopen");
        assert_eq!(first["batch_id"], "b1");
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn overflow_moves_oldest_items() {
        let root = temp_dir("overflow");
        let outbox = RelayOutbox::new(&root, 1);
        outbox.push(&json!({"n": 1}));
        std::thread::sleep(std::time::Duration::from_millis(5));
        outbox.push(&json!({"n": 2}));

        assert_eq!(outbox.len(), 1);
        assert!(root.join("overflow").read_dir().unwrap().count() >= 1);
        let (_, value) = outbox.pop_oldest().unwrap();
        assert_eq!(value["n"], 2);
        let _ = std::fs::remove_dir_all(&root);
    }
}
