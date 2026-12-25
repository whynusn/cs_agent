//! Overlay rendering for the currently focused session.

use std::sync::{Arc, Mutex};

use serde_json::Value;

use crate::overlay::OverlayState;
use crate::store::Store;

use super::*;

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
        // The native window caches the last paint and only re-reads the state
        // on an explicit refresh message.  Without this nudge it would keep
        // showing the previous conversation after focus clears.
        crate::overlay::request_refresh();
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

    let cards = customer_cards(
        store,
        &session_key,
        &latest_customer_text,
        latest_push.as_ref(),
    );
    if let Ok(mut state) = overlay_state.lock() {
        crate::overlay::apply_push(&mut state, latest_push.as_ref(), &latest_customer_text);
        state.focused_session_key = Some(session_key.clone());
        state.customers = cards;
    }
}

/// Derive a short 1–3 digit buyer tag from `conversation_id` for avatars.
fn avatar_label(conversation_id: &str) -> String {
    let head = conversation_id
        .split(['.', '#', '-'])
        .next()
        .unwrap_or("")
        .trim();
    let digits: Vec<char> = head.chars().filter(|c| c.is_ascii_digit()).collect();
    if digits.is_empty() {
        return "客".to_string();
    }
    let start = digits.len().saturating_sub(3);
    digits[start..].iter().collect()
}

/// Build the multi-customer overview from local SQLite state.
fn customer_cards(
    store: &Store,
    focused_key: &str,
    focused_text: &str,
    focused_push: Option<&serde_json::Value>,
) -> Vec<crate::overlay::CustomerCard> {
    use crate::overlay::CustomerCard;

    let mut cards = Vec::new();
    let sessions = store.list_sessions(24).unwrap_or_default();
    for session in sessions {
        let Some(key) = session.get("session_key").and_then(Value::as_str) else {
            continue;
        };
        let push = if key == focused_key {
            focused_push.cloned()
        } else {
            store.latest_push_for_session(key).ok().flatten()
        };
        let customer_text = if key == focused_key {
            focused_text.to_string()
        } else {
            store
                .latest_customer_message_for_session(key)
                .ok()
                .flatten()
                .unwrap_or_default()
        };
        let decision = push.as_ref().and_then(|item| item.get("decision"));
        let draft = decision
            .and_then(|item| item.get("reply_draft"))
            .and_then(Value::as_str)
            .unwrap_or_default()
            .trim()
            .to_string();
        let requires_ack = decision
            .and_then(|item| item.get("operator_signals"))
            .and_then(Value::as_array)
            .map(|items| {
                items.iter().any(|signal| {
                    signal
                        .get("requires_ack")
                        .and_then(Value::as_bool)
                        .unwrap_or(false)
                })
            })
            .unwrap_or(false);
        let status = if !draft.is_empty() {
            if requires_ack {
                "需人工确认"
            } else {
                "待回复"
            }
        } else {
            "等待建议"
        };
        let updated_at = session
            .get("updated_at")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_string();
        let push_id = push
            .as_ref()
            .and_then(|item| item.get("push_id"))
            .and_then(Value::as_str)
            .map(str::to_string);
        let conversation_id = session
            .get("conversation_id")
            .and_then(Value::as_str)
            .unwrap_or_default();
        cards.push(CustomerCard {
            session_key: key.to_string(),
            customer_text: customer_text.chars().take(80).collect(),
            draft: draft.chars().take(120).collect(),
            status: status.to_string(),
            requires_ack,
            updated_at,
            push_id,
            avatar_label: avatar_label(conversation_id),
        });
    }
    // Keep the focused session pinned to the top of the master list so its
    // position never shifts under incoming background pushes.
    cards.sort_by(|a, b| {
        let a_focused = a.session_key == focused_key;
        let b_focused = b.session_key == focused_key;
        b_focused
            .cmp(&a_focused)
            .then_with(|| b.updated_at.cmp(&a.updated_at))
    });
    cards.truncate(24);
    cards
}

#[cfg_attr(not(windows), allow(dead_code))]
pub(super) fn render_focus_with_reset(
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
