//! Overlay rendering for the currently focused session.

use std::sync::{Arc, Mutex};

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

    if let Ok(mut state) = overlay_state.lock() {
        crate::overlay::apply_push(&mut state, latest_push.as_ref(), &latest_customer_text);
    }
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
