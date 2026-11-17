//! Filesystem watchers: wake the scanner when Qianniu log files change.

use std::sync::{Arc, Mutex};

use crate::config::CollectorConfig;

use super::TriggerSignal;

#[cfg(windows)]
use std::sync::atomic::{AtomicBool, Ordering};

/// Optional filesystem watcher built on Windows change notifications.
#[cfg(windows)]
pub struct FileWatcher {
    config: Arc<Mutex<CollectorConfig>>,
    trigger: Arc<TriggerSignal>,
    running: Arc<AtomicBool>,
    worker: Option<std::thread::JoinHandle<()>>,
}

#[cfg(windows)]
impl FileWatcher {
    /// Create a disabled-but-ready watcher.
    pub fn new(config: Arc<Mutex<CollectorConfig>>, trigger: Arc<TriggerSignal>) -> Self {
        Self {
            config,
            trigger,
            running: Arc::new(AtomicBool::new(false)),
            worker: None,
        }
    }

    /// Start watchers for every configured path pattern.
    pub fn start(&mut self) {
        let (enabled, patterns) = {
            let config = self
                .config
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            (config.file_enabled, config.file_path_patterns.clone())
        };
        if !enabled || patterns.is_empty() || self.worker.is_some() {
            return;
        }
        self.running.store(true, Ordering::SeqCst);
        let trigger = self.trigger.clone();
        let running = self.running.clone();
        self.worker = Some(
            std::thread::Builder::new()
                .name("csagent-collector-file".to_string())
                .spawn(move || file_loop(patterns, trigger, running))
                .expect("spawn file watcher"),
        );
    }

    /// Stop all watchers.
    pub fn stop(&mut self) {
        self.running.store(false, Ordering::SeqCst);
        if let Some(worker) = self.worker.take() {
            let _ = worker.join();
        }
    }
}

#[cfg(windows)]
impl Drop for FileWatcher {
    fn drop(&mut self) {
        self.stop();
    }
}

#[cfg(not(windows))]
pub struct FileWatcher {
    status: Arc<Mutex<String>>,
}

#[cfg(not(windows))]
impl FileWatcher {
    /// Create a non-Windows placeholder watcher.
    pub fn new(_config: Arc<Mutex<CollectorConfig>>, _trigger: Arc<TriggerSignal>) -> Self {
        Self {
            status: Arc::new(Mutex::new("unsupported".to_string())),
        }
    }

    /// No filesystem watcher outside Windows.
    pub fn start(&mut self) {}

    /// No filesystem worker to stop outside Windows.
    pub fn stop(&mut self) {}
}
#[cfg(windows)]
fn file_loop(patterns: Vec<String>, trigger: Arc<TriggerSignal>, running: Arc<AtomicBool>) {
    use std::os::windows::ffi::OsStrExt;

    struct ChangeHandle {
        handle: windows::Win32::Foundation::HANDLE,
    }

    impl Drop for ChangeHandle {
        fn drop(&mut self) {
            unsafe {
                let _ =
                    windows::Win32::Storage::FileSystem::FindCloseChangeNotification(self.handle);
            }
        }
    }

    let mut watchers = Vec::new();
    for pattern in patterns {
        let expanded = expand_environment(&pattern);
        let path = std::path::Path::new(&expanded);
        let directory = if path.is_file() {
            path.parent().unwrap_or_else(|| std::path::Path::new("."))
        } else {
            path
        };
        if !directory.exists() && std::fs::create_dir_all(directory).is_err() {
            crate::logging::warn(
                "file.watch_failed",
                &[("path", &pattern), ("error", "create_directory_failed")],
            );
            continue;
        }
        let mut wide: Vec<u16> = directory.as_os_str().encode_wide().collect();
        wide.push(0);
        let filter = windows::Win32::Storage::FileSystem::FILE_NOTIFY_CHANGE_FILE_NAME
            | windows::Win32::Storage::FileSystem::FILE_NOTIFY_CHANGE_LAST_WRITE
            | windows::Win32::Storage::FileSystem::FILE_NOTIFY_CHANGE_SIZE;
        let handle = unsafe {
            windows::Win32::Storage::FileSystem::FindFirstChangeNotificationW(
                windows::core::PCWSTR::from_raw(wide.as_ptr()),
                false,
                filter,
            )
        };
        match handle {
            Ok(handle) => {
                crate::logging::info("file.watching", &[("path", &expanded)]);
                watchers.push(ChangeHandle { handle });
            }
            Err(error) => {
                crate::logging::warn(
                    "file.watch_failed",
                    &[("path", &pattern), ("error", &error.to_string())],
                );
            }
        }
    }

    while running.load(Ordering::SeqCst) {
        let mut signaled = false;
        for watcher in &watchers {
            let waited = unsafe {
                windows::Win32::System::Threading::WaitForSingleObject(watcher.handle, 250)
            };
            if waited == windows::Win32::Foundation::WAIT_OBJECT_0 {
                unsafe {
                    let _ = windows::Win32::Storage::FileSystem::FindNextChangeNotification(
                        watcher.handle,
                    );
                }
                trigger.signal("file");
                signaled = true;
            }
        }
        if watchers.is_empty() && !signaled {
            std::thread::sleep(std::time::Duration::from_millis(500));
        }
    }
}

pub(super) fn expand_environment(value: &str) -> String {
    let mut result = String::new();
    let mut cursor = 0usize;
    while let Some(relative_start) = value[cursor..].find('%') {
        let start = cursor + relative_start;
        result.push_str(&value[cursor..start]);
        let Some(relative_end) = value[start + 1..].find('%') else {
            result.push_str(&value[start..]);
            return result;
        };
        let end = start + 1 + relative_end;
        let name = &value[start + 1..end];
        result.push_str(&std::env::var(name).unwrap_or_else(|_| format!("%{name}%")));
        cursor = end + 1;
    }
    result.push_str(&value[cursor..]);
    result
}
