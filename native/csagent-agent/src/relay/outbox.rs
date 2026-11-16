//! Crash-safe disk outbox for relay deliveries (T4 event uplink).
//!
//! Mirrors the collector outbox: one JSON file per item, written via a
//! `.tmp` + rename so a crash never leaves a truncated record behind.

use std::path::{Path, PathBuf};
use std::sync::Mutex;

/// Bounded file-per-item outbox used by the relay uplink.
#[derive(Debug)]
pub struct RelayOutbox {
    directory: PathBuf,
    max_files: usize,
    lock: Mutex<()>,
}

impl RelayOutbox {
    /// Create (and scan) the outbox directory.
    pub fn new(directory: impl Into<PathBuf>, max_files: usize) -> Self {
        let directory = directory.into();
        let _ = std::fs::create_dir_all(&directory);
        Self {
            directory,
            max_files: max_files.max(1),
            lock: Mutex::new(()),
        }
    }

    /// Atomically persist one JSON payload. Existing payloads are ignored.
    pub fn push(&self, value: &serde_json::Value) {
        let Ok(payload) = serde_json::to_vec(value) else {
            return;
        };
        let _guard = self
            .lock
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let path = self.item_path(&payload);
        if path.exists() {
            return;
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
        self.enforce_limits();
    }

    /// Return the oldest pending payload together with its file path.
    pub fn pop_oldest(&self) -> Option<(PathBuf, serde_json::Value)> {
        let (path, bytes) = self.oldest_file()?;
        let value = serde_json::from_slice(&bytes).ok()?;
        Some((path, value))
    }

    /// Delete a successfully delivered item.
    pub fn delete(&self, path: &Path) {
        let _guard = self
            .lock
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let _ = std::fs::remove_file(path);
    }

    /// Move an undeliverable item (rejected by the server) out of the queue.
    pub fn dead_letter(&self, path: &Path, status: u16) {
        let _guard = self
            .lock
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
    }

    /// Number of pending items.
    pub fn len(&self) -> usize {
        self.pending_files().len()
    }

    fn pending_files(&self) -> Vec<(PathBuf, std::time::SystemTime)> {
        let Ok(entries) = std::fs::read_dir(&self.directory) else {
            return Vec::new();
        };
        entries
            .flatten()
            .map(|entry| entry.path())
            .filter(|path| path.extension().and_then(|value| value.to_str()) == Some("json"))
            .map(|path| {
                let modified = std::fs::metadata(&path)
                    .and_then(|metadata| metadata.modified())
                    .unwrap_or(std::time::UNIX_EPOCH);
                (path, modified)
            })
            .collect()
    }

    fn oldest_file(&self) -> Option<(PathBuf, Vec<u8>)> {
        let _guard = self
            .lock
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let mut files = self.pending_files();
        files.sort_by_key(|(_, modified)| *modified);
        let (path, _) = files.into_iter().next()?;
        let bytes = std::fs::read(&path).ok()?;
        Some((path, bytes))
    }

    fn enforce_limits(&self) {
        let mut files = self.pending_files();
        if files.len() <= self.max_files {
            return;
        }
        let overflow = self.directory.join("overflow");
        if std::fs::create_dir_all(&overflow).is_err() {
            return;
        }
        files.sort_by_key(|(_, modified)| *modified);
        let excess = files.len() - self.max_files;
        for (path, _) in files.into_iter().take(excess) {
            let destination = overflow.join(
                path.file_name()
                    .unwrap_or_else(|| std::ffi::OsStr::new("item.json")),
            );
            let _ = std::fs::rename(&path, destination);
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
