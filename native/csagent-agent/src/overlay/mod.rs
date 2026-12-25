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

#[cfg_attr(not(windows), allow(dead_code))]
pub mod motion;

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

/// Return true when a draft still carries unresolved placeholder tokens
/// (XX元 / XX市 / template braces) that must be replaced before sending.
#[cfg_attr(not(windows), allow(dead_code))]
pub fn draft_has_placeholders(draft: &str) -> bool {
    draft.contains("XX") || draft.contains('{') || draft.contains('}')
}

/// Whether copying this draft requires a two-step operator confirmation.
#[cfg_attr(not(windows), allow(dead_code))]
pub fn draft_requires_copy_confirmation(
    draft: &str,
    confirmations: &[String],
    card_requires_ack: bool,
) -> bool {
    card_requires_ack || !confirmations.is_empty() || draft_has_placeholders(draft)
}

/// Wrap-around stepping for the multi-item confirmation switcher.
#[cfg_attr(not(windows), allow(dead_code))]
pub fn cycle_confirmation_index(current: usize, total: usize, delta: isize) -> usize {
    if total == 0 {
        return 0;
    }
    let len = total as isize;
    let cur = (current.min(total - 1)) as isize;
    ((cur + delta).rem_euclid(len)) as usize
}

/// Two-click copy gate: never copy risky/slot drafts on the first click.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[cfg_attr(not(windows), allow(dead_code))]
pub enum CopyGate {
    CopyNow,
    RequireConfirm,
}

#[cfg_attr(not(windows), allow(dead_code))]
pub fn copy_gate(needs_confirmation: bool, already_armed: bool) -> CopyGate {
    if !needs_confirmation || already_armed {
        CopyGate::CopyNow
    } else {
        CopyGate::RequireConfirm
    }
}
#[cfg_attr(not(windows), allow(dead_code))]
const MAX_CUSTOMER_CARDS: usize = 24;

/// One customer entry in the expandable multi-customer overview.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct CustomerCard {
    pub session_key: String,
    pub customer_text: String,
    pub draft: String,
    pub status: String,
    pub requires_ack: bool,
    pub updated_at: String,
    /// Source push id so copy/dismiss on a selected row attributes correctly.
    pub push_id: Option<String>,
    /// Compact buyer identifier rendered inside the circular avatar.
    pub avatar_label: String,
}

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
    /// Multi-customer overview cards, newest activity first.
    pub customers: Vec<CustomerCard>,
    /// Session key currently focused in the client; drives the master list anchor.
    pub focused_session_key: Option<String>,
    /// Currently selected session key for preview inside the expanded view.
    pub preview_session_key: Option<String>,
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

    /// Step back to the previous draft version and return its text.
    pub fn prev_draft(&mut self) -> &str {
        if self.reply_drafts.len() > 1 {
            let len = self.reply_drafts.len();
            self.draft_index = (self.draft_index + len - 1) % len;
            self.draft = self.reply_drafts[self.draft_index].clone();
            self.refresh_detail_line();
        }
        &self.draft
    }

    /// Compact pagination label such as `1/2` for the draft stepper.
    pub fn version_label(&self) -> String {
        let total = self
            .reply_drafts
            .len()
            .max(usize::from(!self.draft.is_empty()))
            .max(1);
        format!("{}/{}", self.draft_index + 1, total)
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

/// Merge one customer card into the overview, keeping newest activity first.
#[cfg_attr(not(windows), allow(dead_code))]
pub fn upsert_customer_card(state: &mut OverlayState, card: CustomerCard) {
    if card.session_key.trim().is_empty() {
        return;
    }
    if let Some(existing) = state
        .customers
        .iter_mut()
        .find(|item| item.session_key == card.session_key)
    {
        *existing = card;
    } else {
        state.customers.push(card);
    }
    state
        .customers
        .sort_by(|a, b| b.updated_at.cmp(&a.updated_at));
    state.customers.truncate(MAX_CUSTOMER_CARDS);
}

/// Populate a deterministic multi-customer state for CI screenshot preview.
///
/// This never touches the local database or the server; it only feeds the
/// native window painter so layout, typography and animation can be verified
/// in GitHub Actions.
pub fn seed_preview_state(state: &mut OverlayState) {
    let card = |index: u32,
                avatar: &str,
                customer_text: &str,
                draft: &str,
                status: &str,
                requires_ack: bool,
                updated_at: &str| {
        CustomerCard {
            session_key: format!("preview/session-{index}"),
            customer_text: customer_text.into(),
            draft: draft.into(),
            status: status.into(),
            requires_ack,
            updated_at: updated_at.into(),
            push_id: Some(format!("preview-push-{index}")),
            avatar_label: avatar.into(),
        }
    };
    let focused = card(
        2,
        "742",
        "收到的礼盒少了一个赠品，这个怎么补？",
        "非常抱歉给您带来不便，请提供赠品照片，我们核实后为您补发。",
        "需人工确认",
        true,
        "2026-12-24T10:31:42Z",
    );
    // Focused session stays first so the master list order never jumps under
    // live previews; remaining customers follow newest activity.
    let cards = vec![
        focused.clone(),
        card(
            1,
            "318",
            "昨天拍的护肤品还没发货，能帮我催一下吗？",
            "亲，已为您核实订单，仓库正在加急处理，预计今天 18:00 前发出。",
            "待回复",
            false,
            "2026-12-24T10:32:11Z",
        ),
        card(
            3,
            "905",
            "想问下这款精华敏感肌可以用吗？",
            "这款精华配方温和，建议先在耳后做局部测试后再全脸使用哦。",
            "待回复",
            false,
            "2026-12-24T10:29:18Z",
        ),
        card(
            4,
            "266",
            "快递显示签收了但我没拿到，麻烦查一下。",
            "",
            "等待建议",
            false,
            "2026-12-24T10:27:05Z",
        ),
        card(
            5,
            "104",
            "优惠券叠加规则是什么，满减还能一起用吗？",
            "满减与店铺券可叠加，具体以结算页展示的实付金额为准。",
            "待回复",
            false,
            "2026-12-24T10:25:50Z",
        ),
    ];

    *state = OverlayState {
        status: "需人工确认".into(),
        customer_text: focused.customer_text.clone(),
        draft: focused.draft.clone(),
        reply_drafts: vec![
            focused.draft.clone(),
            "您好，赠品漏发我们优先为您补寄，方便发一下礼盒和清单照片吗？".into(),
        ],
        draft_index: 0,
        confirmation_items: vec![
            "话术含补偿金额 XX元 槽位，请填入已授权真实金额".into(),
            "草稿涉及补发动作表述，请确认已实际办理后再发送".into(),
        ],
        evidence_count: 3,
        risk_count: 1,
        customers: cards,
        focused_session_key: Some(focused.session_key.clone()),
        preview_session_key: None,
        current_push_id: focused.push_id.clone(),
        ..OverlayState::default()
    };
    state.refresh_detail_line();
}

/// Run the overlay until the user closes it.
pub fn run(state: Arc<Mutex<OverlayState>>, preview: bool) -> Result<(), String> {
    if preview {
        if let Ok(mut guard) = state.lock() {
            seed_preview_state(&mut guard);
        }
    }
    #[cfg(windows)]
    {
        win32::run(state, preview)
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

    #[test]
    fn upsert_customer_card_keeps_newest_activity_first() {
        let mut state = OverlayState::default();
        upsert_customer_card(
            &mut state,
            CustomerCard {
                session_key: "a".into(),
                customer_text: "A".into(),
                updated_at: "2026-12-24T10:00:00Z".into(),
                ..CustomerCard::default()
            },
        );
        upsert_customer_card(
            &mut state,
            CustomerCard {
                session_key: "b".into(),
                customer_text: "B".into(),
                updated_at: "2026-12-24T10:01:00Z".into(),
                ..CustomerCard::default()
            },
        );
        assert_eq!(state.customers.len(), 2);
        assert_eq!(state.customers[0].session_key, "b");

        upsert_customer_card(
            &mut state,
            CustomerCard {
                session_key: "a".into(),
                customer_text: "A 更新".into(),
                updated_at: "2026-12-24T10:02:00Z".into(),
                ..CustomerCard::default()
            },
        );
        assert_eq!(state.customers.len(), 2);
        assert_eq!(state.customers[0].session_key, "a");
        assert_eq!(state.customers[0].customer_text, "A 更新");
    }

    #[test]
    fn prev_draft_cycles_and_updates_pagination_label() {
        let mut state = OverlayState::default();
        let push = serde_json::json!({
            "push_id": "push-p",
            "decision": {"reply_draft": "版本一", "reply_drafts": ["版本一", "版本二"]}
        });
        apply_push(&mut state, Some(&push), "咨询");
        assert_eq!(state.version_label(), "1/2");
        assert_eq!(state.prev_draft(), "版本二");
        assert_eq!(state.version_label(), "2/2");
        assert_eq!(state.prev_draft(), "版本一");
        assert_eq!(state.version_label(), "1/2");
    }

    #[test]
    fn seed_preview_state_fills_multi_customer_view() {
        let mut state = OverlayState::default();
        seed_preview_state(&mut state);
        assert!(state.customers.len() >= 5);
        assert_eq!(
            state.customers[0].session_key,
            state.focused_session_key.clone().unwrap()
        );
        assert_eq!(state.preview_session_key, None);
        assert_eq!(state.version_label(), "1/2");
        assert!(state.confirmation_items.len() >= 2);
    }

    #[test]
    fn placeholder_and_ack_copy_gate_requires_second_click() {
        assert!(draft_has_placeholders("补偿 XX元 给您"));
        assert!(draft_has_placeholders("发到 {city}"));
        assert!(!draft_has_placeholders("亲亲 我们核实后马上回复您"));
        let confirmations = vec!["请核对补偿金额".to_string()];
        assert!(draft_requires_copy_confirmation(
            "干净的草稿",
            &confirmations,
            false
        ));
        assert!(draft_requires_copy_confirmation("干净的草稿", &[], true));
        assert!(draft_requires_copy_confirmation("含 XX市 槽位", &[], false));
        assert!(!draft_requires_copy_confirmation("干净的草稿", &[], false));

        assert_eq!(copy_gate(true, false), CopyGate::RequireConfirm);
        assert_eq!(copy_gate(true, true), CopyGate::CopyNow);
        assert_eq!(copy_gate(false, false), CopyGate::CopyNow);
        assert_eq!(cycle_confirmation_index(0, 3, -1), 2);
        assert_eq!(cycle_confirmation_index(2, 3, 1), 0);
        assert_eq!(cycle_confirmation_index(0, 0, 1), 0);
    }
}
