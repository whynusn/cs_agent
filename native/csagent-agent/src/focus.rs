//! UIA focus companion.
//!
//! This module is the interaction-layer binding required by the architecture:
//! it observes the conversation row currently selected in Qianniu, resolves
//! that observation against existing backend sessions, and changes only the
//! overlay presentation domain.  It never creates a backend session and never
//! starts or stops a decision.

#[cfg(windows)]
use std::collections::HashSet;
use std::collections::VecDeque;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::SystemTime;

use csagent_proto::FocusResolveRequest;

use crate::config::AgentConfig;
use crate::overlay::OverlayState;
use crate::store::Store;

/// Shared, canonical focus state used by HTTP ingestion and the overlay.
#[derive(Debug, Clone, Default)]
pub struct FocusSnapshot {
    pub session_key: Option<String>,
    pub status: String,
    pub source: Option<FocusSource>,
    pub updated_at: Option<SystemTime>,
}

#[derive(Debug, Default)]
struct FocusInner {
    session_key: Option<String>,
    status: String,
    source: Option<FocusSource>,
    updated_at: Option<SystemTime>,
}

/// One focus-pipeline event used to measure and diagnose switch latency.
#[derive(Debug, Clone)]
pub struct FocusTraceEntry {
    pub at_millis: u64,
    pub event: &'static str,
    pub detail: String,
}

fn unix_millis_now() -> u64 {
    SystemTime::now()
        .duration_since(SystemTime::UNIX_EPOCH)
        .map(|duration| duration.as_millis() as u64)
        .unwrap_or_default()
}

/// Source of a focus observation.  Native Qianniu conversation-change events
/// take precedence over a generic UIA selection because they carry the exact
/// canonical conversation id.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FocusSource {
    Uia,
    /// Early UIA hint used only to reduce wait time while the exact native
    /// log event is still pending. Native log events always override it.
    #[cfg_attr(not(windows), allow(dead_code))]
    UiaAssist,
    #[cfg_attr(not(windows), allow(dead_code))]
    NativeLog,
}

impl FocusSource {
    fn priority(self) -> u8 {
        match self {
            Self::Uia | Self::UiaAssist => 1,
            Self::NativeLog => 2,
        }
    }

    fn as_str(self) -> &'static str {
        match self {
            Self::Uia => "uia",
            Self::UiaAssist => "uia-assist",
            Self::NativeLog => "native-log",
        }
    }

    /// Why the observation arrived: a filesystem event or a timed UIA poll.
    fn trigger(self) -> &'static str {
        match self {
            Self::Uia | Self::UiaAssist => "timer-poll",
            Self::NativeLog => "file-event",
        }
    }
}

/// Focus state shared by the watcher, HTTP routes and overlay renderer.
#[derive(Debug, Default)]
pub struct FocusState {
    inner: Mutex<FocusInner>,
    native_log_active: AtomicBool,
    verbose_logging: AtomicBool,
    verbose_log_path: Mutex<Option<PathBuf>>,
    trace: Mutex<VecDeque<FocusTraceEntry>>,
}

impl FocusState {
    /// Create an empty focus state.
    pub fn new() -> Self {
        Self::default()
    }

    /// Return the currently resolved session key.
    pub fn current(&self) -> Option<String> {
        self.inner
            .lock()
            .ok()
            .and_then(|state| state.session_key.clone())
    }

    /// Return a point-in-time focus snapshot for diagnostics.
    pub fn snapshot(&self) -> FocusSnapshot {
        self.inner
            .lock()
            .map(|state| FocusSnapshot {
                session_key: state.session_key.clone(),
                status: state.status.clone(),
                source: state.source,
                updated_at: state.updated_at,
            })
            .unwrap_or_default()
    }

    /// Whether the exact native log source is currently available.
    ///
    /// When this is true, the low-value UIA polling companion can sleep and
    /// leave the desktop quiet. It resumes automatically if native logging
    /// becomes unavailable.
    #[cfg_attr(not(windows), allow(dead_code))]
    pub fn native_log_active(&self) -> bool {
        self.native_log_active.load(Ordering::Acquire)
    }

    #[cfg_attr(not(windows), allow(dead_code))]
    pub fn set_native_log_active(&self, active: bool) {
        self.native_log_active.store(active, Ordering::Release);
    }

    /// Whether detailed focus-switch logging is enabled.
    pub fn verbose_logging(&self) -> bool {
        self.verbose_logging.load(Ordering::Acquire)
    }

    /// Enable or disable detailed focus-switch logging at runtime.
    pub fn set_verbose_logging(&self, enabled: bool) {
        self.verbose_logging.store(enabled, Ordering::Release);
    }

    /// Set the append-only file used when verbose focus logging is enabled.
    pub fn set_verbose_log_path(&self, path: PathBuf) {
        if let Ok(mut target) = self.verbose_log_path.lock() {
            *target = Some(path);
        }
    }

    /// Emit a detailed stderr/file record only when the verbose switch is on.
    pub fn log_verbose(&self, event: &'static str, detail: &str) {
        if self.verbose_logging() {
            self.write_verbose_line(format!(
                "csagent-agent: focus-verbose at={} event={event} {detail}",
                unix_millis_now()
            ));
        }
    }

    fn write_verbose_line(&self, line: String) {
        eprintln!("{line}");
        let path = self
            .verbose_log_path
            .lock()
            .ok()
            .and_then(|target| target.clone());
        if let Some(path) = path {
            use std::io::Write;
            if let Ok(mut file) = std::fs::OpenOptions::new()
                .create(true)
                .append(true)
                .open(path)
            {
                let _ = writeln!(file, "{line}");
            }
        }
    }

    /// Record a bounded focus-pipeline diagnostic event.
    ///
    /// High-frequency directory notifications are kept in the bounded history
    /// but are not written to the verbose file; that file focuses on events
    /// which affect focus resolution or rendering.
    pub fn record_trace(&self, event: &'static str, detail: impl Into<String>) {
        let detail = detail.into();
        let at_millis = unix_millis_now();
        if self.verbose_logging() && event != "fs_event" {
            self.write_verbose_line(format!(
                "csagent-agent: focus-verbose at={at_millis} event={event} {detail}"
            ));
        }
        if let Ok(mut trace) = self.trace.lock() {
            trace.push_back(FocusTraceEntry {
                at_millis,
                event,
                detail,
            });
            while trace.len() > 50 {
                trace.pop_front();
            }
        }
    }

    /// Return recent focus-pipeline events, oldest first.
    pub fn trace(&self) -> Vec<FocusTraceEntry> {
        self.trace
            .lock()
            .map(|trace| trace.iter().cloned().collect())
            .unwrap_or_default()
    }

    /// Set focus from the UIA companion and report a presentation change.
    pub fn set_resolved(&self, session_key: Option<String>, status: String) -> bool {
        self.set_resolved_source(FocusSource::Uia, session_key, status)
    }

    /// Set focus from an evidence source, preserving a higher-priority source.
    pub fn set_resolved_source(
        &self,
        source: FocusSource,
        session_key: Option<String>,
        status: String,
    ) -> bool {
        self.set_resolved_source_inner(source, session_key, status, false)
    }

    /// Apply an early UIA hint before the exact native log event arrives.
    ///
    /// This intentionally bypasses source priority only when the selected
    /// session actually changes. A later native-log event still overrides it.
    #[cfg_attr(not(windows), allow(dead_code))]
    pub fn set_resolved_assist(&self, session_key: Option<String>, status: String) -> bool {
        let Some(session_key) = session_key else {
            return false;
        };
        self.set_resolved_source_inner(FocusSource::UiaAssist, Some(session_key), status, true)
    }

    fn set_resolved_source_inner(
        &self,
        source: FocusSource,
        session_key: Option<String>,
        status: String,
        force: bool,
    ) -> bool {
        let changed = {
            let mut inner = match self.inner.lock() {
                Ok(inner) => inner,
                Err(_) => return false,
            };
            let lower_priority = inner
                .source
                .is_some_and(|current| current.priority() > source.priority());
            if !force && lower_priority {
                false
            } else {
                let previous_session_key = inner.session_key.clone();
                let changed = previous_session_key != session_key;
                inner.session_key = session_key.clone();
                inner.status = status.clone();
                inner.source = Some(source);
                inner.updated_at = Some(SystemTime::now());
                if changed && self.verbose_logging() {
                    let kind = match (&previous_session_key, &session_key) {
                        (Some(_), Some(_)) => "session-switch",
                        (None, Some(_)) => "focus-gained",
                        (Some(_), None) => "focus-cleared",
                        (None, None) => "focus-refresh",
                    };
                    self.log_verbose(
                        "focus_switch",
                        &format!(
                            "kind={kind} source={} trigger={} previous={previous_session_key:?} current={session_key:?} status={status:?}",
                            source.as_str(),
                            source.trigger(),
                        ),
                    );
                }
                changed
            }
        };
        if changed {
            self.record_trace(
                "focus_resolved",
                format!(
                    "source={} trigger={} session_key={session_key:?}",
                    source.as_str(),
                    source.trigger(),
                ),
            );
        }
        changed
    }
}

/// One normalized selected-row observation from the Qianniu UIA tree.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
#[cfg_attr(not(windows), allow(dead_code))]
struct FocusObservation {
    selected_name: String,
    selected_value: String,
    automation_id: String,
    class_name: String,
    parent_name: String,
    parent_automation_id: String,
    rectangle: String,
    recent_texts: Vec<String>,
}

impl FocusObservation {
    #[cfg_attr(not(windows), allow(dead_code))]
    fn signature(&self) -> String {
        format!(
            "{}|{}|{}|{}|{}|{}|{}",
            self.selected_name,
            self.selected_value,
            self.automation_id,
            self.parent_name,
            self.parent_automation_id,
            self.class_name,
            self.rectangle,
        )
    }
}

/// Start the unified focus orchestrator.
///
/// The OS filesystem watcher, UIA callbacks and a future memory watcher all
/// send triggers to one orchestrator. The orchestrator owns the log-reader
/// state and dispatches the cheapest suitable probe for each trigger. Native
/// app.log remains the authoritative source; UIA/memory are assists.
pub fn spawn(
    config: AgentConfig,
    store: Arc<Store>,
    focus_state: Arc<FocusState>,
    overlay_state: Arc<Mutex<OverlayState>>,
) {
    if let Some(path) = config.focus_verbose_log_path.clone() {
        focus_state.set_verbose_log_path(path);
    }
    focus_state.set_verbose_logging(config.focus_verbose_log);
    #[cfg(windows)]
    {
        use std::sync::mpsc::channel;

        let (sender, receiver) = channel::<FocusTrigger>();
        let context = FocusContext {
            config: config.clone(),
            store,
            focus_state: focus_state.clone(),
            overlay_state,
            trigger_sender: sender.clone(),
        };
        let log_context = context.clone();
        let log_sender = sender.clone();
        std::thread::Builder::new()
            .name("csagent-qianniu-log-focus".to_string())
            .spawn(move || log_watcher_loop(log_context, log_sender))
            .ok();
        std::thread::Builder::new()
            .name("csagent-focus-orchestrator".to_string())
            .spawn(move || orchestrator_loop(context, receiver))
            .ok();
    }
    #[cfg(not(windows))]
    {
        let _ = (
            &config.focus_process_names,
            config.focus_poll_interval_ms,
            config.platform,
            config.shop_id,
            &config.operator_account,
            config.focus_log_poll_interval_ms,
            &config.qianniu_log_path,
            &store,
            &focus_state,
            &overlay_state,
        );
    }
}

/// Shared dependencies used by all focus triggers and probes.
#[cfg(windows)]
#[derive(Clone)]
struct FocusContext {
    config: AgentConfig,
    store: Arc<Store>,
    focus_state: Arc<FocusState>,
    overlay_state: Arc<Mutex<OverlayState>>,
    trigger_sender: std::sync::mpsc::Sender<FocusTrigger>,
}

/// Triggers enter one pool. A trigger never owns file offsets or parse state;
/// those belong to the corresponding data-source probe.
#[cfg(windows)]
#[derive(Debug, Clone)]
enum FocusTrigger {
    NativeLogChanged,
    #[allow(dead_code)]
    NativeLogPoll,
    Uia(UiaEventSignal),
    #[allow(dead_code)]
    MemoryHotRegionChanged,
    TimerFallback,
}

/// Reserved memory data-source probe. The trigger route is live, but scanning
/// stays disabled until a stable Qianniu focus-memory signature is validated.
#[cfg(windows)]
struct MemoryReader {
    enabled: bool,
    warned: bool,
}

#[cfg(windows)]
impl MemoryReader {
    fn new(enabled: bool) -> Self {
        Self {
            enabled,
            warned: false,
        }
    }

    fn scan_hot(&mut self, context: &FocusContext) {
        if !self.enabled {
            if !self.warned {
                self.warned = true;
                context.focus_state.record_trace(
                    "memory_probe_disabled",
                    "reason=no-validated-focus-signature",
                );
            }
            return;
        }
        // The route is intentionally conservative: an unvalidated full-process
        // scan could switch focus on stale historical conversation ids.
        context.focus_state.record_trace(
            "memory_probe_skipped",
            "reason=focus-signature-not-validated",
        );
    }
}

/// Single owner of app.log offset, pending tail and parsing state. Multiple
/// triggers may request a read, but only this reader touches the file state.
#[cfg(windows)]
struct LogReader {
    path: Option<PathBuf>,
    position: u64,
    pending_tail: Vec<u8>,
}

#[cfg(windows)]
impl LogReader {
    fn new(config: &AgentConfig) -> Self {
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
        }
    }

    fn bootstrap(&self, context: &FocusContext) {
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

    fn read_tail(&mut self, context: &FocusContext) {
        use std::io::{Read, Seek, SeekFrom};

        let Some(path) = self.path.as_ref() else {
            return;
        };
        let Some(mut file) = open_log_shared(path) else {
            return;
        };
        let file_length = file.metadata().map(|value| value.len()).unwrap_or(0);
        if file_length < self.position {
            // Rotated or truncated; start over with the new file.
            self.position = 0;
            self.pending_tail.clear();
        }
        if file_length == self.position {
            return;
        }
        if file.seek(SeekFrom::Start(self.position)).is_err() {
            return;
        }
        let mut bytes = Vec::new();
        if file.read_to_end(&mut bytes).is_err() {
            return;
        }
        self.position += bytes.len() as u64;
        self.pending_tail.extend_from_slice(&bytes);
        if !bytes.is_empty() {
            context
                .focus_state
                .record_trace("log_read", format!("bytes={}", bytes.len()));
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
                format!("marker={marker} conversation_id={conversation_id}"),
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
    fn new(path: &std::path::Path) -> Result<Self, String> {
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
fn set_current_thread_priority_highest() {
    use windows::Win32::System::Threading::{
        GetCurrentThread, SetThreadPriority, THREAD_PRIORITY_HIGHEST,
    };

    // Keep log-event handling responsive without polling the UI tree.
    unsafe {
        let _ = SetThreadPriority(GetCurrentThread(), THREAD_PRIORITY_HIGHEST);
    }
}

#[cfg(windows)]
fn log_watcher_loop(context: FocusContext, sender: std::sync::mpsc::Sender<FocusTrigger>) {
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
    let wait_timeout = context
        .config
        .focus_log_poll_interval_ms
        .max(1_000)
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
fn focus_trace_static(event: &'static str, detail: &'static str) {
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
fn extract_log_event(line: &str) -> Option<(String, &'static str)> {
    if line.contains("SetActiveCid cid=") {
        return extract_after_marker(line, "SetActiveCid cid=").map(|id| (id, "SetActiveCid"));
    }
    if line.contains("im.uiutil.onConversationChange") {
        return extract_after_marker(line, "\"ccode\":\"").map(|id| (id, "onConversationChange"));
    }
    None
}

#[cfg_attr(not(windows), allow(dead_code))]
fn extract_after_marker(line: &str, marker: &str) -> Option<String> {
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
fn is_complete_conversation_id(value: &str) -> bool {
    extract_conversation_id(&[value.to_string()]) == Some(value.to_string())
}

#[cfg_attr(not(windows), allow(dead_code))]
fn resolve_conversation_id(
    config: &AgentConfig,
    store: &Arc<Store>,
    focus_state: &FocusState,
    overlay_state: &Arc<Mutex<OverlayState>>,
    conversation_id: &str,
    source: FocusSource,
) {
    let request = FocusResolveRequest {
        platform: config.platform.clone(),
        shop_id: config.shop_id.clone(),
        conversation_id: Some(conversation_id.to_string()),
        account_id: Some(config.operator_account.clone()).filter(|value| !value.is_empty()),
        buyer_id: None,
        hint_text: None,
        recent_texts: Vec::new(),
    };
    let response = match store.resolve_focus(&request) {
        Ok(response) => response,
        Err(error) => {
            focus_state.set_resolved_source(source, None, format!("会话焦点解析失败: {error}"));
            render_focus_with_reset(store, overlay_state, focus_state, None, true);
            return;
        }
    };
    let status = if response.matched {
        format!("千牛会话焦点 · {conversation_id}")
    } else {
        format!("UIA 会话未匹配 · {conversation_id}")
    };
    let changed = focus_state.set_resolved_source(source, response.session_key.clone(), status);
    if changed {
        render_focus_with_reset(store, overlay_state, focus_state, None, true);
        focus_state.record_trace(
            "overlay_refresh_requested",
            format!("session_key={:?}", response.session_key),
        );
    } else {
        render_focus(store, overlay_state, focus_state, None);
    }
}

/// Render the overlay for the currently focused session.
///
/// `focused_customer_text` is the text from an event just accepted for this
/// exact session.  Pushes or texts belonging to other sessions never reach it.
pub fn render_focus(
    store: &Store,
    overlay_state: &Arc<Mutex<OverlayState>>,
    focus_state: &FocusState,
    focused_customer_text: Option<&str>,
) {
    let snapshot = focus_state.snapshot();
    let Some(session_key) = snapshot.session_key else {
        if let Ok(mut state) = overlay_state.lock() {
            // With no UIA match there is no presentation domain.  This is
            // deliberately empty instead of showing a globally newest push.
            *state = OverlayState {
                status: if snapshot.status.is_empty() {
                    "等待千牛会话".to_string()
                } else {
                    snapshot.status
                },
                ..OverlayState::default()
            };
        }
        return;
    };

    let latest_push = store.latest_push_for_session(&session_key).ok().flatten();
    let latest_customer_text = focused_customer_text
        .map(str::to_string)
        .or_else(|| {
            store
                .latest_customer_message_for_session(&session_key)
                .ok()
                .flatten()
        })
        .unwrap_or_default();

    if let Ok(mut state) = overlay_state.lock() {
        crate::overlay::apply_push(&mut state, latest_push.as_ref(), &latest_customer_text);
    }
}

fn extract_conversation_id(texts: &[String]) -> Option<String> {
    // Qianniu conversation ids are stable numeric seller-buyer pairs, usually
    // followed by a route suffix.  Avoid accepting arbitrary long numbers.
    for text in texts {
        let bytes = text.as_bytes();
        let mut index = 0;
        while index < bytes.len() {
            if !bytes[index].is_ascii_digit() {
                index += 1;
                continue;
            }
            let first_start = index;
            while index < bytes.len() && bytes[index].is_ascii_digit() {
                index += 1;
            }
            if index - first_start < 5 {
                continue;
            }
            // Optional decimal suffix (for example `12345.1`).
            if index + 1 < bytes.len() && bytes[index] == b'.' {
                let dot = index;
                let mut decimal = index + 1;
                while decimal < bytes.len() && bytes[decimal].is_ascii_digit() {
                    decimal += 1;
                }
                if decimal > index + 1 {
                    index = decimal;
                } else {
                    index = dot;
                }
            }
            if index >= bytes.len() || bytes[index] != b'-' {
                continue;
            }
            index += 1;
            let second_start = index;
            while index < bytes.len() && bytes[index].is_ascii_digit() {
                index += 1;
            }
            if index - second_start < 5 {
                continue;
            }
            if index + 1 < bytes.len() && bytes[index] == b'.' {
                let mut decimal = index + 1;
                while decimal < bytes.len() && bytes[decimal].is_ascii_digit() {
                    decimal += 1;
                }
                if decimal > index + 1 {
                    index = decimal;
                }
            }
            let mut end = index;
            if bytes.get(end) == Some(&b'#') {
                end += 1;
                while end < bytes.len()
                    && (bytes[end].is_ascii_alphanumeric()
                        || bytes[end] == b'@'
                        || bytes[end] == b'#'
                        || bytes[end] == b'.'
                        || bytes[end] == b'_'
                        || bytes[end] == b'-')
                {
                    end += 1;
                }
            }
            return Some(text[first_start..end].to_string());
        }
    }
    None
}

fn extract_buyer_id(texts: &[String], operator_account: &str) -> Option<String> {
    for text in texts {
        let bytes = text.as_bytes();
        let mut index = 0;
        while index + 2 < bytes.len() {
            let is_tb = (bytes[index] == b't' || bytes[index] == b'T')
                && (bytes[index + 1] == b'b' || bytes[index + 1] == b'B');
            let separator = bytes[index + 2] == b'_'
                || bytes[index + 2] == b'-'
                || bytes[index + 2].is_ascii_alphanumeric();
            if !is_tb || !separator {
                index += 1;
                continue;
            }
            let start = index;
            index += 2;
            while index < bytes.len()
                && (bytes[index].is_ascii_alphanumeric()
                    || bytes[index] == b'_'
                    || bytes[index] == b'-')
            {
                index += 1;
            }
            let candidate = &text[start..index];
            if candidate.len() >= 5
                && !candidate.eq_ignore_ascii_case(operator_account)
                && !candidate.eq_ignore_ascii_case("tb")
            {
                return Some(candidate.to_string());
            }
        }
    }
    None
}

#[cfg_attr(not(windows), allow(dead_code))]
fn focus_request_from_observation(
    config: &AgentConfig,
    observation: &FocusObservation,
) -> FocusResolveRequest {
    let mut texts = vec![
        observation.selected_value.clone(),
        observation.selected_name.clone(),
        observation.parent_name.clone(),
    ];
    texts.extend(observation.recent_texts.iter().cloned());
    texts.retain(|text| !text.trim().is_empty());
    texts.dedup();

    FocusResolveRequest {
        platform: config.platform.clone(),
        shop_id: config.shop_id.clone(),
        conversation_id: extract_conversation_id(&texts),
        buyer_id: extract_buyer_id(&texts, &config.operator_account),
        account_id: (!config.operator_account.is_empty()).then(|| config.operator_account.clone()),
        hint_text: texts.first().cloned(),
        recent_texts: texts.iter().take(8).cloned().collect(),
    }
}

#[cfg_attr(not(windows), allow(dead_code))]
fn resolve_observation(
    config: &AgentConfig,
    store: &Store,
    focus_state: &Arc<FocusState>,
    overlay_state: &Arc<Mutex<OverlayState>>,
    observation: &FocusObservation,
) {
    let request = focus_request_from_observation(config, observation);

    match store.resolve_focus(&request) {
        Ok(response) if response.matched => {
            let session_key = response.session_key.clone().unwrap_or_default();
            if session_key.is_empty() {
                focus_state.set_resolved(None, "UIA 匹配缺少 session_key".to_string());
            } else {
                let changed = focus_state.set_resolved(
                    Some(session_key),
                    format!("matched · {}", response.match_reason.join(",")),
                );
                render_focus_with_reset(store, overlay_state, focus_state, None, changed);
            }
        }
        Ok(response) => {
            let status = if response.candidates.is_empty() {
                "UIA 未匹配已知会话".to_string()
            } else {
                format!("UIA 焦点有 {} 个候选会话", response.candidates.len())
            };
            focus_state.set_resolved(None, status);
            render_focus_with_reset(store, overlay_state, focus_state, None, true);
        }
        Err(error) => {
            focus_state.set_resolved(None, format!("UIA 解析失败: {error}"));
            render_focus_with_reset(store, overlay_state, focus_state, None, true);
        }
    }
}

/// Use a UIA observation only as an early hint while native log events are
/// healthy. Unmatched observations never clear focus, and native log events
/// still override this source afterward.
#[cfg_attr(not(windows), allow(dead_code))]
fn resolve_observation_assist(
    config: &AgentConfig,
    store: &Store,
    focus_state: &Arc<FocusState>,
    overlay_state: &Arc<Mutex<OverlayState>>,
    observation: &FocusObservation,
    origin: &str,
) {
    let request = focus_request_from_observation(config, observation);
    let Ok(response) = store.resolve_focus(&request) else {
        return;
    };
    if !response.matched {
        return;
    }
    let Some(session_key) = response.session_key.clone().filter(|key| !key.is_empty()) else {
        return;
    };
    let trace_detail = format!(
        "origin={origin} interval_ms={} session_key={session_key:?}",
        config.focus_uia_assist_interval_ms
    );
    let changed = focus_state.set_resolved_assist(
        Some(session_key),
        format!("matched · {}", response.match_reason.join(",")),
    );
    if changed {
        focus_state.record_trace("uia_assist_switch", trace_detail);
        render_focus_with_reset(store, overlay_state, focus_state, None, true);
    }
}

/// Check whether the foreground window belongs to a configured focus process.
/// This keeps the optional UIA assist idle while the user works elsewhere.
#[cfg(windows)]
fn qianniu_foreground(config: &AgentConfig) -> bool {
    use windows::Win32::UI::WindowsAndMessaging::{GetForegroundWindow, GetWindowThreadProcessId};

    unsafe {
        let window = GetForegroundWindow();
        if window.is_invalid() {
            return false;
        }
        let mut process_id = 0u32;
        GetWindowThreadProcessId(window, Some(&mut process_id));
        process_id != 0 && target_pids(&config.focus_process_names).contains(&process_id)
    }
}

#[cfg_attr(not(windows), allow(dead_code))]
fn render_focus_with_reset(
    store: &Store,
    overlay_state: &Arc<Mutex<OverlayState>>,
    focus_state: &FocusState,
    focused_customer_text: Option<&str>,
    reset: bool,
) {
    if reset {
        if let Ok(mut state) = overlay_state.lock() {
            *state = OverlayState::default();
        }
    }
    render_focus(store, overlay_state, focus_state, focused_customer_text);
}

#[cfg(windows)]
use windows::core::implement;

/// UIA events are used as triggers for a bounded selected-row scan. This is
/// more reliable than trying to extract the conversation solely from the event
/// sender: CEF may raise focus/structure events even when it does not expose a
/// complete selection provider on the exact row.
#[cfg(windows)]
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
enum UiaEventKind {
    ElementSelected,
    IsSelectedChanged,
    StructureChanged,
    FocusChanged,
}

#[cfg(windows)]
impl UiaEventKind {
    fn as_str(self) -> &'static str {
        match self {
            Self::ElementSelected => "element-selected",
            Self::IsSelectedChanged => "is-selected-changed",
            Self::StructureChanged => "structure-changed",
            Self::FocusChanged => "focus-changed",
        }
    }
}

#[cfg(windows)]
#[derive(Debug, Clone)]
struct UiaEventSignal {
    kind: UiaEventKind,
    at_millis: u64,
}

#[cfg(windows)]
struct UiaEventBridge {
    sender: std::sync::Mutex<std::sync::mpsc::Sender<FocusTrigger>>,
}

#[cfg(windows)]
impl UiaEventBridge {
    fn signal(&self, kind: UiaEventKind) {
        if let Ok(sender) = self.sender.lock() {
            let _ = sender.send(FocusTrigger::Uia(UiaEventSignal {
                kind,
                at_millis: unix_millis_now(),
            }));
        }
    }
}

#[cfg(windows)]
#[implement(windows::Win32::UI::Accessibility::IUIAutomationEventHandler)]
struct UiaAutomationEventHandler {
    bridge: Arc<UiaEventBridge>,
}

#[cfg(windows)]
impl windows::Win32::UI::Accessibility::IUIAutomationEventHandler_Impl
    for UiaAutomationEventHandler_Impl
{
    fn HandleAutomationEvent(
        &self,
        _sender: windows::core::Ref<'_, windows::Win32::UI::Accessibility::IUIAutomationElement>,
        eventid: windows::Win32::UI::Accessibility::UIA_EVENT_ID,
    ) -> windows::core::Result<()> {
        if eventid == windows::Win32::UI::Accessibility::UIA_SelectionItem_ElementSelectedEventId {
            self.bridge.signal(UiaEventKind::ElementSelected);
        }
        Ok(())
    }
}

#[cfg(windows)]
#[implement(windows::Win32::UI::Accessibility::IUIAutomationPropertyChangedEventHandler)]
struct UiaPropertyChangedHandler {
    bridge: Arc<UiaEventBridge>,
}

#[cfg(windows)]
impl windows::Win32::UI::Accessibility::IUIAutomationPropertyChangedEventHandler_Impl
    for UiaPropertyChangedHandler_Impl
{
    fn HandlePropertyChangedEvent(
        &self,
        _sender: windows::core::Ref<'_, windows::Win32::UI::Accessibility::IUIAutomationElement>,
        propertyid: windows::Win32::UI::Accessibility::UIA_PROPERTY_ID,
        _newvalue: &windows::Win32::System::Variant::VARIANT,
    ) -> windows::core::Result<()> {
        if propertyid == windows::Win32::UI::Accessibility::UIA_SelectionItemIsSelectedPropertyId {
            self.bridge.signal(UiaEventKind::IsSelectedChanged);
        }
        Ok(())
    }
}

#[cfg(windows)]
#[implement(windows::Win32::UI::Accessibility::IUIAutomationStructureChangedEventHandler)]
struct UiaStructureChangedHandler {
    bridge: Arc<UiaEventBridge>,
}

#[cfg(windows)]
impl windows::Win32::UI::Accessibility::IUIAutomationStructureChangedEventHandler_Impl
    for UiaStructureChangedHandler_Impl
{
    fn HandleStructureChangedEvent(
        &self,
        _sender: windows::core::Ref<'_, windows::Win32::UI::Accessibility::IUIAutomationElement>,
        _changetype: windows::Win32::UI::Accessibility::StructureChangeType,
        _runtimeid: *const windows::Win32::System::Com::SAFEARRAY,
    ) -> windows::core::Result<()> {
        self.bridge.signal(UiaEventKind::StructureChanged);
        Ok(())
    }
}

#[cfg(windows)]
#[implement(windows::Win32::UI::Accessibility::IUIAutomationFocusChangedEventHandler)]
struct UiaFocusChangedHandler {
    bridge: Arc<UiaEventBridge>,
}

#[cfg(windows)]
impl windows::Win32::UI::Accessibility::IUIAutomationFocusChangedEventHandler_Impl
    for UiaFocusChangedHandler_Impl
{
    fn HandleFocusChangedEvent(
        &self,
        _sender: windows::core::Ref<'_, windows::Win32::UI::Accessibility::IUIAutomationElement>,
    ) -> windows::core::Result<()> {
        self.bridge.signal(UiaEventKind::FocusChanged);
        Ok(())
    }
}

/// Subscribe to selection, property, structure, and focus events. The cache
/// request is `None` because the handler only signals; the watcher performs
/// its own bounded read of the current selected row.
#[cfg(windows)]
unsafe fn subscribe_uia_events(
    automation: &windows::Win32::UI::Accessibility::IUIAutomation,
    window: &windows::Win32::UI::Accessibility::IUIAutomationElement,
    bridge: Arc<UiaEventBridge>,
) -> Result<(), String> {
    use windows::Win32::UI::Accessibility::{
        IUIAutomationEventHandler, IUIAutomationFocusChangedEventHandler,
        IUIAutomationPropertyChangedEventHandler, IUIAutomationStructureChangedEventHandler,
        TreeScope_Subtree, UIA_SelectionItemIsSelectedPropertyId,
        UIA_SelectionItem_ElementSelectedEventId,
    };

    let selection_handler: IUIAutomationEventHandler = UiaAutomationEventHandler {
        bridge: bridge.clone(),
    }
    .into();
    automation
        .AddAutomationEventHandler(
            UIA_SelectionItem_ElementSelectedEventId,
            window,
            TreeScope_Subtree,
            None,
            &selection_handler,
        )
        .map_err(|error| format!("AddAutomationEventHandler failed: {error}"))?;

    let property_handler: IUIAutomationPropertyChangedEventHandler = UiaPropertyChangedHandler {
        bridge: bridge.clone(),
    }
    .into();
    automation
        .AddPropertyChangedEventHandlerNativeArray(
            window,
            TreeScope_Subtree,
            None,
            &property_handler,
            &[UIA_SelectionItemIsSelectedPropertyId],
        )
        .map_err(|error| format!("AddPropertyChangedEventHandler failed: {error}"))?;

    let structure_handler: IUIAutomationStructureChangedEventHandler = UiaStructureChangedHandler {
        bridge: bridge.clone(),
    }
    .into();
    automation
        .AddStructureChangedEventHandler(window, TreeScope_Subtree, None, &structure_handler)
        .map_err(|error| format!("AddStructureChangedEventHandler failed: {error}"))?;

    let focus_handler: IUIAutomationFocusChangedEventHandler =
        UiaFocusChangedHandler { bridge }.into();
    automation
        .AddFocusChangedEventHandler(None, &focus_handler)
        .map_err(|error| format!("AddFocusChangedEventHandler failed: {error}"))?;

    Ok(())
}

/// Dedicated STA thread for UIA event callbacks. COM event callbacks generally
/// require a message pump; this thread also refreshes subscriptions when the
/// Qianniu top-level window handle changes.
#[cfg(windows)]
fn spawn_uia_event_listener(
    process_names: Vec<String>,
    bridge: Arc<UiaEventBridge>,
    status: Arc<Mutex<String>>,
) {
    std::thread::Builder::new()
        .name("csagent-uia-events".to_string())
        .spawn(move || {
            let result = unsafe { run_uia_event_listener(process_names, bridge, status.clone()) };
            if let Err(error) = result {
                if let Ok(mut status) = status.lock() {
                    *status = format!("failed: {error}");
                }
            }
        })
        .ok();
}

#[cfg(windows)]
unsafe fn run_uia_event_listener(
    process_names: Vec<String>,
    bridge: Arc<UiaEventBridge>,
    status: Arc<Mutex<String>>,
) -> Result<(), String> {
    use windows::Win32::System::Com::{
        CoCreateInstance, CoInitializeEx, CLSCTX_INPROC_SERVER, COINIT_APARTMENTTHREADED,
    };
    use windows::Win32::UI::Accessibility::{CUIAutomation, IUIAutomation};
    use windows::Win32::UI::WindowsAndMessaging::{
        DispatchMessageW, PeekMessageW, TranslateMessage, MSG, PM_REMOVE,
    };

    let set_status = |value: &str| {
        if let Ok(mut status) = status.lock() {
            if *status != value {
                *status = value.to_string();
            }
        }
    };

    if CoInitializeEx(None, COINIT_APARTMENTTHREADED).is_err() {
        return Err("UIA event COM initialization failed".to_string());
    }
    let automation: IUIAutomation = CoCreateInstance(&CUIAutomation, None, CLSCTX_INPROC_SERVER)
        .map_err(|error| format!("UIA event automation creation failed: {error}"))?;

    let mut subscribed_handle: Option<usize> = None;
    let mut last_scan = std::time::Instant::now() - std::time::Duration::from_secs(1);
    set_status("starting");

    loop {
        if last_scan.elapsed() >= std::time::Duration::from_secs(1) {
            last_scan = std::time::Instant::now();
            let pids = target_pids(&process_names);
            let window = if pids.is_empty() {
                None
            } else {
                find_window(&automation, &pids).unwrap_or(None)
            };
            let handle = window
                .as_ref()
                .and_then(|element| element.CurrentNativeWindowHandle().ok())
                .map(|handle| handle.0 as usize);

            if handle != subscribed_handle {
                // UIA handlers are attached to a specific element. Refresh all
                // subscriptions when Qianniu recreates its top-level window.
                let _ = automation.RemoveAllEventHandlers();
                match window.as_ref() {
                    Some(window) => match subscribe_uia_events(&automation, window, bridge.clone())
                    {
                        Ok(()) => {
                            subscribed_handle = handle;
                            set_status(&format!(
                                "subscribed hwnd={:#x}",
                                handle.unwrap_or_default()
                            ));
                        }
                        Err(error) => {
                            subscribed_handle = None;
                            set_status(&format!("subscribe_failed: {error}"));
                        }
                    },
                    None => {
                        subscribed_handle = None;
                        set_status("window_not_found");
                    }
                }
            }
        }

        // Pump COM/UIA messages. PeekMessage keeps this thread responsive to
        // the periodic subscription refresh as well as incoming COM work.
        let mut message = MSG::default();
        while PeekMessageW(&mut message, None, 0, 0, PM_REMOVE).as_bool() {
            let _ = TranslateMessage(&message);
            DispatchMessageW(&message);
        }
        std::thread::sleep(std::time::Duration::from_millis(25));
    }
}

#[cfg(windows)]
#[derive(Debug, Clone, Copy)]
enum UiaScanOrigin {
    UiaEvent,
    TimerFallback,
    TimerPoll,
}

#[cfg(windows)]
impl UiaScanOrigin {
    fn as_str(self) -> &'static str {
        match self {
            Self::UiaEvent => "uia-event",
            Self::TimerFallback => "timer-fallback",
            Self::TimerPoll => "timer-poll",
        }
    }
}

/// A UIA probe request. The probe owns its own STA because a slow UIA tree
/// call must never block the authoritative native-log reader.
#[cfg(windows)]
#[derive(Debug, Clone, Copy)]
struct UiaProbeRequest {
    origin: UiaScanOrigin,
}

#[cfg(windows)]
fn orchestrator_loop(context: FocusContext, receiver: std::sync::mpsc::Receiver<FocusTrigger>) {
    use std::sync::mpsc::{channel, RecvTimeoutError};

    set_current_thread_priority_highest();
    let assist_enabled = context.config.focus_uia_assist_interval_ms > 0;
    let listener_status = Arc::new(Mutex::new("disabled".to_string()));
    if assist_enabled {
        spawn_uia_event_listener(
            context.config.focus_process_names.clone(),
            Arc::new(UiaEventBridge {
                sender: std::sync::Mutex::new(context.trigger_sender.clone()),
            }),
            listener_status.clone(),
        );
    }
    let (uia_sender, uia_receiver) = channel::<UiaProbeRequest>();
    let probe_context = context.clone();
    std::thread::Builder::new()
        .name("csagent-uia-focus-probe".to_string())
        .spawn(move || unsafe { uia_probe_loop(probe_context, uia_receiver) })
        .ok();

    let mut log_reader = LogReader::new(&context.config);
    let mut memory_reader = MemoryReader::new(context.config.focus_memory_assist_enabled);
    let mut last_native_log_active: Option<bool> = None;
    let mut last_assist_enabled: Option<bool> = None;
    let mut event_counts = [0u64; 4];
    let mut event_kinds_seen = [false; 4];
    let mut last_event_summary = std::time::Instant::now();
    let mut last_listener_status = String::new();
    let mut last_status_check = std::time::Instant::now() - std::time::Duration::from_secs(1);
    log_reader.bootstrap(&context);

    loop {
        let native_log_active = context.focus_state.native_log_active();
        if last_native_log_active != Some(native_log_active) {
            if native_log_active {
                context.focus_state.record_trace(
                    "uia_poll_paused",
                    format!("interval_ms={}", context.config.focus_poll_interval_ms),
                );
            } else {
                context.focus_state.record_trace(
                    "uia_poll_resumed",
                    format!("interval_ms={}", context.config.focus_poll_interval_ms),
                );
            }
            last_native_log_active = Some(native_log_active);
        }
        if assist_enabled && last_assist_enabled != Some(true) {
            context.focus_state.record_trace(
                "uia_assist_enabled",
                format!(
                    "interval_ms={}",
                    context.config.focus_uia_assist_interval_ms
                ),
            );
            last_assist_enabled = Some(true);
        }

        let timeout = if native_log_active {
            if assist_enabled {
                std::time::Duration::from_millis(context.config.focus_uia_assist_interval_ms)
            } else {
                std::time::Duration::from_secs(1)
            }
        } else {
            std::time::Duration::from_millis(context.config.focus_poll_interval_ms)
        };

        let trigger = match receiver.recv_timeout(timeout) {
            Ok(trigger) => trigger,
            Err(RecvTimeoutError::Timeout) => FocusTrigger::TimerFallback,
            Err(RecvTimeoutError::Disconnected) => break,
        };

        if last_status_check.elapsed() >= std::time::Duration::from_secs(1) {
            last_status_check = std::time::Instant::now();
            if let Ok(status) = listener_status.lock() {
                if *status != last_listener_status {
                    last_listener_status = status.clone();
                    context
                        .focus_state
                        .record_trace("uia_event_listener", status.clone());
                }
            }
        }

        match trigger {
            FocusTrigger::NativeLogChanged => {
                context.focus_state.record_trace("fs_event", "app.log");
                log_reader.read_tail(&context);
            }
            FocusTrigger::NativeLogPoll => {
                log_reader.read_tail(&context);
            }
            FocusTrigger::Uia(signal) => {
                record_uia_signals(
                    &context.focus_state,
                    &[signal],
                    &mut event_counts,
                    &mut event_kinds_seen,
                    &mut last_event_summary,
                );
                let _ = uia_sender.send(UiaProbeRequest {
                    origin: UiaScanOrigin::UiaEvent,
                });
            }
            FocusTrigger::MemoryHotRegionChanged => {
                memory_reader.scan_hot(&context);
            }
            FocusTrigger::TimerFallback => {
                let origin = if native_log_active {
                    UiaScanOrigin::TimerFallback
                } else {
                    UiaScanOrigin::TimerPoll
                };
                let _ = uia_sender.send(UiaProbeRequest { origin });
            }
        }
    }
}

/// Dedicated UIA STA. A slow or blocked UIA call stays confined here; native
/// app.log events continue to be handled by the orchestrator.
#[cfg(windows)]
unsafe fn uia_probe_loop(
    context: FocusContext,
    receiver: std::sync::mpsc::Receiver<UiaProbeRequest>,
) {
    use windows::Win32::System::Com::{
        CoCreateInstance, CoInitializeEx, CLSCTX_INPROC_SERVER, COINIT_APARTMENTTHREADED,
    };
    use windows::Win32::UI::Accessibility::{CUIAutomation, IUIAutomation};

    set_current_thread_priority_highest();
    if CoInitializeEx(None, COINIT_APARTMENTTHREADED).is_err() {
        context
            .focus_state
            .record_trace("uia_probe_init_failed", "COM initialization failed");
        return;
    }
    let automation: Option<IUIAutomation> =
        CoCreateInstance(&CUIAutomation, None, CLSCTX_INPROC_SERVER).ok();
    if automation.is_none() {
        context
            .focus_state
            .record_trace("uia_probe_init_failed", "automation-unavailable");
        return;
    }
    let automation = automation.expect("checked above");
    let mut last_signature = String::new();

    while let Ok(request) = receiver.recv() {
        // Coalesce bursts such as structure-changed storms into one scan.
        let mut latest = request;
        while let Ok(next) = receiver.try_recv() {
            latest = next;
        }
        let native_log_active = context.focus_state.native_log_active();
        if native_log_active {
            if context.config.focus_uia_assist_interval_ms > 0
                && qianniu_foreground(&context.config)
            {
                poll_and_resolve_assist(
                    &automation,
                    &context.config,
                    &context.store,
                    &context.focus_state,
                    &context.overlay_state,
                    &mut last_signature,
                    latest.origin.as_str(),
                );
            }
        } else {
            poll_uia_primary(
                &automation,
                &context,
                &mut last_signature,
                latest.origin.as_str(),
            );
        }
    }
}

#[cfg(windows)]
unsafe fn poll_uia_primary(
    automation: &windows::Win32::UI::Accessibility::IUIAutomation,
    context: &FocusContext,
    last_signature: &mut String,
    trigger: &'static str,
) {
    match poll_once(automation, &context.config) {
        Ok(Some(observation)) => {
            let signature = observation.signature();
            if signature != *last_signature {
                let initial = last_signature.is_empty();
                *last_signature = signature.clone();
                context.focus_state.record_trace(
                    "uia_observation_changed",
                    format!(
                        "trigger={trigger} interval_ms={} initial={initial} signature={signature}",
                        context.config.focus_poll_interval_ms
                    ),
                );
                resolve_observation(
                    &context.config,
                    &context.store,
                    &context.focus_state,
                    &context.overlay_state,
                    &observation,
                );
            }
        }
        Ok(None) => {
            if !last_signature.is_empty() {
                last_signature.clear();
                context.focus_state.record_trace(
                    "uia_selection_lost",
                    format!(
                        "trigger={trigger} interval_ms={}",
                        context.config.focus_poll_interval_ms
                    ),
                );
                context
                    .focus_state
                    .set_resolved(None, "UIA 未发现选中会话".to_string());
                render_focus_with_reset(
                    &context.store,
                    &context.overlay_state,
                    &context.focus_state,
                    None,
                    true,
                );
            }
        }
        Err(error) => {
            context
                .focus_state
                .set_resolved(None, format!("UIA 观察失败: {error}"));
            render_focus_with_reset(
                &context.store,
                &context.overlay_state,
                &context.focus_state,
                None,
                true,
            );
        }
    }
}

#[cfg(windows)]
fn record_uia_signals(
    focus_state: &FocusState,
    signals: &[UiaEventSignal],
    counts: &mut [u64; 4],
    seen: &mut [bool; 4],
    last_summary: &mut std::time::Instant,
) {
    let index = |kind: UiaEventKind| match kind {
        UiaEventKind::ElementSelected => 0,
        UiaEventKind::IsSelectedChanged => 1,
        UiaEventKind::StructureChanged => 2,
        UiaEventKind::FocusChanged => 3,
    };
    let mut should_summarize = false;
    for signal in signals {
        let index = index(signal.kind);
        counts[index] = counts[index].saturating_add(1);
        if !seen[index] {
            seen[index] = true;
            should_summarize = true;
            focus_state.record_trace(
                "uia_event",
                format!(
                    "kind={} at_millis={} count={}",
                    signal.kind.as_str(),
                    signal.at_millis,
                    counts[index]
                ),
            );
        }
    }
    if should_summarize || last_summary.elapsed() >= std::time::Duration::from_secs(5) {
        *last_summary = std::time::Instant::now();
        focus_state.record_trace(
            "uia_event_counts",
            format!(
                "element_selected={} is_selected={} structure={} focus={}",
                counts[0], counts[1], counts[2], counts[3]
            ),
        );
    }
}

#[cfg(windows)]
unsafe fn poll_and_resolve_assist(
    automation: &windows::Win32::UI::Accessibility::IUIAutomation,
    config: &AgentConfig,
    store: &Arc<Store>,
    focus_state: &Arc<FocusState>,
    overlay_state: &Arc<Mutex<OverlayState>>,
    last_signature: &mut String,
    origin: &str,
) {
    match poll_once(automation, config) {
        Ok(Some(observation)) => {
            let signature = observation.signature();
            if signature != *last_signature {
                *last_signature = signature.clone();
                focus_state.record_trace(
                    "uia_observation_changed",
                    format!(
                        "trigger=uia-assist origin={origin} interval_ms={} signature={signature}",
                        config.focus_uia_assist_interval_ms
                    ),
                );
                resolve_observation_assist(
                    config,
                    store,
                    focus_state,
                    overlay_state,
                    &observation,
                    origin,
                );
            }
        }
        Ok(None) => {
            // Do not clear focus from an assist miss.
        }
        Err(_) => {
            // Native log remains authoritative; ignore transient UIA errors.
        }
    }
}

#[cfg(windows)]
unsafe fn poll_once(
    automation: &windows::Win32::UI::Accessibility::IUIAutomation,
    config: &AgentConfig,
) -> Result<Option<FocusObservation>, String> {
    use windows::core::Interface as _;
    use windows::Win32::UI::Accessibility::{
        IUIAutomationSelectionItemPattern, IUIAutomationTreeWalker, UIA_SelectionItemPatternId,
    };

    let pids = target_pids(&config.focus_process_names);
    if pids.is_empty() {
        return Ok(None);
    }
    let window = find_window(automation, &pids)?;
    let Some(window) = window else {
        return Ok(None);
    };
    let true_condition = automation
        .CreateTrueCondition()
        .map_err(|error| error.to_string())?;
    let walker: IUIAutomationTreeWalker = automation
        .CreateTreeWalker(&true_condition)
        .map_err(|error| error.to_string())?;

    let mut stack = vec![window];
    let mut visited = 0usize;
    let mut best: Option<(FocusObservation, i64)> = None;
    while let Some(element) = stack.pop() {
        visited += 1;
        if visited > 900 {
            break;
        }

        // Descend first so list virtualization does not hide a newly selected
        // row behind a large subtree.
        if let Ok(child) = walker.GetFirstChildElement(&element) {
            let mut next = child.clone();
            stack.push(child);
            let mut guard = 0;
            while guard < 900 {
                guard += 1;
                match walker.GetNextSiblingElement(&next) {
                    Ok(sibling) => {
                        stack.push(sibling.clone());
                        next = sibling;
                    }
                    Err(_) => break,
                }
            }
        }

        let pattern = match element.GetCurrentPattern(UIA_SelectionItemPatternId) {
            Ok(pattern) => pattern,
            Err(_) => continue,
        };
        let Ok(selection) = pattern.cast::<IUIAutomationSelectionItemPattern>() else {
            continue;
        };
        let selected = selection
            .CurrentIsSelected()
            .map(|value| value.as_bool())
            .unwrap_or(false);
        if !selected {
            continue;
        }

        if let Some(observation) = describe_selected(automation, &walker, &element) {
            let score = rect_score(&observation.rectangle);
            if best
                .as_ref()
                .is_none_or(|(_, old_score)| score > *old_score)
            {
                best = Some((observation, score));
            }
        }
    }

    Ok(best.map(|(observation, _)| observation))
}

#[cfg(windows)]
unsafe fn find_window(
    automation: &windows::Win32::UI::Accessibility::IUIAutomation,
    pids: &HashSet<u32>,
) -> Result<Option<windows::Win32::UI::Accessibility::IUIAutomationElement>, String> {
    use windows::Win32::UI::Accessibility::TreeScope_Children;

    let root = automation
        .GetRootElement()
        .map_err(|error| error.to_string())?;
    let condition = automation
        .CreateTrueCondition()
        .map_err(|error| error.to_string())?;
    let children = unsafe { root.FindAll(TreeScope_Children, &condition) }
        .map_err(|error| error.to_string())?;
    let count = unsafe { children.Length() }.unwrap_or(0).max(0) as usize;
    let mut best = None;
    let mut best_score = -1i64;
    for index in 0..count {
        let element =
            unsafe { children.GetElement(index as i32) }.map_err(|error| error.to_string())?;
        let pid = unsafe { element.CurrentProcessId() }.unwrap_or_default();
        if !pids.contains(&(pid as u32)) {
            continue;
        }
        let rect = unsafe { element.CurrentBoundingRectangle() }.unwrap_or_default();
        let width = rect.right - rect.left;
        let height = rect.bottom - rect.top;
        let mut score = i64::from(width) * i64::from(height);
        let class = unsafe { element.CurrentClassName() }
            .unwrap_or_default()
            .to_string();
        let name = unsafe { element.CurrentName() }
            .unwrap_or_default()
            .to_string();
        if class.contains("ToolSaveBits") {
            score /= 20;
        }
        if name.contains("悬浮条") {
            score /= 20;
        }
        if score > best_score {
            best_score = score;
            best = Some(element);
        }
    }
    Ok(best)
}

#[cfg(windows)]
fn describe_selected(
    _automation: &windows::Win32::UI::Accessibility::IUIAutomation,
    walker: &windows::Win32::UI::Accessibility::IUIAutomationTreeWalker,
    element: &windows::Win32::UI::Accessibility::IUIAutomationElement,
) -> Option<FocusObservation> {
    use windows::core::Interface as _;
    use windows::Win32::UI::Accessibility::{IUIAutomationValuePattern, UIA_ValuePatternId};

    let selected_name = unsafe { element.CurrentName() }
        .unwrap_or_default()
        .to_string();
    let selected_value = unsafe { element.GetCurrentPattern(UIA_ValuePatternId) }
        .ok()
        .and_then(|pattern| pattern.cast::<IUIAutomationValuePattern>().ok())
        .and_then(|pattern| unsafe { pattern.CurrentValue() }.ok())
        .unwrap_or_default()
        .to_string();
    let automation_id = unsafe { element.CurrentAutomationId() }
        .unwrap_or_default()
        .to_string();
    let class_name = unsafe { element.CurrentClassName() }
        .unwrap_or_default()
        .to_string();
    let rectangle = unsafe { element.CurrentBoundingRectangle() }
        .map(|rect| format!("{},{},{},{}", rect.left, rect.top, rect.right, rect.bottom))
        .unwrap_or_default();

    let parent = unsafe { walker.GetParentElement(element) }.ok();
    let parent_name = parent
        .as_ref()
        .and_then(|parent| unsafe { parent.CurrentName() }.ok())
        .unwrap_or_default()
        .to_string();
    let parent_automation_id = parent
        .as_ref()
        .and_then(|parent| unsafe { parent.CurrentAutomationId() }.ok())
        .unwrap_or_default()
        .to_string();

    let mut recent_texts = Vec::new();
    push_text(&mut recent_texts, &selected_name);
    push_text(&mut recent_texts, &selected_value);
    push_text(&mut recent_texts, &parent_name);
    if let Some(parent) = parent {
        if let Ok(mut sibling) = unsafe { walker.GetFirstChildElement(&parent) } {
            let mut count = 0;
            loop {
                if count >= 12 {
                    break;
                }
                count += 1;
                let name = unsafe { sibling.CurrentName() }
                    .unwrap_or_default()
                    .to_string();
                push_text(&mut recent_texts, &name);
                match unsafe { walker.GetNextSiblingElement(&sibling) } {
                    Ok(next) => sibling = next,
                    Err(_) => break,
                }
            }
        }
    }

    Some(FocusObservation {
        selected_name,
        selected_value,
        automation_id,
        class_name,
        parent_name,
        parent_automation_id,
        rectangle,
        recent_texts,
    })
}

#[cfg(windows)]
fn rect_score(rectangle: &str) -> i64 {
    let mut values = rectangle.split(',');
    let left = values
        .next()
        .and_then(|v| v.parse::<i64>().ok())
        .unwrap_or(0);
    let top = values
        .next()
        .and_then(|v| v.parse::<i64>().ok())
        .unwrap_or(0);
    let right = values
        .next()
        .and_then(|v| v.parse::<i64>().ok())
        .unwrap_or(0);
    let bottom = values
        .next()
        .and_then(|v| v.parse::<i64>().ok())
        .unwrap_or(0);
    i64::from(right - left) * i64::from(bottom - top)
}

#[cfg_attr(not(windows), allow(dead_code))]
fn push_text(target: &mut Vec<String>, value: &str) {
    let value = value.trim();
    if value.is_empty() || target.iter().any(|existing| existing == value) {
        return;
    }
    target.push(value.to_string());
}

#[cfg(windows)]
fn target_pids(process_names: &[String]) -> HashSet<u32> {
    use windows::Win32::Foundation::CloseHandle;
    use windows::Win32::System::Diagnostics::ToolHelp::{
        CreateToolhelp32Snapshot, Process32FirstW, Process32NextW, PROCESSENTRY32W,
        TH32CS_SNAPPROCESS,
    };

    let mut result = HashSet::new();
    let snapshot = match unsafe { CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0) } {
        Ok(value) => value,
        Err(_) => return result,
    };
    let mut entry = PROCESSENTRY32W {
        dwSize: std::mem::size_of::<PROCESSENTRY32W>() as u32,
        ..Default::default()
    };
    unsafe {
        if Process32FirstW(snapshot, &mut entry).is_ok() {
            loop {
                let image = String::from_utf16_lossy(
                    entry
                        .szExeFile
                        .split(|value| *value == 0)
                        .next()
                        .unwrap_or(&[]),
                );
                let image = image.to_ascii_lowercase();
                if process_names.iter().any(|name| {
                    let name = name.trim().to_ascii_lowercase();
                    image == name || image == format!("{name}.exe")
                }) {
                    result.insert(entry.th32ProcessID);
                }
                if Process32NextW(snapshot, &mut entry).is_err() {
                    break;
                }
            }
        }
        let _ = CloseHandle(snapshot);
    }
    result
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::store::Store;
    use csagent_proto::{
        Actor, EventBatchRequest, MessageContent, PlatformEvent, PlatformEventPayload,
    };

    #[test]
    fn extracts_qianniu_conversation_id_with_route_suffix() {
        let texts = vec!["客户A 2223047093745.1-2218407736478.1#11001@cntaobao".to_string()];
        assert_eq!(
            extract_conversation_id(&texts),
            Some("2223047093745.1-2218407736478.1#11001@cntaobao".to_string())
        );
    }

    #[test]
    fn extracts_buyer_but_not_operator() {
        let texts = vec!["tb913950486 这个是什么材质的 tb940472610424".to_string()];
        assert_eq!(
            extract_buyer_id(&texts, "tb940472610424"),
            Some("tb913950486".to_string())
        );
    }

    #[test]
    fn extracts_active_conversation_from_qianniu_log_line() {
        let line = "[11-15 22:43:37][MessageSDK][conv][entry]SetActiveCid cid=2210908689876.1-2218407736478.1#11001@cntaobao";
        assert_eq!(
            extract_log_event(line),
            Some((
                "2210908689876.1-2218407736478.1#11001@cntaobao".to_string(),
                "SetActiveCid"
            ))
        );
    }

    #[test]
    fn extracts_conversation_from_ui_change_log_line() {
        let line = r#"strEvent=im.uiutil.onConversationChange,jsonStr={"ctype":0,"ccode":"2223047093745.1-2218407736478.1#11001@cntaobao","targetId":"2223047093745"}"#;
        assert_eq!(
            extract_log_event(line),
            Some((
                "2223047093745.1-2218407736478.1#11001@cntaobao".to_string(),
                "onConversationChange"
            ))
        );
    }

    #[test]
    fn native_log_focus_wins_over_uia_focus() {
        let focus_state = FocusState::new();
        focus_state.set_resolved(Some("v1/uia".to_string()), "UIA".to_string());
        focus_state.set_resolved_source(
            FocusSource::NativeLog,
            Some("v1/native".to_string()),
            "千牛日志".to_string(),
        );
        assert_eq!(focus_state.current(), Some("v1/native".to_string()));

        focus_state.set_resolved(None, "UIA 未发现".to_string());
        assert_eq!(focus_state.current(), Some("v1/native".to_string()));
    }

    #[test]
    fn uia_assist_can_switch_early_but_native_log_wins_back() {
        let focus_state = FocusState::new();
        focus_state.set_resolved_source(
            FocusSource::NativeLog,
            Some("v1/native-old".to_string()),
            "千牛日志".to_string(),
        );
        assert!(focus_state.set_resolved_assist(
            Some("v1/uia-assist".to_string()),
            "UIA 提前命中".to_string()
        ));
        assert_eq!(focus_state.current(), Some("v1/uia-assist".to_string()));
        assert_eq!(focus_state.snapshot().source, Some(FocusSource::UiaAssist));

        focus_state.set_resolved_source(
            FocusSource::NativeLog,
            Some("v1/native-new".to_string()),
            "千牛日志".to_string(),
        );
        assert_eq!(focus_state.current(), Some("v1/native-new".to_string()));
    }

    #[test]
    fn native_log_availability_can_pause_uia_polling() {
        let focus_state = FocusState::new();
        assert!(!focus_state.native_log_active());
        focus_state.set_native_log_active(true);
        assert!(focus_state.native_log_active());
        focus_state.set_native_log_active(false);
        assert!(!focus_state.native_log_active());
    }

    #[test]
    fn focus_resolution_records_bounded_trace() {
        let focus_state = FocusState::new();
        focus_state.set_resolved_source(
            FocusSource::NativeLog,
            Some("v1/native".to_string()),
            "千牛日志".to_string(),
        );
        let trace = focus_state.trace();
        assert!(trace
            .iter()
            .any(|entry| entry.event == "focus_resolved" && entry.detail.contains("v1/native")));
    }

    #[test]
    fn focus_switch_trace_records_event_or_timer_trigger() {
        let focus_state = FocusState::new();
        focus_state.set_resolved_source(
            FocusSource::Uia,
            Some("v1/uia".to_string()),
            "UIA 轮询".to_string(),
        );
        focus_state.set_resolved_source(
            FocusSource::NativeLog,
            Some("v1/native".to_string()),
            "千牛日志事件".to_string(),
        );

        let trace = focus_state.trace();
        assert!(trace.iter().any(|entry| {
            entry.event == "focus_resolved"
                && entry.detail.contains("source=uia")
                && entry.detail.contains("trigger=timer-poll")
        }));
        assert!(trace.iter().any(|entry| {
            entry.event == "focus_resolved"
                && entry.detail.contains("source=native-log")
                && entry.detail.contains("trigger=file-event")
        }));
    }

    #[test]
    fn verbose_logging_switch_is_runtime_controlled() {
        let focus_state = FocusState::new();
        assert!(!focus_state.verbose_logging());
        focus_state.set_verbose_logging(true);
        assert!(focus_state.verbose_logging());
        focus_state.set_verbose_logging(false);
        assert!(!focus_state.verbose_logging());
    }

    #[test]
    fn complete_tail_marker_can_be_used_before_newline_arrives() {
        let tail = "entry]SetActiveCid cid=2210908689876.1-2218407736478.1#11001@cntaobao";
        let Some((conversation_id, marker)) = extract_log_event(tail) else {
            panic!("expected SetActiveCid marker in tail");
        };
        assert_eq!(marker, "SetActiveCid");
        assert!(is_complete_conversation_id(&conversation_id));
    }

    #[test]
    fn incomplete_tail_marker_is_ignored_until_it_has_a_full_id() {
        let tail = "entry]SetActiveCid cid=2210908689876";
        let Some((conversation_id, _marker)) = extract_log_event(tail) else {
            panic!("expected marker in tail");
        };
        assert!(!is_complete_conversation_id(&conversation_id));
    }

    #[test]
    fn verbose_logging_writes_focus_switch_to_file() {
        let focus_state = FocusState::new();
        let path = std::env::temp_dir().join(format!(
            "csagent-focus-verbose-{}.log",
            uuid::Uuid::new_v4().simple()
        ));
        let _ = std::fs::remove_file(&path);
        focus_state.set_verbose_log_path(path.clone());
        focus_state.set_verbose_logging(true);
        focus_state.set_resolved_source(
            FocusSource::NativeLog,
            Some("v1/file-log".to_string()),
            "千牛日志事件".to_string(),
        );
        let contents = std::fs::read_to_string(&path).expect("verbose log contents");
        assert!(contents.contains("event=focus_switch"));
        assert!(contents.contains("trigger=file-event"));
        assert!(contents.contains("v1/file-log"));
        let _ = std::fs::remove_file(&path);
    }

    fn event(id: &str, conversation_id: &str, text: &str) -> PlatformEvent {
        PlatformEvent {
            schema_version: csagent_proto::PROTOCOL_VERSION.to_string(),
            event_id: id.to_string(),
            message_type: "platform.message.created".to_string(),
            producer: "test".to_string(),
            producer_instance: "test".to_string(),
            trace_id: None,
            causation_id: None,
            occurred_at: "2026-01-01T00:00:00Z".to_string(),
            sent_at: "2026-01-01T00:00:00Z".to_string(),
            sequence: text.len() as u64,
            idempotency_key: id.to_string(),
            payload: PlatformEventPayload {
                platform: "taobao".to_string(),
                shop_id: "unknown-shop".to_string(),
                account_id: Some("tb940472610424".to_string()),
                conversation_id: Some(conversation_id.to_string()),
                actor: Some(Actor {
                    actor_type: "customer".to_string(),
                    id: "tb_buyer".to_string(),
                }),
                message: Some(MessageContent {
                    source_message_id: id.to_string(),
                    message_type: "text".to_string(),
                    text: text.to_string(),
                    attachments: None,
                }),
                source: None,
            },
        }
    }

    fn temp_store() -> Arc<Store> {
        let path = std::env::temp_dir().join(format!(
            "csagent-focus-test-{}",
            uuid::Uuid::new_v4().simple()
        ));
        Arc::new(Store::open(&path).expect("open store"))
    }

    #[test]
    fn overlay_ignores_pushes_from_unfocused_sessions() {
        let store = temp_store();
        let focus_state = FocusState::new();
        let overlay_state = Arc::new(Mutex::new(OverlayState::default()));
        let conversation_a = "2223047093745.1-2218407736478.1#11001@cntaobao";
        let conversation_b = "2210908689876.1-2218407736478.1#11001@cntaobao";
        store
            .ingest_batch(&EventBatchRequest {
                batch_id: None,
                events: vec![
                    event("evt-a", conversation_a, "A会话买家消息"),
                    event("evt-b", conversation_b, "B会话买家消息"),
                ],
            })
            .expect("ingest");

        let key_a = store
            .resolve_focus(&FocusResolveRequest {
                platform: "taobao".to_string(),
                shop_id: "unknown-shop".to_string(),
                conversation_id: Some(conversation_a.to_string()),
                account_id: Some("tb940472610424".to_string()),
                buyer_id: None,
                hint_text: None,
                recent_texts: Vec::new(),
            })
            .expect("resolve a")
            .session_key
            .expect("key a");
        focus_state.set_resolved(Some(key_a), "matched".to_string());

        render_focus(&store, &overlay_state, &focus_state, None);
        let first = overlay_state.lock().unwrap().clone();
        assert_eq!(first.customer_text, "A会话买家消息");
        assert!(first.draft.contains("核对一下您的订单信息"));

        // A new B push must not replace the focused A presentation domain.
        store
            .ingest_batch(&EventBatchRequest {
                batch_id: None,
                events: vec![event("evt-b-2", conversation_b, "B会话第二条")],
            })
            .expect("ingest b");
        render_focus(&store, &overlay_state, &focus_state, None);

        let second = overlay_state.lock().unwrap().clone();
        assert_eq!(second.customer_text, "A会话买家消息");
        assert_eq!(second.draft, first.draft);
    }

    #[test]
    fn switching_focus_swaps_customer_text_and_draft_together() {
        let store = temp_store();
        let focus_state = FocusState::new();
        let overlay_state = Arc::new(Mutex::new(OverlayState::default()));
        let conversation_a = "2223047093745.1-2218407736478.1#11001@cntaobao";
        let conversation_b = "2210908689876.1-2218407736478.1#11001@cntaobao";
        store
            .ingest_batch(&EventBatchRequest {
                batch_id: None,
                events: vec![
                    event("evt-switch-a", conversation_a, "A会话询问发货时间"),
                    event("evt-switch-b", conversation_b, "B会话询问商品材质"),
                ],
            })
            .expect("ingest");

        let key_for = |conversation_id: &str| {
            store
                .resolve_focus(&FocusResolveRequest {
                    platform: "taobao".to_string(),
                    shop_id: "unknown-shop".to_string(),
                    conversation_id: Some(conversation_id.to_string()),
                    account_id: Some("tb940472610424".to_string()),
                    buyer_id: None,
                    hint_text: None,
                    recent_texts: Vec::new(),
                })
                .expect("resolve")
                .session_key
                .expect("session key")
        };

        focus_state.set_resolved(Some(key_for(conversation_b)), "matched".to_string());
        render_focus(&store, &overlay_state, &focus_state, None);
        let b_state = overlay_state.lock().unwrap().clone();
        assert_eq!(b_state.customer_text, "B会话询问商品材质");
        assert!(b_state.draft.contains("B会话询问商品材质"));

        focus_state.set_resolved(Some(key_for(conversation_a)), "matched".to_string());
        render_focus_with_reset(&store, &overlay_state, &focus_state, None, true);
        let a_state = overlay_state.lock().unwrap().clone();
        assert_eq!(a_state.customer_text, "A会话询问发货时间");
        assert!(a_state.draft.contains("A会话询问发货时间"));
        assert_ne!(a_state.draft, b_state.draft);
    }

    #[test]
    fn overlay_is_empty_until_uia_focus_is_matched() {
        let store = temp_store();
        let focus_state = FocusState::new();
        let overlay_state = Arc::new(Mutex::new(OverlayState::default()));
        store
            .ingest_batch(&EventBatchRequest {
                batch_id: None,
                events: vec![event("evt-x", "conversation-x", "未聚焦消息")],
            })
            .expect("ingest");

        render_focus(&store, &overlay_state, &focus_state, None);

        let state = overlay_state.lock().unwrap().clone();
        assert_eq!(state.customer_text, "");
        assert_eq!(state.draft, "");
        assert_eq!(state.status, "等待千牛会话");
    }
}
