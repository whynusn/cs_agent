use serde_json::{json, Value};

use crate::api::{query_value, AppState, RequestContext};
use crate::knowledge::KnowledgeServiceError;

fn service_error(error: KnowledgeServiceError) -> (u16, Value) {
    let status = error.status_code();
    (status, json!({"error": error.to_string()}))
}

fn reload_pack(state: &AppState) -> Result<(), (u16, Value)> {
    state.reload_pack().map(|_| ()).map_err(|error| {
        (
            500,
            json!({"error": format!("failed to reload knowledge pack: {error}")}),
        )
    })
}

pub fn list_knowledge(ctx: &RequestContext, state: &AppState) -> (u16, Value) {
    let status = query_value(ctx, "status").filter(|value| !value.is_empty());
    let tenant_id = query_value(ctx, "tenant_id").filter(|value| !value.is_empty());
    let shop_id = query_value(ctx, "shop_id").filter(|value| !value.is_empty());
    match state
        .knowledge
        .list_units(status.as_deref(), tenant_id.as_deref())
    {
        Ok(units) => {
            let pack = state.pack_snapshot();
            let items = units
                .into_iter()
                .filter(|unit| {
                    shop_id.as_deref().is_none_or(|shop| {
                        unit.shop_ids.is_empty() || unit.shop_ids.iter().any(|item| item == shop)
                    })
                })
                .map(|unit| serde_json::to_value(unit).unwrap_or(Value::Null))
                .collect::<Vec<_>>();
            (
                200,
                json!({
                    "pack_version": pack.pack_version,
                    "total": items.len(),
                    "items": items,
                }),
            )
        }
        Err(error) => service_error(error),
    }
}

pub fn get_knowledge_unit(path_id: &str, state: &AppState) -> (u16, Value) {
    match state.knowledge.get_unit(path_id) {
        Ok(Some(unit)) => (
            200,
            serde_json::to_value(unit).unwrap_or_else(|_| json!({})),
        ),
        Ok(None) => (404, json!({"error": "knowledge not found"})),
        Err(error) => service_error(error),
    }
}

pub fn import_knowledge(ctx: &RequestContext, state: &AppState) -> (u16, Value) {
    let payload: Value = match serde_json::from_str(&ctx.body) {
        Ok(value) => value,
        Err(error) => {
            return (
                400,
                json!({"error": format!("invalid knowledge payload: {error}")}),
            )
        }
    };
    let auto_publish = query_value(ctx, "auto_publish")
        .map(|value| {
            matches!(
                value.to_ascii_lowercase().as_str(),
                "1" | "true" | "yes" | "on"
            )
        })
        .or_else(|| payload.get("auto_publish").and_then(Value::as_bool))
        .unwrap_or(false);
    match state.knowledge.import_payload(&payload, auto_publish) {
        Ok(mut result) => {
            if result
                .get("published_count")
                .and_then(Value::as_u64)
                .unwrap_or(0)
                > 0
            {
                if let Err(error) = reload_pack(state) {
                    return error;
                }
            }
            if let Some(object) = result.as_object_mut() {
                object.insert(
                    "pack_version".to_string(),
                    Value::String(state.pack_snapshot().pack_version.clone()),
                );
            }
            (200, result)
        }
        Err(error) => service_error(error),
    }
}

pub fn create_proposal(ctx: &RequestContext, state: &AppState) -> (u16, Value) {
    let payload: Value = match serde_json::from_str(&ctx.body) {
        Ok(value) => value,
        Err(error) => {
            return (
                400,
                json!({"error": format!("invalid proposal request: {error}")}),
            )
        }
    };
    match state.knowledge.create_proposal(&payload) {
        Ok(proposal) => (200, proposal),
        Err(error) => service_error(error),
    }
}

pub fn list_proposals(ctx: &RequestContext, state: &AppState) -> (u16, Value) {
    let status = query_value(ctx, "status").filter(|value| !value.is_empty());
    let limit = query_value(ctx, "limit")
        .and_then(|value| value.parse::<usize>().ok())
        .unwrap_or(100);
    match state.knowledge.list_proposals(status.as_deref(), limit) {
        Ok(items) => {
            let total = items.len();
            (200, json!({"items": items, "total": total}))
        }
        Err(error) => service_error(error),
    }
}

pub fn approve_proposal(proposal_id: &str, state: &AppState) -> (u16, Value) {
    match state.knowledge.approve_proposal(proposal_id, "operator") {
        Ok(proposal) => {
            if let Err(error) = reload_pack(state) {
                return error;
            }
            let mut value = proposal;
            if let Some(object) = value.as_object_mut() {
                object.insert(
                    "pack_version".to_string(),
                    Value::String(state.pack_snapshot().pack_version.clone()),
                );
            }
            (200, value)
        }
        Err(error) => service_error(error),
    }
}

pub fn reject_proposal(proposal_id: &str, ctx: &RequestContext, state: &AppState) -> (u16, Value) {
    let reason = query_value(ctx, "reason").unwrap_or_default();
    match state
        .knowledge
        .reject_proposal(proposal_id, &reason, "operator")
    {
        Ok(proposal) => (200, proposal),
        Err(error) => service_error(error),
    }
}

pub fn approve_imported(knowledge_id: &str, state: &AppState) -> (u16, Value) {
    match state.knowledge.approve_imported(knowledge_id, "operator") {
        Ok(_) => {
            if let Err(error) = reload_pack(state) {
                return error;
            }
            match state.knowledge.list_units(Some("published"), None) {
                Ok(units) => {
                    let items = units
                        .into_iter()
                        .map(|unit| serde_json::to_value(unit).unwrap_or(Value::Null))
                        .collect::<Vec<_>>();
                    (
                        200,
                        json!({
                            "pack_version": state.pack_snapshot().pack_version,
                            "total": items.len(),
                            "items": items,
                        }),
                    )
                }
                Err(error) => service_error(error),
            }
        }
        Err(error) => service_error(error),
    }
}

pub fn approve_batch(ctx: &RequestContext, state: &AppState) -> (u16, Value) {
    let payload: Value = match serde_json::from_str(&ctx.body) {
        Ok(value) => value,
        Err(error) => {
            return (
                400,
                json!({"error": format!("invalid approve-batch request: {error}")}),
            )
        }
    };
    let ids = payload
        .get("knowledge_ids")
        .and_then(Value::as_array)
        .map(|items| {
            items
                .iter()
                .filter_map(Value::as_str)
                .map(str::to_string)
                .collect::<Vec<_>>()
        })
        .unwrap_or_default();
    let source_file = payload.get("source_file").and_then(Value::as_str);
    let include_all = payload
        .get("include_all_matching_drafts")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    match state
        .knowledge
        .approve_batch(&ids, source_file, include_all)
    {
        Ok(result) => {
            if result
                .get("approved_count")
                .and_then(Value::as_u64)
                .unwrap_or(0)
                > 0
            {
                if let Err(error) = reload_pack(state) {
                    return error;
                }
            }
            (200, result)
        }
        Err(error) => service_error(error),
    }
}

pub fn history(knowledge_id: &str, state: &AppState) -> (u16, Value) {
    match state.knowledge.history(knowledge_id) {
        Ok(items) => {
            let total = items.len();
            (200, json!({"items": items, "total": total}))
        }
        Err(error) => service_error(error),
    }
}
