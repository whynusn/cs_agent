//! Lightweight customer-facing overlay shell.
//!
//! The window intentionally shows only what an operator needs while chatting:
//! the buyer's latest request, a reply draft, and copy/dismiss actions. Backend
//! diagnostics stay in logs and the local HTTP API.

#[cfg(windows)]
use std::sync::atomic::{AtomicIsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Instant, SystemTime};

#[cfg(windows)]
mod win32;

#[cfg(windows)]
static OVERLAY_WINDOW: AtomicIsize = AtomicIsize::new(0);

/// Ask the native overlay thread to refresh immediately after a focus/push change.
#[cfg(windows)]
pub(crate) fn request_refresh() {
    use windows::Win32::Foundation::{HWND, LPARAM, WPARAM};
    use windows::Win32::UI::WindowsAndMessaging::{PostMessageW, WM_APP};

    let hwnd = OVERLAY_WINDOW.load(Ordering::SeqCst);
    if hwnd != 0 {
        unsafe {
            let _ = PostMessageW(
                Some(HWND(hwnd as *mut core::ffi::c_void)),
                WM_APP + 1,
                WPARAM(0),
                LPARAM(0),
            );
        }
    }
}

#[cfg(not(windows))]
pub(crate) fn request_refresh() {}

/// A copy/dismiss action observed on the overlay window, queued for the relay.
#[derive(Debug, Clone)]
pub struct OverlayAction {
    /// Action name, e.g. `copy` or `dismiss`.
    pub action: String,
    /// Push the action applies to, when known.
    pub push_id: Option<String>,
}

/// User-facing presentation state.
#[derive(Debug, Clone, Default)]
#[cfg_attr(not(windows), allow(dead_code))]
pub struct OverlayState {
    /// Short operator-facing state, such as `待回复` or `已复制`.
    pub status: String,
    /// Latest buyer request, trimmed for display.
    pub customer_text: String,
    /// Reply draft offered for copy/editing.
    pub draft: String,
    /// Temporary feedback expiry, such as copy confirmation.
    pub notice_until: Option<Instant>,
    /// Presentation diagnostics: when a focus/push asked for a repaint.
    pub refresh_requested_at: Option<SystemTime>,
    /// Presentation diagnostics: when the native window handled the repaint.
    pub refresh_handled_at: Option<SystemTime>,
    /// Push currently displayed, used to attribute copy/dismiss actions.
    pub current_push_id: Option<String>,
    /// Action observed by the native window, drained by the relay.
    pub pending_action: Option<OverlayAction>,
}

/// Apply the newest backend push without exposing protocol/session internals.
pub fn apply_push(
    state: &mut OverlayState,
    push: Option<&serde_json::Value>,
    latest_customer_text: &str,
) {
    if !latest_customer_text.trim().is_empty() {
        state.customer_text = latest_customer_text.trim().to_string();
    }

    let draft = push
        .and_then(|push| push.get("decision"))
        .and_then(|decision| decision.get("reply_draft"))
        .and_then(serde_json::Value::as_str)
        .unwrap_or_default()
        .trim();

    state.notice_until = None;
    state.refresh_requested_at = Some(SystemTime::now());
    state.current_push_id = push
        .and_then(|push| push.get("push_id"))
        .and_then(serde_json::Value::as_str)
        .map(str::to_string);
    if !draft.is_empty() {
        state.draft = draft.to_string();
        state.status = "待回复".to_string();
    } else if state.draft.trim().is_empty() {
        state.status = "等待买家消息".to_string();
    } else {
        state.status = "待回复".to_string();
    }

    if state.customer_text.trim().is_empty() {
        state.customer_text = "新的买家消息".to_string();
    }

    request_refresh();
}

/// Run the overlay until the user closes it.
pub fn run(state: Arc<Mutex<OverlayState>>) -> Result<(), String> {
    #[cfg(windows)]
    {
        win32::run(state)
    }
    #[cfg(not(windows))]
    {
        let _ = state;
        loop {
            std::thread::sleep(std::time::Duration::from_millis(1000));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn apply_push_updates_customer_text_and_draft() {
        let mut state = OverlayState::default();
        let push = serde_json::json!({
            "push_id": "push-1",
            "decision": {"reply_draft": "您好，正在处理。"}
        });

        apply_push(&mut state, Some(&push), "付款失败了");

        assert_eq!(state.customer_text, "付款失败了");
        assert_eq!(state.draft, "您好，正在处理。");
        assert_eq!(state.status, "待回复");
        assert_eq!(state.current_push_id.as_deref(), Some("push-1"));
    }

    #[test]
    fn keeps_waiting_state_without_a_draft() {
        let mut state = OverlayState::default();

        apply_push(&mut state, None, "");

        assert_eq!(state.status, "等待买家消息");
        assert!(state.draft.is_empty());
    }
}
