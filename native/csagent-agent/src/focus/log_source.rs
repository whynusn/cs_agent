//! Qianniu native log watcher: filesystem change notifications and tail parsing.

#[cfg(windows)]
use std::path::PathBuf;

#[cfg(windows)]
use crate::config::AgentConfig;

use super::resolve::extract_conversation_id;
#[cfg(windows)]
use super::resolve::resolve_conversation_id;
#[cfg(windows)]
use super::*;

/// Single owner of app.log offset, pending tail and parsing state. Multiple
/// triggers may request a read, but only this reader touches the file state.
#[cfg(windows)]
pub(super) struct LogReader {
    path: Option<PathBuf>,
    position: u64,
    pending_tail: Vec<u8>,
    last_diag_at: Option<std::time::Instant>,
}

#[cfg(windows)]
impl LogReader {
    pub(super) fn new(config: &AgentConfig) -> Self {
        let path = config
            .qianniu_log_path
            .clone()
            .map(std::path::PathBuf::from)
            .or_else(default_qianniu_log_path);
        let position = path
            .as_ref()
            .and_then(|path| open_log_shared(path))
            .and_then(|file| file.metadata().ok())
            .map(|metadata| metadata.len())
            .unwrap_or(0);
        Self {
            path,
            position,
            pending_tail: Vec::new(),
            last_diag_at: None,
        }
    }

    pub(super) fn bootstrap(&self, context: &FocusContext) {
        let Some(path) = self.path.as_ref() else {
            return;
        };
        if let Some(conversation_id) = bootstrap_last_conversation(path) {
            context
                .focus_state
                .record_trace("bootstrap", conversation_id.clone());
            resolve_conversation_id(
                &context.config,
                &context.store,
                &context.focus_state,
                &context.overlay_state,
                &conversation_id,
                FocusSource::NativeLog,
            );
        }
    }

    /// Read newly appended log bytes. `origin` marks which trigger drove the
    /// read (`event` = directory notification, `poll` = fallback timer) so the
    /// trace shows which path actually delivered each switch. Returns whether
    /// new bytes were read.
    pub(super) fn read_tail(&mut self, context: &FocusContext, origin: &str) -> bool {
        use std::io::{Read, Seek, SeekFrom};
        use std::time::Instant;

        let Some(path) = self.path.as_ref() else {
            return false;
        };
        let started = Instant::now();
        let Some(mut file) = open_log_shared(path) else {
            self.trace_read_diagnostic(context, started, "open_failed", 0);
            return false;
        };
        let open_us = started.elapsed().as_micros() as u64;
        let file_length = file.metadata().map(|value| value.len()).unwrap_or(0);
        if file_length < self.position {
            // Rotated or truncated; start over with the new file.
            self.position = 0;
            self.pending_tail.clear();
        }
        if file_length == self.position {
            self.trace_read_diagnostic(context, started, "no_new_bytes", file_length);
            return false;
        }
        if file.seek(SeekFrom::Start(self.position)).is_err() {
            self.trace_read_diagnostic(context, started, "seek_failed", file_length);
            return false;
        }
        let mut bytes = Vec::new();
        if file.read_to_end(&mut bytes).is_err() {
            self.trace_read_diagnostic(context, started, "read_failed", file_length);
            return false;
        }
        let read_us = (started.elapsed().as_micros() as u64).saturating_sub(open_us);
        self.position += bytes.len() as u64;
        self.pending_tail.extend_from_slice(&bytes);
        if !bytes.is_empty() {
            context.focus_state.record_trace(
                "log_read",
                format!(
                    "src={origin} bytes={} open_us={open_us} read_us={read_us} total_us={}",
                    bytes.len(),
                    started.elapsed().as_micros() as u64
                ),
            );
        } else {
            self.trace_read_diagnostic(context, started, "read_empty", file_length);
            return false;
        }
        let complete_end = self
            .pending_tail
            .iter()
            .rposition(|byte| *byte == b'\n')
            .map(|index| index + 1)
            .unwrap_or(0);
        let complete_text = String::from_utf8_lossy(&self.pending_tail[..complete_end]);
        let tail_text = String::from_utf8_lossy(&self.pending_tail[complete_end..]);
        let mut conversation_id = None;
        let mut event_marker = None;
        for line in complete_text.lines() {
            if let Some((found, marker)) = extract_log_event(line) {
                conversation_id = Some(found);
                event_marker = Some(marker);
            }
        }
        if let Some((found, marker)) = extract_log_event(&tail_text) {
            if is_complete_conversation_id(&found) {
                conversation_id = Some(found);
                event_marker = Some(marker);
            }
        }
        self.pending_tail.drain(..complete_end);
        if let Some(conversation_id) = conversation_id {
            let marker = event_marker.unwrap_or("unknown-log-marker");
            context.focus_state.record_trace(
                "log_event",
                format!("src={origin} marker={marker} conversation_id={conversation_id}"),
            );
            resolve_conversation_id(
                &context.config,
                &context.store,
                &context.focus_state,
                &context.overlay_state,
                &conversation_id,
                FocusSource::NativeLog,
            );
        }
        true
    }

    /// Rate-limited diagnostic for reads that found nothing new or failed, so
    /// high-frequency directory events do not flood the 50-entry trace ring.
    fn trace_read_diagnostic(
        &mut self,
        context: &FocusContext,
        started: std::time::Instant,
        stage: &str,
        file_length: u64,
    ) {
        let now = std::time::Instant::now();
        if self
            .last_diag_at
            .is_some_and(|at| now.duration_since(at) < std::time::Duration::from_secs(1))
        {
            return;
        }
        self.last_diag_at = Some(now);
        context.focus_state.record_trace(
            "log_read_diag",
            format!(
                "stage={stage} elapsed_us={} file_len={file_length} pos={}",
                started.elapsed().as_micros() as u64,
                self.position
            ),
        );
    }
}

#[cfg(windows)]
enum LogWatchSignal {
    Changed,
    Unrelated,
    Timeout,
}

/// Async directory watcher backed by `ReadDirectoryChangesW`.
///
/// The buffer and OVERLAPPED are owned by the watcher so a pending read can
/// safely outlive the call while the watcher waits on its event.
#[cfg(windows)]
struct ReadDirectoryWatcher {
    directory: windows::Win32::Foundation::HANDLE,
    event: windows::Win32::Foundation::HANDLE,
    overlapped: Box<windows::Win32::System::IO::OVERLAPPED>,
    buffer: Box<[u32]>,
    armed: bool,
}

#[cfg(windows)]
impl ReadDirectoryWatcher {
    pub(super) fn new(path: &std::path::Path) -> Result<Self, String> {
        use std::os::windows::ffi::OsStrExt;
        use windows::core::PCWSTR;
        use windows::Win32::Foundation::CloseHandle;
        use windows::Win32::Storage::FileSystem::{
            CreateFileW, FILE_FLAG_BACKUP_SEMANTICS, FILE_FLAG_OVERLAPPED, FILE_LIST_DIRECTORY,
            FILE_SHARE_DELETE, FILE_SHARE_READ, FILE_SHARE_WRITE, OPEN_EXISTING,
        };
        use windows::Win32::System::Threading::{CreateEventW, ResetEvent};
        use windows::Win32::System::IO::OVERLAPPED;

        let parent = path.parent().unwrap_or_else(|| std::path::Path::new("."));
        let mut parent_wide: Vec<u16> = parent.as_os_str().encode_wide().collect();
        parent_wide.push(0);
        unsafe {
            let event = CreateEventW(None, true, false, PCWSTR::null())
                .map_err(|error| format!("CreateEventW failed: {error}"))?;
            let directory = match CreateFileW(
                PCWSTR::from_raw(parent_wide.as_ptr()),
                FILE_LIST_DIRECTORY.0,
                FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE,
                None,
                OPEN_EXISTING,
                FILE_FLAG_BACKUP_SEMANTICS | FILE_FLAG_OVERLAPPED,
                None,
            ) {
                Ok(handle) => handle,
                Err(error) => {
                    let _ = CloseHandle(event);
                    return Err(format!("open log directory failed: {error}"));
                }
            };
            let mut watcher = Self {
                directory,
                event,
                overlapped: Box::new(OVERLAPPED::default()),
                buffer: vec![0u32; 16_384].into_boxed_slice(),
                armed: false,
            };
            if let Err(error) = ResetEvent(event) {
                return Err(format!("ResetEvent failed: {error}"));
            }
            watcher.arm()?;
            Ok(watcher)
        }
    }

    fn arm(&mut self) -> Result<(), String> {
        use windows::Win32::Foundation::{GetLastError, ERROR_IO_PENDING};
        use windows::Win32::Storage::FileSystem::{
            ReadDirectoryChangesW, FILE_NOTIFY_CHANGE_FILE_NAME, FILE_NOTIFY_CHANGE_LAST_WRITE,
            FILE_NOTIFY_CHANGE_SIZE,
        };
        use windows::Win32::System::IO::OVERLAPPED;

        unsafe {
            windows::Win32::System::Threading::ResetEvent(self.event)
                .map_err(|error| format!("ResetEvent failed: {error}"))?;
            *self.overlapped = OVERLAPPED::default();
            self.overlapped.hEvent = self.event;
            let result = ReadDirectoryChangesW(
                self.directory,
                self.buffer.as_mut_ptr().cast(),
                (self.buffer.len() * size_of::<u32>()) as u32,
                false,
                FILE_NOTIFY_CHANGE_FILE_NAME
                    | FILE_NOTIFY_CHANGE_LAST_WRITE
                    | FILE_NOTIFY_CHANGE_SIZE,
                None,
                Some(&mut *self.overlapped),
                None,
            );
            if result.is_err() {
                let last_error = GetLastError();
                if last_error != ERROR_IO_PENDING {
                    self.armed = false;
                    return Err(format!("ReadDirectoryChangesW failed: {last_error:?}"));
                }
            }
            self.armed = true;
            Ok(())
        }
    }

    fn wait(&mut self, timeout_ms: u32) -> Result<LogWatchSignal, String> {
        use windows::Win32::System::Threading::WaitForSingleObject;
        use windows::Win32::System::IO::GetOverlappedResult;

        unsafe {
            if !self.armed {
                self.arm()?;
            }
            let waited = WaitForSingleObject(self.event, timeout_ms);
            if waited == windows::Win32::Foundation::WAIT_TIMEOUT {
                return Ok(LogWatchSignal::Timeout);
            }
            if waited != windows::Win32::Foundation::WAIT_OBJECT_0 {
                return Err(format!("directory event wait failed: {waited:?}"));
            }

            let mut transferred = 0u32;
            GetOverlappedResult(self.directory, &*self.overlapped, &mut transferred, false)
                .map_err(|error| format!("GetOverlappedResult failed: {error}"))?;
            self.armed = false;
            let related = self.buffer_contains_app_log(transferred);
            self.arm()?;
            Ok(if related {
                LogWatchSignal::Changed
            } else {
                LogWatchSignal::Unrelated
            })
        }
    }

    fn buffer_contains_app_log(&self, transferred: u32) -> bool {
        use windows::Win32::Storage::FileSystem::FILE_NOTIFY_INFORMATION;

        let byte_length = (transferred as usize).min(self.buffer.len() * size_of::<u32>());
        if byte_length < size_of::<FILE_NOTIFY_INFORMATION>() {
            return false;
        }
        let bytes = unsafe {
            std::slice::from_raw_parts(
                self.buffer.as_ptr().cast::<u8>(),
                self.buffer.len() * size_of::<u32>(),
            )
        };
        let mut offset = 0usize;
        loop {
            if offset + size_of::<FILE_NOTIFY_INFORMATION>() > byte_length {
                return false;
            }
            let information =
                unsafe { &*(bytes.as_ptr().add(offset) as *const FILE_NOTIFY_INFORMATION) };
            let character_count = (information.FileNameLength as usize) / 2;
            if character_count > 0 {
                let name_ptr = std::ptr::addr_of!(information.FileName) as *const u16;
                let name = unsafe { std::slice::from_raw_parts(name_ptr, character_count) };
                if String::from_utf16_lossy(name).eq_ignore_ascii_case("app.log") {
                    return true;
                }
            }
            let next = information.NextEntryOffset as usize;
            if next == 0 || offset + next >= byte_length {
                return false;
            }
            offset += next;
        }
    }
}

#[cfg(windows)]
impl Drop for ReadDirectoryWatcher {
    fn drop(&mut self) {
        use windows::Win32::Foundation::CloseHandle;

        unsafe {
            let _ = CloseHandle(self.event);
            let _ = CloseHandle(self.directory);
        }
    }
}

#[cfg(windows)]
pub(super) fn log_watcher_loop(
    context: FocusContext,
    sender: std::sync::mpsc::Sender<FocusTrigger>,
) {
    set_current_thread_priority_highest();

    let path = context
        .config
        .qianniu_log_path
        .clone()
        .map(std::path::PathBuf::from)
        .or_else(default_qianniu_log_path);
    let Some(path) = path else {
        context.focus_state.set_native_log_active(false);
        context.focus_state.set_resolved_source(
            FocusSource::NativeLog,
            None,
            "未找到千牛会话事件日志".to_string(),
        );
        return;
    };

    let retry_interval =
        std::time::Duration::from_millis(context.config.focus_log_poll_interval_ms);
    // The fallback poll cadence follows the configured poll interval. A 1s
    // floor here used to quantize switch latency to whole seconds whenever
    // the change notifications went quiet, so it was removed: waiting on an
    // event handle is a kernel wait and costs nothing at 250ms.
    let wait_timeout = context
        .config
        .focus_log_poll_interval_ms
        .min(u32::MAX as u64) as u32;
    eprintln!(
        "csagent-agent: qianniu log focus watching {} mode={}",
        path.display(),
        context.config.focus_watch_mode
    );

    let mut rdc_watcher = if context.config.focus_watch_mode != "find-first" {
        match ReadDirectoryWatcher::new(&path) {
            Ok(watcher) => {
                eprintln!("csagent-agent: qianniu log focus using async ReadDirectoryChangesW");
                context
                    .focus_state
                    .record_trace("watcher_started", "read-directory-changes");
                Some(watcher)
            }
            Err(error) => {
                eprintln!("csagent-agent: {error}");
                context.focus_state.record_trace("watcher_fallback", error);
                None
            }
        }
    } else {
        None
    };
    let mut find_first = if rdc_watcher.is_none() && context.config.focus_watch_mode != "rdcw" {
        open_change_notification(&path)
    } else {
        None
    };
    context
        .focus_state
        .set_native_log_active(rdc_watcher.is_some() || find_first.is_some());

    let mut last_changed_trigger = std::time::Instant::now();
    let mut last_fallback_read = std::time::Instant::now()
        - std::time::Duration::from_millis(context.config.focus_log_poll_interval_ms);
    loop {
        let mut signal = LogWatchSignal::Timeout;
        if let Some(watcher) = rdc_watcher.as_mut() {
            match watcher.wait(wait_timeout) {
                Ok(received) => signal = received,
                Err(error) => {
                    eprintln!("csagent-agent: async directory watch failed: {error}");
                    context.focus_state.record_trace("watcher_error", error);
                    rdc_watcher = None;
                    if context.config.focus_watch_mode != "rdcw" {
                        find_first = open_change_notification(&path);
                    }
                    context
                        .focus_state
                        .set_native_log_active(find_first.is_some());
                    continue;
                }
            }
        } else if let Some(change_handle) = find_first {
            let waited = unsafe {
                windows::Win32::System::Threading::WaitForSingleObject(change_handle, wait_timeout)
            };
            if waited == windows::Win32::Foundation::WAIT_OBJECT_0 {
                unsafe {
                    let _ = windows::Win32::Storage::FileSystem::FindNextChangeNotification(
                        change_handle,
                    );
                }
                signal = LogWatchSignal::Changed;
            }
        } else {
            context.focus_state.set_native_log_active(false);
            context.focus_state.set_resolved_source(
                FocusSource::NativeLog,
                None,
                "千牛日志目录监听不可用".to_string(),
            );
            std::thread::sleep(retry_interval);
            if context.config.focus_watch_mode != "find-first" {
                rdc_watcher = ReadDirectoryWatcher::new(&path).ok();
            }
            if rdc_watcher.is_none() && context.config.focus_watch_mode != "rdcw" {
                find_first = open_change_notification(&path);
            }
            context
                .focus_state
                .set_native_log_active(rdc_watcher.is_some() || find_first.is_some());
            continue;
        }

        // The watcher is only a trigger source. The orchestrator's LogReader
        // performs the read so file offsets and pending tails have one owner.
        match signal {
            LogWatchSignal::Changed => {
                last_changed_trigger = std::time::Instant::now();
                context
                    .focus_state
                    .record_trace("native_trigger_queued", "app.log");
                let _ = sender.send(FocusTrigger::NativeLogChanged);
            }
            LogWatchSignal::Timeout => {
                // Event sources stay primary. This bounded tail check is only
                // a liveness fallback; read_tail exits immediately when the
                // file length has not changed.
                if last_fallback_read.elapsed()
                    >= std::time::Duration::from_millis(context.config.focus_log_poll_interval_ms)
                {
                    last_fallback_read = std::time::Instant::now();
                    let _ = sender.send(FocusTrigger::NativeLogPoll);
                }
                // Some Qianniu builds stop delivering repeated RDCW signals.
                // Fall back to the broader FindFirst event; the LogReader still
                // filters unrelated files.
                if rdc_watcher.is_some()
                    && last_changed_trigger.elapsed() >= std::time::Duration::from_secs(5)
                {
                    last_changed_trigger = std::time::Instant::now();
                    drop(rdc_watcher.take());
                    if context.config.focus_watch_mode != "rdcw" {
                        find_first = open_change_notification(&path);
                    }
                    if find_first.is_some() {
                        context
                            .focus_state
                            .record_trace("watcher_fallback", "find-first-after-rdcw");
                    } else if context.config.focus_watch_mode != "find-first" {
                        context
                            .focus_state
                            .record_trace("watcher_recreated", "rdcw-no-signal-watchdog");
                        rdc_watcher = ReadDirectoryWatcher::new(&path).ok();
                    }
                    context
                        .focus_state
                        .set_native_log_active(rdc_watcher.is_some() || find_first.is_some());
                }
            }
            LogWatchSignal::Unrelated => {}
        }
    }
}

#[cfg(windows)]
fn open_change_notification(path: &std::path::Path) -> Option<windows::Win32::Foundation::HANDLE> {
    use std::os::windows::ffi::OsStrExt;
    use windows::core::PCWSTR;
    use windows::Win32::Storage::FileSystem::{
        FindFirstChangeNotificationW, FILE_NOTIFY_CHANGE_FILE_NAME, FILE_NOTIFY_CHANGE_LAST_WRITE,
        FILE_NOTIFY_CHANGE_SIZE,
    };

    let parent = path.parent().unwrap_or_else(|| std::path::Path::new("."));
    let mut parent_wide: Vec<u16> = parent.as_os_str().encode_wide().collect();
    parent_wide.push(0);
    let filter =
        FILE_NOTIFY_CHANGE_FILE_NAME | FILE_NOTIFY_CHANGE_LAST_WRITE | FILE_NOTIFY_CHANGE_SIZE;
    let handle = unsafe {
        FindFirstChangeNotificationW(PCWSTR::from_raw(parent_wide.as_ptr()), false, filter)
    };
    match handle {
        Ok(handle) => {
            eprintln!("csagent-agent: qianniu log focus using filesystem change events");
            focus_trace_static("watcher_started", "find-first-change");
            Some(handle)
        }
        Err(error) => {
            eprintln!("csagent-agent: qianniu log directory watch failed: {error}");
            None
        }
    }
}

#[cfg(windows)]
pub(super) fn focus_trace_static(event: &'static str, detail: &'static str) {
    // This is only used before the owned focus state is available on the
    // fallback path; the state itself records the successful watcher switch.
    eprintln!("csagent-agent: {event}: {detail}");
}

#[cfg(windows)]
fn open_log_shared(path: &std::path::Path) -> Option<std::fs::File> {
    use std::os::windows::fs::OpenOptionsExt;

    std::fs::OpenOptions::new()
        .read(true)
        .share_mode(0x0000_0001 | 0x0000_0002 | 0x0000_0004)
        .open(path)
        .ok()
}

#[cfg(windows)]
fn bootstrap_last_conversation(path: &std::path::Path) -> Option<String> {
    use std::io::{BufRead, BufReader};

    let file = open_log_shared(path)?;
    let mut reader = BufReader::new(file);
    let mut last = None;
    let mut raw_line = Vec::new();
    loop {
        raw_line.clear();
        match reader.read_until(b'\n', &mut raw_line) {
            Ok(0) => break,
            Ok(_) => {
                let line = String::from_utf8_lossy(&raw_line);
                if let Some((found, _marker)) = extract_log_event(&line) {
                    last = Some(found);
                }
            }
            Err(_) => break,
        }
    }
    last
}

#[cfg(windows)]
fn default_qianniu_log_path() -> Option<std::path::PathBuf> {
    let public_dir = std::env::var("PUBLIC").ok()?;
    Some(
        std::path::PathBuf::from(public_dir)
            .join("Documents")
            .join("AliWorkbench")
            .join("AliWorkbenchData")
            .join("System")
            .join("log")
            .join("app.log"),
    )
}

/// Extract the conversation id and the Qianniu marker that produced it.
#[cfg_attr(not(windows), allow(dead_code))]
pub(super) fn extract_log_event(line: &str) -> Option<(String, &'static str)> {
    if line.contains("SetActiveCid cid=") {
        return extract_after_marker(line, "SetActiveCid cid=").map(|id| (id, "SetActiveCid"));
    }
    if line.contains("im.uiutil.onConversationChange") {
        return extract_after_marker(line, "\"ccode\":\"").map(|id| (id, "onConversationChange"));
    }
    None
}

#[cfg_attr(not(windows), allow(dead_code))]
pub(super) fn extract_after_marker(line: &str, marker: &str) -> Option<String> {
    let start = line.find(marker)? + marker.len();
    let rest = &line[start..];
    let end = rest
        .find(['"', ' ', ',', ']', '}', ';'])
        .unwrap_or(rest.len());
    let value = rest[..end].trim();
    (!value.is_empty()).then(|| value.to_string())
}

/// Require the full seller-buyer conversation shape before acting on a log
/// line that may still be partially flushed to disk.
#[cfg_attr(not(windows), allow(dead_code))]
pub(super) fn is_complete_conversation_id(value: &str) -> bool {
    extract_conversation_id(&[value.to_string()]) == Some(value.to_string())
}
