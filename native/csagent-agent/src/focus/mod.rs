//! UIA focus companion.
//!
//! This module is the interaction-layer binding required by the architecture:
//! it observes the conversation row currently selected in Qianniu, resolves
//! that observation against existing backend sessions, and changes only the
//! overlay presentation domain.  It never creates a backend session and never
//! starts or stops a decision.

#[cfg(windows)]
mod cdp_source;
mod log_source;
mod memory_source;
mod orchestrator;
mod render;
mod resolve;
mod uia_source;

pub use render::render_focus;

use std::collections::VecDeque;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::SystemTime;

use crate::config::AgentConfig;
use crate::overlay::OverlayState;
use crate::store::Store;

#[cfg(windows)]
use log_source::log_watcher_loop;
#[cfg(windows)]
use orchestrator::{orchestrator_loop, FocusContext, FocusTrigger};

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

pub(super) fn unix_millis_now() -> u64 {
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
    /// CEF DevTools push assist: observes the selected conversation row over
    /// the DevTools protocol (Qianniu's CEF view exposes no UIA selection
    /// events). Switches focus early like the UIA assist; native log wins back.
    #[cfg_attr(not(windows), allow(dead_code))]
    CdpAssist,
    /// Pending-log-buffer probe: polls the logger's private heap buffers for
    /// `SetActiveCid` lines before they flush to app.log. Carries the exact
    /// canonical conversation id, so it ranks with the native log channel.
    #[cfg_attr(not(windows), allow(dead_code))]
    MemoryBuffer,
    #[cfg_attr(not(windows), allow(dead_code))]
    NativeLog,
}

impl FocusSource {
    fn priority(self) -> u8 {
        match self {
            Self::Uia | Self::UiaAssist | Self::CdpAssist => 1,
            Self::NativeLog | Self::MemoryBuffer => 2,
        }
    }

    fn as_str(self) -> &'static str {
        match self {
            Self::Uia => "uia",
            Self::UiaAssist => "uia-assist",
            Self::CdpAssist => "cdp-assist",
            Self::MemoryBuffer => "memory-buffer",
            Self::NativeLog => "native-log",
        }
    }

    /// Why the observation arrived: a filesystem event or a timed UIA poll.
    fn trigger(self) -> &'static str {
        match self {
            Self::Uia | Self::UiaAssist => "timer-poll",
            Self::CdpAssist => "cdp-push",
            Self::MemoryBuffer => "memory-poll",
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
    audit: std::sync::OnceLock<std::sync::Arc<crate::audit::AuditTrail>>,
}

impl FocusState {
    /// Create an empty focus state.
    pub fn new() -> Self {
        Self::default()
    }

    /// Attach the audit trail used for T7 focus-history reporting.
    pub fn set_audit(&self, audit: std::sync::Arc<crate::audit::AuditTrail>) {
        let _ = self.audit.set(audit);
    }

    /// Return the currently resolved session key.
    pub fn current(&self) -> Option<String> {
        self.inner
            .lock()
            .ok()
            .and_then(|state| state.session_key.clone())
    }

    /// Apply a server-side focus hint without emitting T7 audit entries.
    ///
    /// Server echoes are authoritative only when the native agent has no local
    /// focus yet; native observations always win back on the next drain.
    pub fn set_server_focus(&self, session_key: Option<String>) -> bool {
        let mut inner = match self.inner.lock() {
            Ok(inner) => inner,
            Err(_) => return false,
        };
        if inner.session_key == session_key {
            return false;
        }
        inner.session_key = session_key.clone();
        inner.status = "server-focus".to_string();
        inner.source = None;
        inner.updated_at = Some(SystemTime::now());
        true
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

    /// Apply a CEF DevTools push observation (Plan B). Same assist semantics
    /// as the UIA hint: it may switch focus early, and a later native-log
    /// event still overrides it.
    #[cfg_attr(not(windows), allow(dead_code))]
    pub fn set_resolved_cdp_assist(&self, session_key: String, status: String) -> bool {
        self.set_resolved_source_inner(FocusSource::CdpAssist, Some(session_key), status, true)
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
                let kind = match (&previous_session_key, &session_key) {
                    (Some(_), Some(_)) => "session-switch",
                    (None, Some(_)) => "focus-gained",
                    (Some(_), None) => "focus-cleared",
                    (None, None) => "focus-refresh",
                };
                if let Some(audit) = self.audit.get() {
                    audit.record(
                        match kind {
                            "session-switch" => "session_switch",
                            "focus-gained" => "focus_gained",
                            "focus-cleared" => "focus_cleared",
                            _ => "focus_refresh",
                        },
                        session_key.clone(),
                        Some(format!(
                            "source={} trigger={}",
                            source.as_str(),
                            source.trigger(),
                        )),
                    );
                }
                if changed && self.verbose_logging() {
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
pub(super) struct FocusObservation {
    pub(super) selected_name: String,
    pub(super) selected_value: String,
    pub(super) automation_id: String,
    pub(super) class_name: String,
    pub(super) parent_name: String,
    pub(super) parent_automation_id: String,
    pub(super) rectangle: String,
    pub(super) recent_texts: Vec<String>,
}

impl FocusObservation {
    #[cfg_attr(not(windows), allow(dead_code))]
    pub(super) fn signature(&self) -> String {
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
        if config.focus_cdp_enabled {
            let cdp_context = context.clone();
            std::thread::Builder::new()
                .name("csagent-cdp-focus".to_string())
                .spawn(move || {
                    cdp_source::run_cdp_loop(
                        config.clone(),
                        cdp_context.store.clone(),
                        cdp_context.focus_state.clone(),
                        cdp_context.overlay_state.clone(),
                    )
                })
                .ok();
        }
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
pub(super) fn set_current_thread_priority_highest() {
    use windows::Win32::System::Threading::{
        GetCurrentThread, SetThreadPriority, THREAD_PRIORITY_HIGHEST,
    };

    // Keep log-event handling responsive without polling the UI tree.
    unsafe {
        let _ = SetThreadPriority(GetCurrentThread(), THREAD_PRIORITY_HIGHEST);
    }
}

#[cfg(test)]
mod tests {
    use super::log_source::{extract_log_event, is_complete_conversation_id};
    use super::render::render_focus_with_reset;
    use super::resolve::{extract_buyer_id, extract_conversation_id};
    use super::*;
    use crate::store::Store;
    use csagent_proto::{
        Actor, EventBatchRequest, FocusResolveRequest, MessageContent, PlatformEvent,
        PlatformEventPayload,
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
            "千牛日志事件".to_string(),
        );
        assert_eq!(focus_state.current(), Some("v1/native-new".to_string()));
    }

    #[test]
    fn cdp_assist_can_switch_early_but_native_log_wins_back() {
        let focus_state = FocusState::new();
        focus_state.set_resolved_source(
            FocusSource::NativeLog,
            Some("v1/native-old".to_string()),
            "千牛日志".to_string(),
        );
        assert!(
            focus_state.set_resolved_cdp_assist("v1/cdp".to_string(), "CDP 推送命中".to_string(),)
        );
        assert_eq!(focus_state.current(), Some("v1/cdp".to_string()));
        assert_eq!(focus_state.snapshot().source, Some(FocusSource::CdpAssist));

        focus_state.set_resolved_source(
            FocusSource::NativeLog,
            Some("v1/native-new".to_string()),
            "千牛日志事件".to_string(),
        );
        assert_eq!(focus_state.current(), Some("v1/native-new".to_string()));
        assert_eq!(focus_state.snapshot().source, Some(FocusSource::NativeLog));
    }

    #[test]
    fn server_focus_hint_does_not_record_audit_and_native_wins_back() {
        let audit = Arc::new(crate::audit::AuditTrail::new());
        let focus_state = FocusState::new();
        focus_state.set_audit(audit.clone());
        assert!(focus_state.set_server_focus(Some("v1/server".to_string())));
        assert_eq!(focus_state.current(), Some("v1/server".to_string()));
        assert!(audit.drain(10).is_empty());
        assert!(!focus_state.set_server_focus(Some("v1/server".to_string())));
        focus_state.set_resolved_source(
            FocusSource::NativeLog,
            Some("v1/native".to_string()),
            "千牛日志".to_string(),
        );
        assert_eq!(focus_state.current(), Some("v1/native".to_string()));
        assert_eq!(audit.drain(10).len(), 1);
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
                buyer_id: Some("tb_buyer".to_string()),
                customer_profile: None,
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
                order: None,
                logistics: None,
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

    #[test]
    fn switching_to_uncaptured_conversation_resets_overlay_presentation() {
        let store = temp_store();
        let focus_state = FocusState::new();
        let overlay_state = Arc::new(Mutex::new(OverlayState::default()));
        let conversation_a = "2223047093745.1-2218407736478.1#11001@cntaobao";
        store
            .ingest_batch(&EventBatchRequest {
                batch_id: None,
                events: vec![event("evt-a", conversation_a, "A会话买家消息")],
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
        focus_state.set_resolved_source(
            FocusSource::NativeLog,
            Some(key_a),
            "千牛会话焦点".to_string(),
        );
        render_focus(&store, &overlay_state, &focus_state, None);
        assert_eq!(overlay_state.lock().unwrap().customer_text, "A会话买家消息");

        // The operator selects conversation B, which has no captured
        // messages: focus clears and the overlay must drop A's content
        // instead of continuing to display it.
        focus_state.set_resolved_source(FocusSource::NativeLog, None, "暂无采集记录".to_string());
        render_focus_with_reset(&store, &overlay_state, &focus_state, None, true);

        let state = overlay_state.lock().unwrap().clone();
        assert_eq!(state.customer_text, "");
        assert_eq!(state.draft, "");
        assert_eq!(state.status, "暂无采集记录");
    }
}
