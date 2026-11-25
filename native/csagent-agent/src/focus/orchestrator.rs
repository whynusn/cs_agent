//! Focus trigger orchestrator: shared context and the main dispatch loop.

#[cfg(windows)]
use std::sync::{Arc, Mutex};

#[cfg(windows)]
use crate::config::AgentConfig;
#[cfg(windows)]
use crate::overlay::OverlayState;
#[cfg(windows)]
use crate::store::Store;

#[cfg(windows)]
use super::log_source::LogReader;
#[cfg(windows)]
use super::memory_source::MemoryReader;
#[cfg(windows)]
use super::uia_source::{
    record_uia_signals, spawn_uia_event_listener, uia_probe_loop, UiaEventBridge, UiaEventSignal,
    UiaProbeRequest, UiaScanOrigin,
};
#[cfg(windows)]
use super::*;

#[cfg(windows)]
#[derive(Clone)]
pub(super) struct FocusContext {
    pub(super) config: AgentConfig,
    pub(super) store: Arc<Store>,
    pub(super) focus_state: Arc<FocusState>,
    pub(super) overlay_state: Arc<Mutex<OverlayState>>,
    pub(super) trigger_sender: std::sync::mpsc::Sender<FocusTrigger>,
}

/// Triggers enter one pool. A trigger never owns file offsets or parse state;
/// those belong to the corresponding data-source probe.
#[cfg(windows)]
#[derive(Debug, Clone)]
pub(super) enum FocusTrigger {
    NativeLogChanged,
    #[allow(dead_code)]
    NativeLogPoll,
    Uia(UiaEventSignal),
    #[allow(dead_code)]
    MemoryHotRegionChanged,
    TimerFallback,
}

/// Memory data-source probe: when enabled, `scan_hot` starts a background
/// poller over Qianniu's pending log buffers (validated signature:
/// `SetActiveCid cid=...`, visible ~100ms before the app.log flush). The
/// trigger arm below stays as a manual re-entry point; the poller resolves
/// switches directly on its own thread.
#[cfg(windows)]
pub(super) fn orchestrator_loop(
    context: FocusContext,
    receiver: std::sync::mpsc::Receiver<FocusTrigger>,
) {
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
    // Idempotent: starts the pending-log-buffer poller when the memory assist
    // is enabled, otherwise records the one-off "disabled" trace.
    memory_reader.scan_hot(&context);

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
                // A directory notification can land slightly before the log
                // bytes are visible to our shared read. Retry briefly instead
                // of letting the switch wait for the next fallback tick.
                let mut attempts = 0u32;
                loop {
                    attempts += 1;
                    if log_reader.read_tail(&context, "event") || attempts >= 5 {
                        break;
                    }
                    std::thread::sleep(std::time::Duration::from_millis(50));
                }
                if attempts > 1 {
                    context
                        .focus_state
                        .record_trace("log_read_retries", format!("attempts={attempts}"));
                }
            }
            FocusTrigger::NativeLogPoll => {
                log_reader.read_tail(&context, "poll");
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
