//! Activity triggers that wake the bounded memory scanner early.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};

use crate::config::CollectorConfig;

/// Auto-reset wake-up signal shared by UIA, filesystem and UDP watchers.
#[derive(Debug, Default)]
pub struct TriggerSignal {
    signaled: Mutex<bool>,
    condition: Condvar,
    count: std::sync::atomic::AtomicU64,
}

impl TriggerSignal {
    /// Signal that activity was observed.
    pub fn signal(&self, _source: &str) {
        self.count.fetch_add(1, Ordering::Relaxed);
        let mut signaled = self
            .signaled
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        *signaled = true;
        self.condition.notify_one();
    }

    /// Wait up to `milliseconds`; return true when a signal was observed.
    pub fn wait(&self, milliseconds: u64) -> bool {
        let deadline = Instant::now() + Duration::from_millis(milliseconds);
        let mut signaled = self
            .signaled
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        loop {
            if *signaled {
                *signaled = false;
                return true;
            }
            let now = Instant::now();
            if now >= deadline {
                return false;
            }
            let (guard, _) = self
                .condition
                .wait_timeout(signaled, deadline - now)
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            signaled = guard;
        }
    }

    /// Total signals observed since startup, for diagnostics.
    pub fn count(&self) -> u64 {
        self.count.load(Ordering::Relaxed)
    }
}

/// Optional UIA watcher. Windows uses a dedicated STA thread.
#[cfg(windows)]
pub struct UiaWatcher {
    config: Arc<Mutex<CollectorConfig>>,
    trigger: Arc<TriggerSignal>,
    status: Arc<Mutex<String>>,
    running: Arc<AtomicBool>,
    worker: Option<std::thread::JoinHandle<()>>,
}

#[cfg(windows)]
impl UiaWatcher {
    /// Create a disabled-but-ready watcher.
    pub fn new(config: Arc<Mutex<CollectorConfig>>, trigger: Arc<TriggerSignal>) -> Self {
        Self {
            config,
            trigger,
            status: Arc::new(Mutex::new("disabled".to_string())),
            running: Arc::new(AtomicBool::new(false)),
            worker: None,
        }
    }

    /// Current UIA status for heartbeat diagnostics.
    pub fn status(&self) -> String {
        self.status
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone()
    }

    /// Shared status slot for background heartbeat reporting.
    pub fn status_handle(&self) -> Arc<Mutex<String>> {
        self.status.clone()
    }

    /// Start the dedicated STA watcher when enabled.
    pub fn start(&mut self) {
        let enabled = self
            .config
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .uia_enabled;
        if !enabled || self.worker.is_some() {
            return;
        }
        self.running.store(true, Ordering::SeqCst);
        let config = self.config.clone();
        let trigger = self.trigger.clone();
        let status = self.status.clone();
        let running = self.running.clone();
        self.worker = Some(
            std::thread::Builder::new()
                .name("csagent-collector-uia".to_string())
                .spawn(move || unsafe { uia_loop(config, trigger, status, running) })
                .expect("spawn UIA watcher"),
        );
    }

    /// Stop the watcher and wait briefly for its STA thread.
    pub fn stop(&mut self) {
        self.running.store(false, Ordering::SeqCst);
        if let Some(worker) = self.worker.take() {
            let _ = worker.join();
        }
    }
}

#[cfg(windows)]
impl Drop for UiaWatcher {
    fn drop(&mut self) {
        self.stop();
    }
}

#[cfg(not(windows))]
pub struct UiaWatcher {
    status: Arc<Mutex<String>>,
}

#[cfg(not(windows))]
impl UiaWatcher {
    /// Create a non-Windows placeholder watcher.
    pub fn new(_config: Arc<Mutex<CollectorConfig>>, _trigger: Arc<TriggerSignal>) -> Self {
        Self {
            status: Arc::new(Mutex::new("unsupported".to_string())),
        }
    }

    /// Current UIA status for heartbeat diagnostics.
    pub fn status(&self) -> String {
        self.status
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone()
    }

    /// Shared status slot for background heartbeat reporting.
    pub fn status_handle(&self) -> Arc<Mutex<String>> {
        self.status.clone()
    }

    /// No UIA support outside Windows.
    pub fn start(&mut self) {}

    /// No UIA worker to stop outside Windows.
    pub fn stop(&mut self) {}
}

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

/// Optional UDP activity watcher; available on every platform.
pub struct UdpWatcher {
    port: u16,
    enabled: bool,
    trigger: Arc<TriggerSignal>,
    running: Arc<AtomicBool>,
    worker: Option<std::thread::JoinHandle<()>>,
}

impl UdpWatcher {
    /// Create a disabled-but-ready watcher.
    pub fn new(config: Arc<Mutex<CollectorConfig>>, trigger: Arc<TriggerSignal>) -> Self {
        let (enabled, port) = {
            let config = config
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            (config.udp_enabled, config.udp_port)
        };
        Self {
            port,
            enabled,
            trigger,
            running: Arc::new(AtomicBool::new(false)),
            worker: None,
        }
    }

    /// Bind the configured UDP port and wake the scanner on any datagram.
    pub fn start(&mut self) {
        if !self.enabled || self.port == 0 || self.worker.is_some() {
            return;
        }
        let socket = match std::net::UdpSocket::bind(("0.0.0.0", self.port)) {
            Ok(socket) => socket,
            Err(error) => {
                crate::logging::warn(
                    "udp.watch_failed",
                    &[
                        ("port", &self.port.to_string()),
                        ("error", &error.to_string()),
                    ],
                );
                return;
            }
        };
        let _ = socket.set_read_timeout(Some(Duration::from_secs(1)));
        self.running.store(true, Ordering::SeqCst);
        let trigger = self.trigger.clone();
        let running = self.running.clone();
        self.worker = Some(
            std::thread::Builder::new()
                .name("csagent-collector-udp".to_string())
                .spawn(move || {
                    let mut buffer = [0u8; 1024];
                    while running.load(Ordering::SeqCst) {
                        match socket.recv_from(&mut buffer) {
                            Ok((length, _)) if length > 0 => trigger.signal("udp"),
                            Ok(_) => {}
                            Err(error)
                                if error.kind() == std::io::ErrorKind::WouldBlock
                                    || error.kind() == std::io::ErrorKind::TimedOut => {}
                            Err(_) => break,
                        }
                    }
                })
                .expect("spawn UDP watcher"),
        );
    }

    /// Stop the UDP watcher.
    pub fn stop(&mut self) {
        self.running.store(false, Ordering::SeqCst);
        if self.port != 0 {
            let _ = std::net::UdpSocket::bind("127.0.0.1:0").and_then(|socket| {
                socket.send_to(&[0], ("127.0.0.1", self.port))?;
                Ok(())
            });
        }
        if let Some(worker) = self.worker.take() {
            let _ = worker.join();
        }
    }
}

impl Drop for UdpWatcher {
    fn drop(&mut self) {
        self.stop();
    }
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
            std::thread::sleep(Duration::from_millis(500));
        }
    }
}

fn expand_environment(value: &str) -> String {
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

#[cfg(windows)]
unsafe fn uia_loop(
    config: Arc<Mutex<CollectorConfig>>,
    trigger: Arc<TriggerSignal>,
    status: Arc<Mutex<String>>,
    running: Arc<AtomicBool>,
) {
    use windows::Win32::System::Com::{
        CoCreateInstance, CoInitializeEx, CoUninitialize, CLSCTX_INPROC_SERVER,
        COINIT_APARTMENTTHREADED,
    };
    use windows::Win32::UI::Accessibility::{CUIAutomation, IUIAutomation};
    use windows::Win32::UI::WindowsAndMessaging::{
        DispatchMessageW, PeekMessageW, TranslateMessage, MSG, PM_REMOVE,
    };

    struct ComGuard;
    impl Drop for ComGuard {
        fn drop(&mut self) {
            unsafe { CoUninitialize() };
        }
    }

    let set_status = |value: String| {
        let mut current = status
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if *current != value {
            *current = value;
        }
    };

    set_status("starting".to_string());
    if CoInitializeEx(None, COINIT_APARTMENTTHREADED).is_err() {
        set_status("com_init_failed".to_string());
        return;
    }
    let _com = ComGuard;
    let automation: IUIAutomation =
        match CoCreateInstance(&CUIAutomation, None, CLSCTX_INPROC_SERVER) {
            Ok(value) => value,
            Err(_) => {
                set_status("automation_unavailable".to_string());
                return;
            }
        };

    let mut subscribed_handle: Option<usize> = None;
    let mut polls = 0u64;
    let uia_events = Arc::new(std::sync::atomic::AtomicU64::new(0));
    let mut last_text_hash = 0u64;
    let mut last_signal = Instant::now() - Duration::from_millis(100);
    let mut last_poll = Instant::now() - Duration::from_secs(1);

    while running.load(Ordering::SeqCst) {
        let (process_names, poll_interval, max_nodes) = {
            let config = config
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            (
                config.process_names.clone(),
                Duration::from_millis(config.uia_poll_interval_ms),
                config.uia_max_nodes,
            )
        };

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
            let _ = automation.RemoveAllEventHandlers();
            subscribed_handle = None;
            if let Some(window) = window.as_ref() {
                if let Ok(()) = subscribe(&automation, window, trigger.clone(), uia_events.clone())
                {
                    subscribed_handle = handle;
                    set_status(format!("subscribed hwnd={:#x}", handle.unwrap_or_default()));
                    let pid_text = window.CurrentProcessId().unwrap_or_default().to_string();
                    crate::logging::info("uia.subscribed", &[("pid", &pid_text)]);
                } else {
                    set_status("subscribe_failed".to_string());
                }
            } else {
                set_status("window_not_found".to_string());
            }
        }

        if let Some(window) = window.as_ref() {
            let name = window.CurrentName().unwrap_or_default().to_string();
            crate::identity::from_window_title(
                &mut config
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner),
                &name,
            );
            if last_poll.elapsed() >= poll_interval {
                last_poll = Instant::now();
                polls += 1;
                let hash = poll_tree(&automation, window, max_nodes);
                if hash != last_text_hash {
                    last_text_hash = hash;
                    if last_signal.elapsed() >= Duration::from_millis(50) {
                        last_signal = Instant::now();
                        trigger.signal("uia_poll");
                    }
                }
                set_status(format!(
                    "polling:events={}:polls={polls}",
                    uia_events.load(Ordering::Relaxed)
                ));
            }
        }

        let mut message = MSG::default();
        while PeekMessageW(&mut message, None, 0, 0, PM_REMOVE).as_bool() {
            let _ = TranslateMessage(&message);
            let _ = DispatchMessageW(&message);
        }
        std::thread::sleep(Duration::from_millis(25));
    }

    let _ = automation.RemoveAllEventHandlers();
    set_status("stopped".to_string());
}

#[cfg(windows)]
unsafe fn subscribe(
    automation: &windows::Win32::UI::Accessibility::IUIAutomation,
    window: &windows::Win32::UI::Accessibility::IUIAutomationElement,
    trigger: Arc<TriggerSignal>,
    event_count: Arc<std::sync::atomic::AtomicU64>,
) -> windows::core::Result<()> {
    use windows::core::implement;
    use windows::Win32::UI::Accessibility::{
        IUIAutomationPropertyChangedEventHandler, IUIAutomationStructureChangedEventHandler,
        TreeScope, TreeScope_Descendants, TreeScope_Element, UIA_NamePropertyId,
        UIA_ValueValuePropertyId,
    };

    #[implement(windows::Win32::UI::Accessibility::IUIAutomationPropertyChangedEventHandler)]
    struct PropertyHandler {
        trigger: Arc<TriggerSignal>,
        event_count: Arc<std::sync::atomic::AtomicU64>,
    }

    impl windows::Win32::UI::Accessibility::IUIAutomationPropertyChangedEventHandler_Impl
        for PropertyHandler_Impl
    {
        fn HandlePropertyChangedEvent(
            &self,
            _sender: windows::core::Ref<
                '_,
                windows::Win32::UI::Accessibility::IUIAutomationElement,
            >,
            property_id: windows::Win32::UI::Accessibility::UIA_PROPERTY_ID,
            _new_value: &windows::Win32::System::Variant::VARIANT,
        ) -> windows::core::Result<()> {
            if property_id == UIA_NamePropertyId || property_id == UIA_ValueValuePropertyId {
                self.event_count.fetch_add(1, Ordering::Relaxed);
                self.trigger.signal("uia_property");
            }
            Ok(())
        }
    }

    #[implement(windows::Win32::UI::Accessibility::IUIAutomationStructureChangedEventHandler)]
    struct StructureHandler {
        trigger: Arc<TriggerSignal>,
        event_count: Arc<std::sync::atomic::AtomicU64>,
    }

    impl windows::Win32::UI::Accessibility::IUIAutomationStructureChangedEventHandler_Impl
        for StructureHandler_Impl
    {
        fn HandleStructureChangedEvent(
            &self,
            _sender: windows::core::Ref<
                '_,
                windows::Win32::UI::Accessibility::IUIAutomationElement,
            >,
            _change_type: windows::Win32::UI::Accessibility::StructureChangeType,
            _runtime_id: *const windows::Win32::System::Com::SAFEARRAY,
        ) -> windows::core::Result<()> {
            self.event_count.fetch_add(1, Ordering::Relaxed);
            self.trigger.signal("uia_structure");
            Ok(())
        }
    }

    let property_handler: IUIAutomationPropertyChangedEventHandler = PropertyHandler {
        trigger: trigger.clone(),
        event_count: event_count.clone(),
    }
    .into();
    let scope = TreeScope(TreeScope_Element.0 | TreeScope_Descendants.0);
    automation.AddPropertyChangedEventHandlerNativeArray(
        window,
        scope,
        None,
        &property_handler,
        &[UIA_ValueValuePropertyId, UIA_NamePropertyId],
    )?;

    let structure_handler: IUIAutomationStructureChangedEventHandler = StructureHandler {
        trigger,
        event_count,
    }
    .into();
    automation.AddStructureChangedEventHandler(window, scope, None, &structure_handler)
}

#[cfg(windows)]
unsafe fn poll_tree(
    automation: &windows::Win32::UI::Accessibility::IUIAutomation,
    root: &windows::Win32::UI::Accessibility::IUIAutomationElement,
    max_nodes: usize,
) -> u64 {
    use windows::core::Interface as _;
    use windows::Win32::UI::Accessibility::{IUIAutomationValuePattern, UIA_ValuePatternId};

    let Ok(condition) = automation.CreateTrueCondition() else {
        return 0;
    };
    let Ok(walker) = automation.CreateTreeWalker(&condition) else {
        return 0;
    };
    let mut stack = vec![root.clone()];
    let mut visited = 0usize;
    let mut hash = 0xcbf2_9ce4_8422_2325u64;
    while let Some(element) = stack.pop() {
        if visited >= max_nodes {
            break;
        }
        visited += 1;
        if let Ok(child) = walker.GetFirstChildElement(&element) {
            stack.push(child.clone());
            let mut next = child;
            while let Ok(sibling) = walker.GetNextSiblingElement(&next) {
                stack.push(sibling.clone());
                next = sibling;
            }
        }
        let mut text = element.CurrentName().unwrap_or_default().to_string();
        if text.is_empty() {
            text = element
                .GetCurrentPattern(UIA_ValuePatternId)
                .ok()
                .and_then(|pattern| pattern.cast::<IUIAutomationValuePattern>().ok())
                .and_then(|pattern| pattern.CurrentValue().ok())
                .unwrap_or_default()
                .to_string();
        }
        for byte in text.as_bytes() {
            hash ^= u64::from(*byte);
            hash = hash.wrapping_mul(0x0000_0100_0000_01b3);
        }
    }
    hash
}

#[cfg(windows)]
unsafe fn find_window(
    automation: &windows::Win32::UI::Accessibility::IUIAutomation,
    pids: &std::collections::HashSet<u32>,
) -> Result<Option<windows::Win32::UI::Accessibility::IUIAutomationElement>, String> {
    use windows::Win32::UI::Accessibility::TreeScope_Children;

    let root = automation
        .GetRootElement()
        .map_err(|error| error.to_string())?;
    let condition = automation
        .CreateTrueCondition()
        .map_err(|error| error.to_string())?;
    let children = root
        .FindAll(TreeScope_Children, &condition)
        .map_err(|error| error.to_string())?;
    let count = children.Length().unwrap_or(0).max(0) as usize;
    let mut best = None;
    let mut best_score = -1i64;
    for index in 0..count {
        let element = children
            .GetElement(index as i32)
            .map_err(|error| error.to_string())?;
        let pid = element.CurrentProcessId().unwrap_or_default();
        if !pids.contains(&(pid as u32)) {
            continue;
        }
        let rectangle = element.CurrentBoundingRectangle().unwrap_or_default();
        let score = i64::from(rectangle.right - rectangle.left)
            * i64::from(rectangle.bottom - rectangle.top);
        if score > best_score {
            best_score = score;
            best = Some(element);
        }
    }
    Ok(best)
}

#[cfg(windows)]
fn target_pids(process_names: &[String]) -> std::collections::HashSet<u32> {
    use windows::Win32::Foundation::CloseHandle;
    use windows::Win32::System::Diagnostics::ToolHelp::{
        CreateToolhelp32Snapshot, Process32FirstW, Process32NextW, PROCESSENTRY32W,
        TH32CS_SNAPPROCESS,
    };

    let mut result = std::collections::HashSet::new();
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

    #[test]
    fn trigger_wait_returns_true_once_after_signal() {
        let signal = TriggerSignal::default();
        signal.signal("test");

        assert!(signal.wait(0));
        assert!(!signal.wait(0));
        assert_eq!(signal.count(), 1);
    }

    #[test]
    fn expands_windows_environment_variables() {
        std::env::set_var("CS_AGENT_TEST_PATH", "/tmp/cs-agent");
        assert_eq!(
            expand_environment("%CS_AGENT_TEST_PATH%/x"),
            "/tmp/cs-agent/x"
        );
        assert_eq!(
            expand_environment("%CS_AGENT_UNKNOWN_VAR%"),
            "%CS_AGENT_UNKNOWN_VAR%"
        );
    }
}
