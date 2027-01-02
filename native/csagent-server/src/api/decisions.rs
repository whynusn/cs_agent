use std::sync::mpsc::{self, Sender};
use std::sync::Arc;
use std::thread;

use csagent_proto::now_plus_seconds;
use serde_json::{json, Value};

use crate::api::overlay::OverlayHub;
use crate::api::{AppState, RequestContext};
use crate::infra::{SessionRecord, SqliteStore};
use crate::knowledge::HistoryTurn;
use crate::rules::{Action, PriorState};
use crate::workflow::types::{DecisionRequest, DecisionResponse};
use crate::workflow::DecisionWorkflow;

pub struct PreparedDecision {
    pub request: DecisionRequest,
    pub session: Option<SessionRecord>,
}

fn internal_error(error: impl std::fmt::Display) -> (u16, String) {
    (500, error.to_string())
}

fn load_session_for_request(
    value: &Value,
    request: &DecisionRequest,
    state: &AppState,
) -> Result<Option<SessionRecord>, (u16, String)> {
    if let Some(session_id) = value
        .get("session_id")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|value| !value.is_empty())
    {
        return state
            .store
            .get_session(session_id)
            .map_err(internal_error)?
            .map(Some)
            .ok_or_else(|| (404, "session not found".to_string()));
    }
    if let Some(session_key) = value
        .get("session_key")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|value| !value.is_empty())
    {
        return state
            .store
            .get_session_by_key(session_key)
            .map_err(internal_error)?
            .map(Some)
            .ok_or_else(|| (404, "session not found".to_string()));
    }
    if let Some(conversation_id) = request
        .conversation_id
        .as_deref()
        .map(str::trim)
        .filter(|value| !value.is_empty())
    {
        let platform = value.get("platform").and_then(Value::as_str);
        return state
            .store
            .find_session_by_conversation(platform, request.shop_id.as_deref(), conversation_id)
            .map_err(internal_error);
    }
    Ok(None)
}

fn history_turn(message: &Value) -> HistoryTurn {
    HistoryTurn {
        message_id: message
            .get("source_message_id")
            .and_then(Value::as_str)
            .filter(|value| !value.is_empty())
            .map(str::to_string)
            .or_else(|| {
                message
                    .get("event_id")
                    .and_then(Value::as_str)
                    .map(str::to_string)
            }),
        actor_type: message
            .get("actor_type")
            .and_then(Value::as_str)
            .unwrap_or("customer")
            .to_string(),
        text: message
            .get("display_text")
            .or_else(|| message.get("text"))
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string(),
        occurred_at: message
            .get("occurred_at")
            .and_then(Value::as_str)
            .map(str::to_string),
    }
}

pub fn prepare_decision(
    ctx: &RequestContext,
    state: &AppState,
) -> Result<PreparedDecision, (u16, String)> {
    let value: Value = serde_json::from_str(&ctx.body)
        .map_err(|error| (400, format!("invalid decision request: {error}")))?;
    let mut request: DecisionRequest = serde_json::from_value(value.clone())
        .map_err(|error| (400, format!("invalid decision request: {error}")))?;
    if request.message.trim().is_empty() {
        return Err((400, "message is required".to_string()));
    }
    let session = load_session_for_request(&value, &request, state)?;
    if let Some(session) = &session {
        if request.shop_id.is_none() {
            request.shop_id = Some(session.shop_id.clone());
        }
        if request.conversation_id.is_none() {
            request.conversation_id = Some(session.conversation_id.clone());
        }
        if request.product_ids.is_empty() {
            request.product_ids = session.product_ids.clone();
        }
        if request.facts.is_empty() {
            request.facts = state
                .store
                .get_session_facts(&session.session_id)
                .map_err(internal_error)?;
        }
        if request.history.is_empty() {
            let messages = state
                .store
                .list_session_messages(&session.session_id, 50)
                .map_err(internal_error)?;
            let messages = messages
                .iter()
                .filter(|message| {
                    matches!(
                        message.get("message_type").and_then(Value::as_str),
                        Some("text" | "image" | "file" | "")
                    )
                })
                .collect::<Vec<_>>();
            let mut turns = messages
                .iter()
                .map(|message| history_turn(message))
                .collect::<Vec<_>>();
            if let Some(last) = turns.last() {
                if last.actor_type == "customer" && last.text.trim() == request.message.trim() {
                    turns.pop();
                }
            }
            let start = turns.len().saturating_sub(20);
            request.history = turns.split_off(start);
        }
        if request.prior_state == PriorState::default() {
            request.prior_state = state
                .store
                .get_session_negotiation(&session.session_id)
                .map_err(internal_error)?;
        }
    }
    Ok(PreparedDecision { request, session })
}

fn next_prior_state(prior: &PriorState, response: &DecisionResponse) -> PriorState {
    let same_scenario = prior.scenario_intent == response.scenario;
    let mut next = if same_scenario {
        prior.clone()
    } else {
        PriorState::default()
    };
    next.scenario_intent = response.scenario.clone();
    next.intent = response.intent.clone();
    next.step = response.step;
    if !same_scenario {
        next.ladder_index = 0;
    }
    if let Some(index) = response
        .ladder
        .iter()
        .position(|value| *value == response.band[1])
    {
        next.ladder_index = index;
    } else if response.step >= 3 && !response.ladder.is_empty() {
        next.ladder_index = response.ladder.len() - 1;
    }
    next.at_ceiling = response.step >= 3
        || response
            .ladder
            .last()
            .is_some_and(|last| response.band[1] >= *last);
    next.return_unlocked = response.step >= 4 || (same_scenario && prior.return_unlocked);
    next
}

fn overlay_decision_fields(response: &DecisionResponse) -> (Value, Vec<Value>, Vec<String>) {
    let decision = match response.action {
        Action::Answer => "present",
        Action::AskClarification => "ask",
        Action::EscalateHuman => "escalate",
        Action::Wait => "ask",
    };
    let recommended_action = match response.action {
        Action::Answer => "reply_with_review",
        Action::AskClarification => "ask_clarification",
        Action::EscalateHuman => "escalate_human",
        Action::Wait => "wait",
    };
    let requires_ack = response.used_fallback || response.action != Action::Answer;
    let operator_signals = if requires_ack {
        vec![json!({
            "kind": "present",
            "code": if response.used_fallback { "FALLBACK_DRAFT" } else { "REVIEW_REQUIRED" },
            "severity": "warning",
            "message": if response.used_fallback {
                "本轮草稿使用了规则兜底或校验后话术，请人工确认后发送。"
            } else {
                "当前建议需要人工确认后再发送。"
            },
            "requires_ack": true,
        })]
    } else {
        Vec::new()
    };
    let mut cautions = Vec::new();
    if response.used_fallback {
        cautions.push(
            "本轮草稿为规则兜底/校验后话术，发送前请人工核对最新会话与订单信息。".to_string(),
        );
    }
    if response
        .risk_flags
        .iter()
        .any(|flag| flag == "requires_verified_slot")
    {
        cautions.push("涉及补偿金额，请核对补偿区间与订单事实后再发送。".to_string());
    }
    let decision_value = json!({
        "decision": decision,
        "action": response.action.as_str(),
        "reply_draft": response.draft,
        "reply_drafts": response.draft.iter().cloned().collect::<Vec<_>>(),
        "recommended_action": recommended_action,
        "context_revision": 0,
        "decision_id": response.decision_id,
        "used_fallback": response.used_fallback,
        "llm_source": response.llm_source,
        "scenario": response.scenario,
        "intent": response.intent,
        "step": response.step,
        "band": response.band,
        "ladder": response.ladder,
        "evidence_ids": response.evidence_ids,
        "constraints": response.constraints,
        "risk_flags": response.risk_flags,
        "missing_facts": response.missing_facts,
        "signals": response.signals,
        "decision_reason": response.decision_reason,
        "operator_signals": operator_signals,
        "reply_cautions": cautions,
    });
    (decision_value, operator_signals, cautions)
}

pub fn publish_decision_for_session(
    store: &SqliteStore,
    hub: &OverlayHub,
    push_ttl_secs: u64,
    session: &SessionRecord,
    response: &DecisionResponse,
    prior_before: &PriorState,
) -> Result<Value, String> {
    let next_prior = next_prior_state(prior_before, response);
    store
        .update_session_negotiation(&session.session_id, &next_prior)
        .map_err(|error| error.to_string())?;
    let (mut decision_value, _signals, _cautions) = overlay_decision_fields(response);
    if let Some(object) = decision_value.as_object_mut() {
        object.insert(
            "context_revision".to_string(),
            Value::Number(session.revision.into()),
        );
    }
    let expires_at = now_plus_seconds(push_ttl_secs);
    let payload = json!({
        "type": "decision",
        "session_id": session.session_id,
        "session_key": session.session_key,
        "decision_id": response.decision_id,
        "sequence": session.revision,
        "expires_at": expires_at,
        "replace_key": format!("{}:{}", session.session_id, session.revision),
        "decision": decision_value,
    });
    let push = store
        .save_overlay_push(
            &session.session_id,
            &session.session_key,
            Some(&response.decision_id),
            &payload,
            &expires_at,
        )
        .map_err(|error| error.to_string())?;
    hub.publish_push(&push);
    let push_id = push
        .get("push_id")
        .and_then(Value::as_str)
        .unwrap_or_default();
    store
        .attach_decision_context(
            &response.decision_id,
            &session.session_id,
            &session.session_key,
            session.revision,
            Some(push_id),
        )
        .map_err(|error| error.to_string())?;
    let _ = store.add_audit(
        "workflow",
        "decision.published",
        "overlay_push",
        push_id,
        &json!({
            "session_id": session.session_id,
            "decision_id": response.decision_id,
            "sequence": session.revision,
        }),
    );
    Ok(push)
}

pub fn execute_prepared(
    prepared: PreparedDecision,
    state: &AppState,
) -> Result<Value, (u16, String)> {
    let response = state
        .workflow
        .run(prepared.request.clone())
        .map_err(|error| (500, error.to_string()))?;
    let mut response_value =
        serde_json::to_value(&response).map_err(|error| (500, error.to_string()))?;
    if let Some(session) = prepared.session {
        let current = state
            .store
            .get_session(&session.session_id)
            .map_err(internal_error)?
            .unwrap_or(session);
        let push = publish_decision_for_session(
            &state.store,
            &state.hub,
            state.push_ttl_secs,
            &current,
            &response,
            &prepared.request.prior_state,
        )
        .map_err(|error| (500, error))?;
        if let Some(object) = response_value.as_object_mut() {
            object.insert("session_id".to_string(), Value::String(current.session_id));
            object.insert(
                "session_key".to_string(),
                Value::String(current.session_key),
            );
            object.insert(
                "context_revision".to_string(),
                Value::Number(current.revision.into()),
            );
            object.insert(
                "push_id".to_string(),
                push.get("push_id").cloned().unwrap_or(Value::Null),
            );
        }
    }
    Ok(response_value)
}

#[derive(Debug, Clone)]
pub struct DecisionJob {
    pub session_id: String,
    pub revision: u64,
}

#[derive(Clone)]
pub struct DecisionScheduler {
    sender: Sender<DecisionJob>,
}

impl DecisionScheduler {
    pub fn start(
        workflow: Arc<DecisionWorkflow>,
        store: SqliteStore,
        hub: OverlayHub,
        push_ttl_secs: u64,
    ) -> Self {
        let (sender, receiver) = mpsc::channel::<DecisionJob>();
        let _ = thread::Builder::new()
            .name("csagent-decision-scheduler".to_string())
            .spawn(move || {
                while let Ok(job) = receiver.recv() {
                    if let Err(error) = run_session_decision(
                        &workflow,
                        &store,
                        &hub,
                        push_ttl_secs,
                        &job.session_id,
                        job.revision,
                    ) {
                        eprintln!(
                            "csagent-server: scheduled decision failed session={} revision={} error={error}",
                            job.session_id, job.revision
                        );
                    }
                }
            });
        Self { sender }
    }

    pub fn submit(&self, session_id: &str, revision: u64) {
        let _ = self.sender.send(DecisionJob {
            session_id: session_id.to_string(),
            revision,
        });
    }
}

pub fn run_session_decision(
    workflow: &DecisionWorkflow,
    store: &SqliteStore,
    hub: &OverlayHub,
    push_ttl_secs: u64,
    session_id: &str,
    _requested_revision: u64,
) -> Result<Option<Value>, String> {
    let Some(session) = store
        .get_session(session_id)
        .map_err(|error| error.to_string())?
    else {
        return Ok(None);
    };
    if session.revision == 0 {
        return Ok(None);
    }
    if let Some(last) = store
        .latest_decision_revision(session_id)
        .map_err(|error| error.to_string())?
    {
        if last >= session.revision {
            return Ok(None);
        }
    }
    let messages = store
        .list_session_messages(session_id, 100)
        .map_err(|error| error.to_string())?;
    let messages = messages
        .into_iter()
        .filter(|message| {
            matches!(
                message.get("message_type").and_then(Value::as_str),
                Some("text" | "image" | "file" | "")
            )
        })
        .collect::<Vec<_>>();
    if messages.is_empty() {
        return Ok(None);
    }
    let chosen = messages
        .iter()
        .rev()
        .find(|message| {
            message.get("actor_type").and_then(Value::as_str) == Some("customer")
                && message
                    .get("display_text")
                    .or_else(|| message.get("text"))
                    .and_then(Value::as_str)
                    .is_some_and(|text| !text.trim().is_empty())
        })
        .or_else(|| {
            messages.iter().rev().find(|message| {
                message
                    .get("display_text")
                    .or_else(|| message.get("text"))
                    .and_then(Value::as_str)
                    .is_some_and(|text| !text.trim().is_empty())
            })
        });
    let Some(chosen) = chosen else {
        return Ok(None);
    };
    let chosen_event_id = chosen
        .get("event_id")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_string();
    let message_text = chosen
        .get("display_text")
        .or_else(|| chosen.get("text"))
        .and_then(Value::as_str)
        .unwrap_or("请根据会话上下文生成客服处理建议。")
        .to_string();
    let mut history = messages
        .iter()
        .filter(|message| {
            message.get("event_id").and_then(Value::as_str) != Some(chosen_event_id.as_str())
        })
        .map(history_turn)
        .collect::<Vec<_>>();
    let start = history.len().saturating_sub(20);
    history = history.split_off(start);
    let facts = store
        .get_session_facts(session_id)
        .map_err(|error| error.to_string())?;
    let request = DecisionRequest {
        tenant_id: "default".to_string(),
        shop_id: Some(session.shop_id.clone()),
        product_ids: session.product_ids.clone(),
        conversation_id: Some(session.conversation_id.clone()),
        message: message_text,
        history,
        facts,
        prior_state: session.negotiation.clone(),
    };
    let response = workflow.run(request).map_err(|error| error.to_string())?;
    let push = publish_decision_for_session(
        store,
        hub,
        push_ttl_secs,
        &session,
        &response,
        &session.negotiation,
    )?;
    Ok(Some(push))
}
