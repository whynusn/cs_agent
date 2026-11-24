//! Resolve UIA/log observations against canonical backend sessions.

use std::sync::{Arc, Mutex};

use csagent_proto::FocusResolveRequest;

use crate::config::AgentConfig;
use crate::overlay::OverlayState;
use crate::store::Store;

use super::render::render_focus_with_reset;
use super::*;

#[cfg_attr(not(windows), allow(dead_code))]
pub(super) fn resolve_conversation_id(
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
        // Short enough for the overlay status pill; the conversation id is
        // already recorded in the focus trace and audit history.
        "暂无采集记录".to_string()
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

pub(super) fn extract_conversation_id(texts: &[String]) -> Option<String> {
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

pub(super) fn extract_buyer_id(texts: &[String], operator_account: &str) -> Option<String> {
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
pub(super) fn focus_request_from_observation(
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
pub(super) fn resolve_observation(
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
pub(super) fn resolve_observation_assist(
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
