//! HTTP API surface: health, knowledge, decisions, ingestion, sessions,
//! overlay delivery and diagnostics.

pub mod decisions;
pub mod http;
pub mod knowledge_routes;
pub mod overlay;

use std::collections::HashMap;
use std::sync::{Arc, PoisonError, RwLock};

use csagent_proto::{
    new_id, now_rfc3339, EventBatchRequest, FocusResolveRequest, PlatformEvent, PROTOCOL_VERSION,
};
use serde_json::{json, Value};

use crate::api::decisions::{execute_prepared, prepare_decision};
use crate::api::overlay::OverlayHub;
use crate::infra::{AuthConfig, SqliteStore};
use crate::knowledge::{KnowledgePack, KnowledgeService};
use crate::workflow::DecisionWorkflow;

pub struct AppState {
    pub workflow: Arc<DecisionWorkflow>,
    pub store: SqliteStore,
    pub pack: Arc<RwLock<Arc<KnowledgePack>>>,
    pub llm_configured: bool,
    pub auth: AuthConfig,
    pub hub: OverlayHub,
    pub knowledge: KnowledgeService,
    pub push_ttl_secs: u64,
    pub scheduler: decisions::DecisionScheduler,
}

impl AppState {
    pub fn new(
        workflow: Arc<DecisionWorkflow>,
        store: SqliteStore,
        pack: Arc<KnowledgePack>,
        llm_configured: bool,
    ) -> Result<Self, String> {
        Self::with_options(
            workflow,
            store,
            pack,
            llm_configured,
            AuthConfig::default(),
            30,
        )
    }

    pub fn with_options(
        workflow: Arc<DecisionWorkflow>,
        store: SqliteStore,
        pack: Arc<KnowledgePack>,
        llm_configured: bool,
        auth: AuthConfig,
        push_ttl_secs: u64,
    ) -> Result<Self, String> {
        let knowledge =
            KnowledgeService::new(store.clone(), &pack).map_err(|error| error.to_string())?;
        let active_pack = Arc::new(knowledge.build_pack().map_err(|error| error.to_string())?);
        workflow.replace_pack(Arc::clone(&active_pack));
        let hub = OverlayHub::default();
        let scheduler = decisions::DecisionScheduler::start(
            Arc::clone(&workflow),
            store.clone(),
            hub.clone(),
            push_ttl_secs,
        );
        Ok(Self {
            workflow,
            store,
            pack: Arc::new(RwLock::new(active_pack)),
            llm_configured,
            auth,
            hub,
            knowledge,
            push_ttl_secs,
            scheduler,
        })
    }

    pub fn pack_snapshot(&self) -> Arc<KnowledgePack> {
        self.pack
            .read()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }

    pub fn reload_pack(&self) -> Result<Arc<KnowledgePack>, String> {
        let pack = Arc::new(
            self.knowledge
                .build_pack()
                .map_err(|error| error.to_string())?,
        );
        self.workflow.replace_pack(Arc::clone(&pack));
        *self.pack.write().unwrap_or_else(PoisonError::into_inner) = Arc::clone(&pack);
        Ok(pack)
    }
}

#[derive(Debug, Clone, Default)]
pub struct RequestContext {
    pub method: String,
    pub path: String,
    pub query: HashMap<String, String>,
    pub headers: HashMap<String, String>,
    pub body: String,
}

impl RequestContext {
    pub fn header(&self, name: &str) -> Option<&str> {
        self.headers
            .get(&name.to_ascii_lowercase())
            .map(String::as_str)
    }

    pub fn query(&self, name: &str) -> Option<&str> {
        self.query.get(name).map(String::as_str)
    }
}

pub fn query_value(ctx: &RequestContext, key: &str) -> Option<String> {
    ctx.query(key).map(str::to_string)
}

fn error_response(status: u16, message: &str) -> (u16, Value) {
    (status, json!({"error": message}))
}

fn constant_time_eq(left: &str, right: &str) -> bool {
    let left = left.as_bytes();
    let right = right.as_bytes();
    if left.len() != right.len() {
        return false;
    }
    let mut diff = 0u8;
    for (a, b) in left.iter().zip(right.iter()) {
        diff |= a ^ b;
    }
    diff == 0
}

fn bearer_token(ctx: &RequestContext) -> Option<&str> {
    let authorization = ctx.header("authorization")?.trim();
    let (scheme, token) = authorization.split_once(' ')?;
    scheme.eq_ignore_ascii_case("bearer").then(|| token.trim())
}

pub fn authorize_overlay(ctx: &RequestContext, state: &AppState) -> Result<(), (u16, String)> {
    let expected = state.auth.overlay_token.trim();
    if expected.is_empty() {
        return Ok(());
    }
    let supplied = ctx
        .header("x-overlay-token")
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .or_else(|| bearer_token(ctx).filter(|value| !value.is_empty()))
        .or_else(|| {
            ctx.query("token")
                .map(str::trim)
                .filter(|value| !value.is_empty())
        })
        .unwrap_or("");
    if constant_time_eq(supplied, expected) {
        Ok(())
    } else {
        Err((401, "overlay token is invalid".to_string()))
    }
}

fn authorize_api(ctx: &RequestContext, state: &AppState) -> Result<(), (u16, String)> {
    let expected = state.auth.api_token.trim();
    if expected.is_empty() {
        return Ok(());
    }
    let supplied = ctx
        .header("x-api-token")
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .or_else(|| bearer_token(ctx).filter(|value| !value.is_empty()))
        .unwrap_or("");
    if constant_time_eq(supplied, expected) {
        Ok(())
    } else {
        Err((401, "api token is invalid".to_string()))
    }
}

fn collector_id_hint(ctx: &RequestContext) -> Option<String> {
    if let Some(header) = ctx
        .header("x-collector-id")
        .map(str::trim)
        .filter(|value| !value.is_empty())
    {
        return Some(header.to_string());
    }
    serde_json::from_str::<Value>(&ctx.body)
        .ok()
        .and_then(|value| {
            value
                .get("collector_id")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|value| !value.is_empty())
                .map(str::to_string)
        })
}

fn supplied_collector_token(ctx: &RequestContext) -> &str {
    ctx.header("x-collector-token").map(str::trim).unwrap_or("")
}

fn find_collector_token_binding<'a>(
    state: &'a AppState,
    supplied: &str,
) -> Option<&'a crate::infra::CollectorTokenBinding> {
    state
        .auth
        .collector_tokens
        .iter()
        .find(|binding| constant_time_eq(supplied, binding.token.trim()))
}

fn is_unspecified_shop(shop: &str) -> bool {
    let shop = shop.trim();
    shop.is_empty() || shop.eq_ignore_ascii_case("unknown-shop")
}

fn collector_auth_configured(state: &AppState) -> bool {
    !state.auth.collector_tokens.is_empty()
        || !state.auth.collector_token.trim().is_empty()
        || !state.auth.collector_shop_id.trim().is_empty()
}

/// Resolve the shop bound to the caller's collector token.
///
/// Multi-tenant tokens (`CS_AGENT_COLLECTOR_TOKENS=token=shop_id`) are
/// authoritative for their bound shop. A wildcard binding (`token=*`) or the
/// legacy single-token configuration leaves shop selection to the payload.
pub fn collector_bound_shop(ctx: &RequestContext, state: &AppState) -> Option<String> {
    let supplied = supplied_collector_token(ctx);
    if !state.auth.collector_tokens.is_empty() {
        return find_collector_token_binding(state, supplied)
            .and_then(|binding| binding.bound_shop().map(str::to_string));
    }
    let expected_token = state.auth.collector_token.trim();
    if expected_token.is_empty() || constant_time_eq(supplied, expected_token) {
        let shop = state.auth.collector_shop_id.trim();
        if !shop.is_empty() {
            return Some(shop.to_string());
        }
    }
    None
}

fn authorize_collector(
    ctx: &RequestContext,
    state: &AppState,
    check_collector_id: bool,
) -> Result<(), (u16, String)> {
    let supplied = supplied_collector_token(ctx);
    let header_shop = ctx
        .header("x-shop-id")
        .map(str::trim)
        .filter(|value| !is_unspecified_shop(value));

    if !state.auth.collector_tokens.is_empty() {
        let Some(binding) = find_collector_token_binding(state, supplied) else {
            return Err((401, "collector token is invalid".to_string()));
        };
        if let Some(expected_shop) = binding.bound_shop() {
            if let Some(header_shop) = header_shop {
                if header_shop != expected_shop {
                    return Err((403, "collector shop is not allowed".to_string()));
                }
            }
        }
    } else {
        let expected_token = state.auth.collector_token.trim();
        if !expected_token.is_empty() && !constant_time_eq(supplied, expected_token) {
            return Err((401, "collector token is invalid".to_string()));
        }
        let expected_shop = state.auth.collector_shop_id.trim();
        if !expected_shop.is_empty() {
            if let Some(header_shop) = header_shop {
                if header_shop != expected_shop {
                    return Err((403, "collector shop is not allowed".to_string()));
                }
            }
        }
    }

    if check_collector_id && !state.auth.collector_ids.is_empty() {
        let collector_id = collector_id_hint(ctx);
        let allowed = collector_id
            .as_deref()
            .is_some_and(|id| state.auth.collector_ids.iter().any(|item| item == id));
        if !allowed {
            return Err((403, "collector id is not allowed".to_string()));
        }
    }
    Ok(())
}

pub fn authorize_request(ctx: &RequestContext, state: &AppState) -> Result<(), (u16, String)> {
    let method = ctx.method.to_ascii_uppercase();
    let path = normalized_path(&ctx.path);
    if method == "OPTIONS" || path == "/health" || path == "/healthz" {
        return Ok(());
    }
    if path == "/v1/overlay/ws" || path.starts_with("/v1/overlay/") {
        return authorize_overlay(ctx, state);
    }
    let is_collector_route = matches!(
        (method.as_str(), path.as_str()),
        ("POST", "/v1/platform/events")
            | ("POST", "/v1/platform/events/batch")
            | ("POST", "/v1/platform/collectors/heartbeat")
            | ("POST", "/v1/agent/focus-history")
    );
    if is_collector_route {
        let check_id = !matches!(path.as_str(), "/v1/agent/focus-history");
        return authorize_collector(ctx, state, check_id);
    }
    if path.starts_with("/v1/") {
        return authorize_api(ctx, state);
    }
    Ok(())
}

fn normalized_path(path: &str) -> String {
    let trimmed = path.trim_end_matches('/');
    if trimmed.is_empty() {
        "/".to_string()
    } else {
        trimmed.to_string()
    }
}

pub fn dispatch_request(ctx: &RequestContext, state: &AppState) -> (u16, Value) {
    if let Err((status, message)) = authorize_request(ctx, state) {
        return error_response(status, &message);
    }
    let method = ctx.method.to_ascii_uppercase();
    let path = normalized_path(&ctx.path);
    match (method.as_str(), path.as_str()) {
        ("GET", "/health") | ("GET", "/healthz") => health(state),
        ("GET", "/v1/knowledge") => knowledge_routes::list_knowledge(ctx, state),
        ("POST", "/v1/knowledge/import") | ("POST", "/v1/knowledge/import/pack") => {
            knowledge_routes::import_knowledge(ctx, state)
        }
        ("POST", "/v1/knowledge/approve-batch") => knowledge_routes::approve_batch(ctx, state),
        ("POST", "/v1/knowledge/proposals") => knowledge_routes::create_proposal(ctx, state),
        ("GET", "/v1/knowledge/proposals") => knowledge_routes::list_proposals(ctx, state),
        ("POST", "/v1/decisions") | ("POST", "/v1/context/decision") => {
            match prepare_decision(ctx, state) {
                Ok(prepared) => match execute_prepared(prepared, state) {
                    Ok(value) => (200, value),
                    Err((status, message)) => error_response(status, &message),
                },
                Err((status, message)) => error_response(status, &message),
            }
        }
        ("POST", "/v1/platform/events/batch") => ingest_batch(ctx, state),
        ("POST", "/v1/platform/events") => ingest_single(ctx, state),
        ("POST", "/v1/platform/collectors/heartbeat") => collector_heartbeat(ctx, state),
        ("GET", "/v1/platform/collectors") => list_collectors(state),
        ("POST", "/v1/agent/focus-history") => upload_focus_history(ctx, state),
        ("GET", "/v1/agent/focus-history") => list_focus_history(ctx, state),
        ("GET", "/v1/overlay/pushes") => list_overlay_pushes(ctx, state),
        ("GET", "/v1/overlay/recent-cache") => recent_overlay_cache(ctx, state),
        ("GET", "/v1/overlay/focus") => overlay_focus(state),
        ("GET", "/v1/debug/overlay-hub") => (200, state.hub.snapshot()),
        ("GET", "/v1/audit") => list_audit(ctx, state),
        ("GET", "/v1/sessions") => list_sessions(ctx, state),
        ("POST", "/v1/sessions/resolve") => resolve_session(ctx, state),
        ("POST", "/v1/sessions/focus/resolve") => resolve_focus(ctx, state),
        _ => dispatch_parameterized(ctx, state, &method, &path),
    }
}

fn dispatch_parameterized(
    ctx: &RequestContext,
    state: &AppState,
    method: &str,
    path: &str,
) -> (u16, Value) {
    if let Some(rest) = path.strip_prefix("/v1/knowledge/") {
        let segments = rest.split('/').collect::<Vec<_>>();
        match (method, segments.as_slice()) {
            ("POST", ["proposals", proposal_id, "approve"]) => {
                return knowledge_routes::approve_proposal(proposal_id, state);
            }
            ("POST", ["proposals", proposal_id, "reject"]) => {
                return knowledge_routes::reject_proposal(proposal_id, ctx, state);
            }
            ("POST", [knowledge_id, "approve"]) => {
                return knowledge_routes::approve_imported(knowledge_id, state);
            }
            ("GET", [knowledge_id, "history"]) => {
                return knowledge_routes::history(knowledge_id, state);
            }
            ("GET", [knowledge_id]) if !knowledge_id.is_empty() => {
                return knowledge_routes::get_knowledge_unit(knowledge_id, state);
            }
            _ => {}
        }
    }
    if let Some(rest) = path.strip_prefix("/v1/decisions/") {
        if method == "GET" && !rest.is_empty() && !rest.contains('/') {
            return match state.store.get_decision_response(rest) {
                Ok(Some(value)) => (200, value),
                Ok(None) => error_response(404, "decision not found"),
                Err(error) => error_response(500, &format!("store error: {error}")),
            };
        }
    }
    if let Some(rest) = path.strip_prefix("/v1/overlay/pushes/") {
        if let Some(push_id) = rest.strip_suffix("/action") {
            if method == "POST" && !push_id.is_empty() && !push_id.contains('/') {
                return overlay_push_action(push_id, ctx, state);
            }
        }
    }
    if let Some(rest) = path.strip_prefix("/v1/sessions/") {
        if let Some(session_id) = rest.strip_suffix("/messages") {
            if method == "GET" && !session_id.is_empty() && !session_id.contains('/') {
                return list_session_messages(session_id, ctx, state);
            }
        }
        if method == "GET" && !rest.is_empty() && !rest.contains('/') {
            return get_session(rest, state);
        }
    }
    error_response(404, "route not found")
}

pub fn dispatch(method: &str, path: &str, body: &str, state: &AppState) -> (u16, Value) {
    let (path_only, query_string) = match path.split_once('?') {
        Some((path, query)) => (path, Some(query)),
        None => (path, None),
    };
    let mut query = HashMap::new();
    if let Some(query_string) = query_string {
        for pair in query_string.split('&').filter(|pair| !pair.is_empty()) {
            let (key, value) = pair.split_once('=').unwrap_or((pair, ""));
            query.insert(key.to_string(), value.to_string());
        }
    }
    let ctx = RequestContext {
        method: method.to_string(),
        path: path_only.to_string(),
        query,
        headers: HashMap::new(),
        body: body.to_string(),
    };
    dispatch_request(&ctx, state)
}

fn health(state: &AppState) -> (u16, Value) {
    let pack = state.pack_snapshot();
    let units = pack.published_units().len();
    let decisions = state.store.decision_count().unwrap_or(0);
    let sessions = state.store.session_count().unwrap_or(0);
    let pushes = state.store.overlay_push_count().unwrap_or(0);
    let collectors = state
        .store
        .list_collectors()
        .map(|items| items.len())
        .unwrap_or(0);
    (
        200,
        json!({
            "status": "ok",
            "service": "cs-agent-server",
            "protocol": PROTOCOL_VERSION,
            "knowledge_units": units,
            "pack_version": pack.pack_version,
            "decisions": decisions,
            "sessions": sessions,
            "overlay_pushes": pushes,
            "collectors": collectors,
            "overlay_connections": state.hub.connection_count(),
            "focused_session_key": state.hub.focused_session_key(),
            "llm_configured": state.llm_configured,
        }),
    )
}

fn ingest_batch(ctx: &RequestContext, state: &AppState) -> (u16, Value) {
    let payload: Value = match serde_json::from_str(&ctx.body) {
        Ok(value) => value,
        Err(error) => return error_response(400, &format!("invalid event batch: {error}")),
    };
    let raw_events = match payload.get("events").and_then(Value::as_array) {
        Some(events) => events,
        None => return error_response(400, "events must be an array"),
    };
    if raw_events.is_empty() {
        return error_response(400, "events must not be empty");
    }
    if raw_events.len() > 500 {
        return error_response(400, "events must contain at most 500 items");
    }
    let batch_id = payload
        .get("batch_id")
        .and_then(Value::as_str)
        .map(str::to_string);
    let bound_shop = collector_bound_shop(ctx, state);
    let mut events = Vec::with_capacity(raw_events.len());
    let mut rejected = Vec::new();
    for raw in raw_events {
        match serde_json::from_value::<PlatformEvent>(raw.clone()) {
            Ok(mut event) => {
                if let Some(shop) = bound_shop.as_deref() {
                    event.payload.shop_id = shop.to_string();
                } else if collector_auth_configured(state)
                    && is_unspecified_shop(&event.payload.shop_id)
                {
                    rejected.push(csagent_proto::RejectedEvent {
                        event_id: event.event_id.clone(),
                        code: "VALIDATION_ERROR".to_string(),
                        message: "shop_id is required for an unbound collector token".to_string(),
                    });
                    continue;
                }
                events.push(event);
            }
            Err(error) => {
                let event_id = raw
                    .get("event_id")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_string();
                rejected.push(csagent_proto::RejectedEvent {
                    event_id,
                    code: "VALIDATION_ERROR".to_string(),
                    message: error.to_string(),
                });
            }
        }
    }
    let request = EventBatchRequest { batch_id, events };
    let result = match state.store.ingest_batch(&request) {
        Ok(result) => result,
        Err(error) => return error_response(500, &format!("ingest error: {error}")),
    };
    let mut latest_by_session: HashMap<String, u64> = HashMap::new();
    for outcome in &result.outcomes {
        if outcome.duplicate || !outcome.should_schedule {
            continue;
        }
        if let Some(session_id) = &outcome.session_id {
            latest_by_session
                .entry(session_id.clone())
                .and_modify(|revision| *revision = (*revision).max(outcome.revision))
                .or_insert(outcome.revision);
        }
    }
    for (session_id, revision) in latest_by_session {
        state.scheduler.submit(&session_id, revision);
    }
    let mut response = result.response;
    response.rejected.extend(rejected);
    match serde_json::to_value(response) {
        Ok(value) => (200, value),
        Err(error) => error_response(500, &format!("serialization error: {error}")),
    }
}

fn ingest_single(ctx: &RequestContext, state: &AppState) -> (u16, Value) {
    let mut event: PlatformEvent = match serde_json::from_str(&ctx.body) {
        Ok(value) => value,
        Err(error) => return error_response(400, &format!("invalid platform event: {error}")),
    };
    if let Some(shop) = collector_bound_shop(ctx, state) {
        event.payload.shop_id = shop;
    } else if collector_auth_configured(state) && is_unspecified_shop(&event.payload.shop_id) {
        return error_response(400, "shop_id is required for an unbound collector token");
    }
    if let Err(error) = event.validate() {
        return error_response(400, &error.to_string());
    }
    let outcome = match state.store.ingest_single(&event) {
        Ok(outcome) => outcome,
        Err(crate::infra::StoreError::Validation(message)) => {
            return error_response(422, &message);
        }
        Err(error) => return error_response(500, &format!("ingest error: {error}")),
    };
    if outcome.should_schedule {
        if let Some(session_id) = &outcome.session_id {
            state.scheduler.submit(session_id, outcome.revision);
        }
    }
    let session_state = outcome
        .session_id
        .as_deref()
        .and_then(|session_id| state.store.get_session(session_id).ok().flatten())
        .map(|session| session.state);
    (
        200,
        json!({
            "accepted": !outcome.duplicate,
            "duplicate": outcome.duplicate,
            "conversation_id": event.payload.conversation_id.clone().unwrap_or_default(),
            "context_revision": outcome.revision,
            "association_status": if outcome.session_id.is_some() { "confirmed" } else { "missing" },
            "event_id": outcome.event_id,
            "session_id": outcome.session_id,
            "session_key": outcome.session_key,
            "session_state": session_state,
        }),
    )
}

fn collector_heartbeat(ctx: &RequestContext, state: &AppState) -> (u16, Value) {
    let mut payload: Value = match serde_json::from_str(&ctx.body) {
        Ok(value @ Value::Object(_)) => value,
        _ => return error_response(400, "heartbeat payload must be a JSON object"),
    };
    if let Some(shop) = collector_bound_shop(ctx, state) {
        if let Some(object) = payload.as_object_mut() {
            object.insert("shop_id".to_string(), Value::String(shop));
        }
    }
    let collector_id = ctx
        .header("x-collector-id")
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(str::to_string)
        .or_else(|| {
            payload
                .get("collector_id")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|value| !value.is_empty())
                .map(str::to_string)
        })
        .unwrap_or_else(|| "unknown".to_string());
    if let Some(object) = payload.as_object_mut() {
        object.insert(
            "collector_id".to_string(),
            Value::String(collector_id.clone()),
        );
        object.insert("received_at".to_string(), Value::String(now_rfc3339()));
    }
    if let Err(error) = state
        .store
        .save_collector_heartbeat(&collector_id, &payload)
    {
        return error_response(500, &format!("store error: {error}"));
    }
    let active = state
        .store
        .list_collectors()
        .map(|items| items.len())
        .unwrap_or(0);
    (
        200,
        json!({
            "accepted": true,
            "collector_id": collector_id,
            "active_collectors": active,
            "server_time": now_rfc3339(),
        }),
    )
}

fn list_collectors(state: &AppState) -> (u16, Value) {
    match state.store.list_collectors() {
        Ok(items) => {
            let total = items.len();
            (200, json!({"items": items, "total": total}))
        }
        Err(error) => error_response(500, &format!("store error: {error}")),
    }
}

fn focus_key_from_entries(entries: &[Value]) -> (Option<String>, bool) {
    const ACTIVE_STATES: [&str; 6] = [
        "active",
        "focused",
        "open",
        "session_switch",
        "focus_gained",
        "focus_refresh",
    ];
    const CLEARED_STATES: [&str; 4] = ["focus_cleared", "closed", "blur", "inactive"];
    for entry in entries.iter().rev() {
        let Some(object) = entry.as_object() else {
            continue;
        };
        let state = object
            .get("state")
            .and_then(Value::as_str)
            .unwrap_or("")
            .trim()
            .to_lowercase();
        let session_key = object
            .get("session_key")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|value| !value.is_empty())
            .map(str::to_string);
        if CLEARED_STATES.contains(&state.as_str()) {
            return (None, true);
        }
        if ACTIVE_STATES.contains(&state.as_str()) {
            if session_key.is_some() {
                return (session_key, true);
            }
            if state == "focus_refresh" {
                return (None, true);
            }
        }
    }
    (None, false)
}

fn upload_focus_history(ctx: &RequestContext, state: &AppState) -> (u16, Value) {
    let payload: Value = match serde_json::from_str(&ctx.body) {
        Ok(value) => value,
        Err(error) => {
            return error_response(400, &format!("invalid focus history payload: {error}"))
        }
    };
    let mut entries = match payload.get("entries").and_then(Value::as_array) {
        Some(entries) if !entries.is_empty() && entries.len() <= 500 => entries.clone(),
        _ => return error_response(400, "entries must contain 1 to 500 focus observations"),
    };
    let agent_id = ctx
        .header("x-collector-id")
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(str::to_string);
    if let Some(agent_id) = &agent_id {
        for entry in &mut entries {
            if let Some(object) = entry.as_object_mut() {
                if object
                    .get("agent_id")
                    .and_then(Value::as_str)
                    .is_none_or(|value| value.trim().is_empty())
                {
                    object.insert("agent_id".to_string(), Value::String(agent_id.clone()));
                }
            }
        }
    }
    let stored = match state.store.add_focus_history_entries(&entries) {
        Ok(stored) => stored,
        Err(crate::infra::StoreError::Validation(message)) => {
            return error_response(400, &message);
        }
        Err(error) => return error_response(500, &format!("store error: {error}")),
    };
    let (focus_key, observed) = focus_key_from_entries(&entries);
    if observed {
        let _ = state.hub.publish_focus(focus_key.clone(), "t7");
    }
    let batch_id = payload
        .get("batch_id")
        .and_then(Value::as_str)
        .filter(|value| !value.is_empty())
        .map(str::to_string)
        .unwrap_or_else(|| new_id("fhbatch"));
    (
        200,
        json!({
            "accepted": stored,
            "batch_id": batch_id,
            "focus_session_key": if observed { focus_key } else { None },
            "server_time": now_rfc3339(),
        }),
    )
}

fn list_focus_history(ctx: &RequestContext, state: &AppState) -> (u16, Value) {
    let limit = ctx
        .query("limit")
        .and_then(|value| value.parse::<usize>().ok())
        .unwrap_or(100);
    match state.store.list_focus_history(limit) {
        Ok(items) => {
            let total = items.len();
            (200, json!({"items": items, "total": total}))
        }
        Err(error) => error_response(500, &format!("store error: {error}")),
    }
}

fn list_overlay_pushes(ctx: &RequestContext, state: &AppState) -> (u16, Value) {
    let session_key = ctx
        .query("session_key")
        .map(str::trim)
        .filter(|value| !value.is_empty());
    let after_sequence = ctx
        .query("after_sequence")
        .and_then(|value| value.parse::<u64>().ok())
        .unwrap_or(0);
    let limit = ctx
        .query("limit")
        .and_then(|value| value.parse::<usize>().ok())
        .unwrap_or(100)
        .clamp(1, 500);
    match state
        .store
        .list_overlay_pushes(session_key, after_sequence, limit)
    {
        Ok(items) => {
            let total = items.len();
            let last_sequence = items
                .iter()
                .filter_map(|item| item.get("sequence").and_then(Value::as_u64))
                .max()
                .unwrap_or(after_sequence);
            (
                200,
                json!({"items": items, "total": total, "last_sequence": last_sequence}),
            )
        }
        Err(error) => error_response(500, &format!("store error: {error}")),
    }
}

fn recent_overlay_cache(ctx: &RequestContext, state: &AppState) -> (u16, Value) {
    let limit = ctx
        .query("limit")
        .and_then(|value| value.parse::<usize>().ok())
        .unwrap_or(100)
        .clamp(1, 500);
    match state.store.list_recent_session_cache(limit) {
        Ok(items) => {
            let total = items.len();
            (
                200,
                json!({"items": items, "total": total, "server_time": now_rfc3339()}),
            )
        }
        Err(error) => error_response(500, &format!("store error: {error}")),
    }
}

fn overlay_focus(state: &AppState) -> (u16, Value) {
    (
        200,
        json!({
            "focused_session_key": state.hub.focused_session_key(),
            "connections": state.hub.snapshot(),
            "server_time": now_rfc3339(),
        }),
    )
}

fn overlay_push_action(push_id: &str, ctx: &RequestContext, state: &AppState) -> (u16, Value) {
    let payload: Value = match serde_json::from_str(&ctx.body) {
        Ok(value) => value,
        Err(error) => return error_response(400, &format!("invalid action payload: {error}")),
    };
    let action = payload
        .get("action")
        .and_then(Value::as_str)
        .unwrap_or("")
        .trim();
    if !matches!(action, "copy" | "edit" | "confirm" | "dismiss" | "report") {
        return error_response(422, "action must be copy, edit, confirm, dismiss or report");
    }
    match state.store.acknowledge_overlay_push(push_id, Some(action)) {
        Ok(true) => {
            let _ = state.store.add_audit(
                "overlay",
                &format!("overlay.{action}"),
                "overlay_push",
                push_id,
                &json!({"transport": "http"}),
            );
            (
                200,
                json!({"push_id": push_id, "action": action, "accepted": true}),
            )
        }
        Ok(false) => error_response(404, "push not found or already acknowledged"),
        Err(error) => error_response(500, &format!("store error: {error}")),
    }
}

fn list_sessions(ctx: &RequestContext, state: &AppState) -> (u16, Value) {
    let limit = ctx
        .query("limit")
        .and_then(|value| value.parse::<usize>().ok())
        .unwrap_or(50);
    let shop_filter = ctx
        .query("shop_id")
        .map(str::trim)
        .filter(|value| !value.is_empty());
    match state.store.list_sessions(limit.saturating_mul(4).min(500)) {
        Ok(sessions) => {
            let items = sessions
                .into_iter()
                .filter(|session| shop_filter.is_none_or(|shop| session.shop_id.as_str() == shop))
                .take(limit)
                .map(|session| serde_json::to_value(session).unwrap_or(Value::Null))
                .collect::<Vec<_>>();
            let total = items.len();
            (200, json!({"items": items, "total": total}))
        }
        Err(error) => error_response(500, &format!("store error: {error}")),
    }
}

fn get_session(session_id: &str, state: &AppState) -> (u16, Value) {
    match state.store.get_session(session_id) {
        Ok(Some(session)) => {
            let facts = state
                .store
                .get_session_facts(session_id)
                .unwrap_or_default();
            let latest_push = state.store.latest_overlay_push(session_id).ok().flatten();
            let mut value = serde_json::to_value(&session).unwrap_or_else(|_| json!({}));
            if let Some(object) = value.as_object_mut() {
                object.insert("facts".to_string(), Value::Array(facts));
                object.insert(
                    "latest_push".to_string(),
                    latest_push.unwrap_or(Value::Null),
                );
            }
            (200, value)
        }
        Ok(None) => error_response(404, "session not found"),
        Err(error) => error_response(500, &format!("store error: {error}")),
    }
}

fn list_session_messages(session_id: &str, ctx: &RequestContext, state: &AppState) -> (u16, Value) {
    match state.store.get_session(session_id) {
        Ok(None) => return error_response(404, "session not found"),
        Err(error) => return error_response(500, &format!("store error: {error}")),
        Ok(Some(_)) => {}
    }
    let limit = ctx
        .query("limit")
        .and_then(|value| value.parse::<usize>().ok())
        .unwrap_or(50);
    match state.store.list_session_messages(session_id, limit) {
        Ok(items) => {
            let total = items.len();
            (200, json!({"items": items, "total": total}))
        }
        Err(error) => error_response(500, &format!("store error: {error}")),
    }
}

fn resolve_session(ctx: &RequestContext, state: &AppState) -> (u16, Value) {
    let payload: Value = match serde_json::from_str(&ctx.body) {
        Ok(value) => value,
        Err(error) => return error_response(400, &format!("invalid resolve request: {error}")),
    };
    let platform = payload
        .get("platform")
        .and_then(Value::as_str)
        .unwrap_or("");
    let shop_id = payload.get("shop_id").and_then(Value::as_str).unwrap_or("");
    let account_id = payload.get("account_id").and_then(Value::as_str);
    let conversation_id = payload.get("conversation_id").and_then(Value::as_str);
    let evidence = payload
        .get("evidence")
        .cloned()
        .unwrap_or_else(|| json!({}));
    match state
        .store
        .resolve_session(platform, shop_id, account_id, conversation_id, &evidence)
    {
        Ok(value) => (200, value),
        Err(crate::infra::StoreError::Validation(message)) => error_response(400, &message),
        Err(error) => error_response(500, &format!("store error: {error}")),
    }
}

fn resolve_focus(ctx: &RequestContext, state: &AppState) -> (u16, Value) {
    let request: FocusResolveRequest = match serde_json::from_str(&ctx.body) {
        Ok(value) => value,
        Err(error) => {
            return error_response(400, &format!("invalid focus resolve request: {error}"))
        }
    };
    match state.store.resolve_focus(&request) {
        Ok(response) => (
            200,
            serde_json::to_value(response).unwrap_or_else(|_| json!({})),
        ),
        Err(error) => error_response(500, &format!("store error: {error}")),
    }
}

fn list_audit(ctx: &RequestContext, state: &AppState) -> (u16, Value) {
    let limit = ctx
        .query("limit")
        .and_then(|value| value.parse::<usize>().ok())
        .unwrap_or(100);
    match state.store.list_audit(limit) {
        Ok(items) => {
            let total = items.len();
            (200, json!({"items": items, "total": total}))
        }
        Err(error) => error_response(500, &format!("store error: {error}")),
    }
}

pub use http::{serve, serve_listener};
