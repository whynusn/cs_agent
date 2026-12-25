//! Lightweight customer-facing overlay shell.
//!
//! The window shows the buyer's latest request, the active reply draft,
//! operator confirmations / risk hints, evidence and draft version counters,
//! plus copy/dismiss actions. Backend protocol internals stay in logs and the
//! local HTTP API.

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

/// A copy/dismiss/version action observed on the overlay window, queued for the relay.
#[derive(Debug, Clone)]
pub struct OverlayAction {
    /// Action name, e.g. `copy`, `dismiss`, or `next_draft`.
    pub action: String,
    /// Push the action applies to, when known.
    pub push_id: Option<String>,
}

const MAX_CONFIRMATIONS: usize = 4;
const MAX_CONFIRMATION_CHARS: usize = 72;

fn _string_list(value: Option<&serde_json::Value>, limit: usize) -> Vec<String> {
    let Some(array) = value.and_then(serde_json::Value::as_array) else {
        return Vec::new();
    };
    array
        .iter()
        .filter_map(|item| item.as_str().map(str::trim))
        .filter(|text| !text.is_empty())
        .take(limit)
        .map(|text| text.chars().take(MAX_CONFIRMATION_CHARS).collect())
        .collect()
}

/// User-facing presentation state.
#[derive(Debug, Clone, Default)]
#[cfg_attr(not(windows), allow(dead_code))]
pub struct OverlayState {
    /// Short operator-facing state, such as `待回复` or `需人工确认`.
    pub status: String,
    /// Latest buyer request, trimmed for display.
    pub customer_text: String,
    /// Reply draft offered for copy/editing.
    pub draft: String,
    /// All generated draft versions, when the backend provides multiple.
    pub reply_drafts: Vec<String>,
    /// Currently displayed draft version index.
    pub draft_index: usize,
    /// Concise human-in-the-loop confirmation items and risks.
    pub confirmation_items: Vec<String>,
    /// Compact evidence/risk/version footer for operator triage.
    pub detail_line: String,
    /// Counts backing the footer so draft version switches keep it in sync.
    pub evidence_count: usize,
    pub risk_count: usize,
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

#[cfg_attr(not(windows), allow(dead_code))]
impl OverlayState {
    /// Return the draft version currently selected for display.
    pub fn active_draft(&self) -> &str {
        self.reply_drafts
            .get(self.draft_index)
            .map(String::as_str)
            .unwrap_or(&self.draft)
    }

    /// Cycle to the next available draft version and return its text.
    pub fn next_draft(&mut self) -> &str {
        if self.reply_drafts.len() > 1 {
            self.draft_index = (self.draft_index + 1) % self.reply_drafts.len();
            self.draft = self.reply_drafts[self.draft_index].clone();
            self.refresh_detail_line();
        }
        &self.draft
    }

    /// Recompute the evidence/risk/version footer from the current draft index.
    pub fn refresh_detail_line(&mut self) {
        let total = self
            .reply_drafts
            .len()
            .max(usize::from(!self.draft.is_empty()))
            .max(1);
        self.detail_line = format!(
            "证据 {} · 风险 {} · 草稿 {}/{}",
            self.evidence_count,
            self.risk_count,
            self.draft_index + 1,
            total
        );
    }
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

    let decision = push.and_then(|push| push.get("decision"));
    let draft = decision
        .and_then(|decision| decision.get("reply_draft"))
        .and_then(serde_json::Value::as_str)
        .unwrap_or_default()
        .trim();

    let reply_drafts = _string_list(
        decision.and_then(|decision| decision.get("reply_drafts")),
        3,
    );
    let mut confirmations: Vec<String> = Vec::new();
    for signal in decision
        .and_then(|decision| decision.get("operator_signals"))
        .and_then(serde_json::Value::as_array)
        .into_iter()
        .flatten()
        .take(6)
    {
        let requires_ack = signal
            .get("requires_ack")
            .and_then(serde_json::Value::as_bool)
            .unwrap_or(false);
        let severity = signal
            .get("severity")
            .and_then(serde_json::Value::as_str)
            .unwrap_or("");
        if !requires_ack && severity != "warning" && severity != "high" {
            continue;
        }
        if let Some(message) = signal.get("message").and_then(serde_json::Value::as_str) {
            let trimmed = message.trim();
            if !trimmed.is_empty() {
                confirmations.push(trimmed.chars().take(MAX_CONFIRMATION_CHARS).collect());
            }
        }
    }
    for field in ["missing_facts", "reply_cautions"] {
        confirmations.extend(_string_list(
            decision.and_then(|decision| decision.get(field)),
            3,
        ));
    }
    let mut seen = std::collections::HashSet::new();
    confirmations.retain(|item| seen.insert(item.clone()));
    confirmations.truncate(MAX_CONFIRMATIONS);

    let risk_flags = _string_list(decision.and_then(|decision| decision.get("risk_flags")), 6);
    let evidence_ids = _string_list(
        decision.and_then(|decision| decision.get("evidence_ids")),
        6,
    );
    state.evidence_count = evidence_ids.len();
    state.risk_count = risk_flags.len();
    state.draft_index = 0;

    state.notice_until = None;
    state.refresh_requested_at = Some(SystemTime::now());
    state.current_push_id = push
        .and_then(|push| push.get("push_id"))
        .and_then(serde_json::Value::as_str)
        .map(str::to_string);
    state.draft = reply_drafts
        .first()
        .cloned()
        .unwrap_or_else(|| draft.to_string());
    state.reply_drafts = reply_drafts;
    state.confirmation_items = confirmations;
    state.refresh_detail_line();
    state.status = if !risk_flags.is_empty() || !state.confirmation_items.is_empty() {
        "需人工确认".to_string()
    } else if !state.draft.is_empty() {
        "待回复".to_string()
    } else {
        "等待买家消息".to_string()
    };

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
        assert!(state.confirmation_items.is_empty());
    }

    #[test]
    fn keeps_waiting_state_without_a_draft() {
        let mut state = OverlayState::default();

        apply_push(&mut state, None, "");

        assert_eq!(state.status, "等待买家消息");
        assert!(state.draft.is_empty());
    }

    #[test]
    fn apply_push_extracts_confirmations_risks_evidence_and_draft_versions() {
        let mut state = OverlayState::default();
        let push = serde_json::json!({
            "push_id": "push-2",
            "decision": {
                "reply_draft": "版本一",
                "reply_drafts": ["版本一", "版本二"],
                "operator_signals": [
                    {"code": "REPLY_DRAFT_READY", "severity": "info", "requires_ack": false, "message": "草稿已就绪"},
                    {"code": "MANUAL_AMOUNT_REQUIRED", "severity": "warning", "requires_ack": true, "message": "请填写已授权的实际金额"}
                ],
                "missing_facts": ["物流快照已超过 600 秒"],
                "reply_cautions": ["先查看图片或附件"],
                "risk_flags": ["requires_verified_slot"],
                "evidence_ids": ["kn_builtin_sop_compensation_v1"]
            }
        });

        apply_push(&mut state, Some(&push), "能补偿多少");
        assert_eq!(state.status, "需人工确认");
        assert_eq!(state.draft, "版本一");
        assert_eq!(state.reply_drafts.len(), 2);
        assert!(!state
            .confirmation_items
            .iter()
            .any(|item| item.contains("草稿已就绪")));
        assert!(state
            .confirmation_items
            .iter()
            .any(|item| item.contains("已授权")));
        assert!(state
            .confirmation_items
            .iter()
            .any(|item| item.contains("物流快照")));
        assert!(state.detail_line.contains("证据 1"));
        assert!(state.detail_line.contains("风险 1"));
        assert!(state.detail_line.contains("草稿 1/2"));

        assert_eq!(state.next_draft(), "版本二");
        assert!(state.detail_line.contains("草稿 2/2"));
        assert_eq!(state.next_draft(), "版本一");
        assert!(state.detail_line.contains("草稿 1/2"));
    }
}
