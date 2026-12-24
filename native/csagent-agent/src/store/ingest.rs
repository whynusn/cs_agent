//! Canonical event ingestion: per-event validation, dedup and local drafts.

use csagent_proto::{
    new_id, now_plus_seconds, now_rfc3339, CanonicalIdentity, EventBatchRequest,
    EventBatchResponse, OverlayPush, PlatformEvent, RejectedEvent,
};
use rusqlite::{params, OptionalExtension, Transaction};

use super::Store;
use super::StoreError;

impl Store {
    /// Accept a collector batch and return per-event acknowledgement.
    pub fn ingest_batch(
        &self,
        request: &EventBatchRequest,
    ) -> Result<EventBatchResponse, StoreError> {
        let mut accepted = Vec::new();
        let mut duplicates = Vec::new();
        let mut rejected = Vec::new();
        let mut connection = self.connection.lock().expect("sqlite mutex poisoned");
        let transaction = connection.transaction()?;

        for event in &request.events {
            if let Err(error) = event.validate() {
                rejected.push(RejectedEvent {
                    event_id: event.event_id.clone(),
                    code: "VALIDATION_ERROR".to_string(),
                    message: error.to_string(),
                });
                continue;
            }
            let Some(identity) = event.canonical_identity() else {
                rejected.push(RejectedEvent {
                    event_id: event.event_id.clone(),
                    code: "MISSING_IDENTITY".to_string(),
                    message: "account_id and conversation_id are required".to_string(),
                });
                continue;
            };

            match self.ingest_one(&transaction, event, &identity) {
                Ok(IngestOutcome::Accepted(session_id)) => {
                    accepted.push(event.event_id.clone());
                    let _ = session_id;
                }
                Ok(IngestOutcome::Duplicate) => duplicates.push(event.event_id.clone()),
                Err(error) => rejected.push(RejectedEvent {
                    event_id: event.event_id.clone(),
                    code: "PROCESSING_ERROR".to_string(),
                    message: error.to_string(),
                }),
            }
        }

        transaction.commit()?;
        Ok(EventBatchResponse {
            batch_id: request.batch_id.clone().unwrap_or_else(|| new_id("batch")),
            accepted,
            duplicates,
            rejected,
            server_time: now_rfc3339(),
        })
    }

    fn ingest_one(
        &self,
        transaction: &Transaction<'_>,
        event: &PlatformEvent,
        identity: &CanonicalIdentity,
    ) -> Result<IngestOutcome, StoreError> {
        let exists: Option<i64> = transaction
            .query_row(
                "SELECT 1 FROM processed_events WHERE event_id = ?1 OR idempotency_key = ?2",
                params![event.event_id, event.idempotency_key],
                |row| row.get(0),
            )
            .optional()?;
        if exists.is_some() {
            return Ok(IngestOutcome::Duplicate);
        }

        let now = now_rfc3339();
        let session = self.get_session_by_identity_tx(transaction, identity)?;
        let (session_id, old_revision, old_push_sequence, _created_at) = match session {
            Some(value) => value,
            None => {
                let session_id = new_id("sess");
                transaction.execute(
                    "INSERT INTO sessions(session_id, session_key, platform, shop_id, account_id, conversation_id, state, context_revision, latest_push_sequence, created_at, updated_at) \
                     VALUES(?1, ?2, ?3, ?4, ?5, ?6, 'active', 0, 0, ?7, ?7)",
                    params![
                        session_id,
                        identity.session_key(),
                        identity.platform,
                        identity.shop_id,
                        identity.account_id,
                        identity.conversation_id,
                        now
                    ],
                )?;
                (session_id, 0, 0, now.clone())
            }
        };

        let is_fact_event = matches!(
            event.message_type.as_str(),
            "platform.order.updated"
                | "platform.logistics.updated"
                | "platform.customer.updated"
                | "platform.attachment.created"
        );
        let actor = event.payload.actor.as_ref();
        let operator = event.is_operator_message();
        let sender_role = if operator { "agent" } else { "customer" };
        let sender_id = actor.map(|value| value.id.clone()).unwrap_or_default();
        let receiver_id = if operator {
            sender_id.clone()
        } else {
            identity.account_id.clone()
        };
        let message = event.payload.message.as_ref();
        let text = message.map(|value| value.text.clone()).unwrap_or_default();
        let message_type = message
            .map(|value| value.message_type.clone())
            .filter(|value| !value.is_empty())
            .unwrap_or_else(|| "text".to_string());
        let source_message_id = message
            .map(|value| value.source_message_id.clone())
            .unwrap_or_else(|| event.idempotency_key.clone());
        let new_revision = old_revision + 1;

        if !is_fact_event {
            transaction.execute(
                "INSERT INTO messages(event_id, session_id, source_message_id, sender_role, sender_id, receiver_id, direction, message_type, text, occurred_at, sequence) \
                 VALUES(?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11)",
                params![
                    event.event_id,
                    session_id,
                    source_message_id,
                    sender_role,
                    sender_id,
                    receiver_id,
                    if operator { "out" } else { "in" },
                    message_type,
                    text,
                    event.occurred_at,
                    event.sequence
                ],
            )?;
        }
        transaction.execute(
            "INSERT INTO processed_events(event_id, idempotency_key, session_id, accepted_at) VALUES(?1, ?2, ?3, ?4)",
            params![event.event_id, event.idempotency_key, session_id, now],
        )?;
        transaction.execute(
            "UPDATE sessions SET context_revision = ?2, updated_at = ?3 WHERE session_id = ?1",
            params![session_id, new_revision, now],
        )?;

        // A buyer message is the only trigger for a local draft in the native
        // MVP.  Operator replies are ingested but never generate new drafts.
        if !is_fact_event && !operator && !text.trim().is_empty() {
            let push = OverlayPush {
                push_type: "decision".to_string(),
                push_id: new_id("push"),
                session_id: session_id.clone(),
                session_key: identity.session_key(),
                decision_id: Some(new_id("decision")),
                sequence: old_push_sequence.max(new_revision - 1) + 1,
                expires_at: now_plus_seconds(900),
                replace_key: format!("{session_id}:{new_revision}"),
                decision: csagent_proto::Decision {
                    decision: "present".to_string(),
                    reply_draft: Some(local_draft(&text)),
                    recommended_action: "reply_with_review".to_string(),
                    context_revision: new_revision,
                },
            };
            self.insert_push(transaction, &push, now)?;
            transaction.execute(
                "UPDATE sessions SET latest_push_sequence = ?2 WHERE session_id = ?1",
                params![session_id, push.sequence],
            )?;
        }

        Ok(IngestOutcome::Accepted(session_id))
    }

    fn insert_push(
        &self,
        transaction: &Transaction<'_>,
        push: &OverlayPush,
        now: String,
    ) -> Result<(), StoreError> {
        transaction.execute(
            "INSERT INTO overlay_pushes(push_id, session_id, session_key, sequence, expires_at, replace_key, payload_json, created_at, origin) \
             VALUES(?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, 'local')",
            params![
                push.push_id,
                push.session_id,
                push.session_key,
                push.sequence,
                push.expires_at,
                push.replace_key,
                serde_json::to_string(push)?,
                now
            ],
        )?;
        Ok(())
    }

    fn get_session_by_identity_tx(
        &self,
        transaction: &Transaction<'_>,
        identity: &CanonicalIdentity,
    ) -> Result<Option<(String, u64, u64, String)>, StoreError> {
        let value = transaction
            .query_row(
                "SELECT session_id, context_revision, latest_push_sequence, created_at FROM sessions \
                 WHERE platform = ?1 AND shop_id = ?2 AND account_id = ?3 AND conversation_id = ?4",
                params![identity.platform, identity.shop_id, identity.account_id, identity.conversation_id],
                |row| {
                    Ok((
                        row.get::<_, String>(0)?,
                        row.get::<_, i64>(1)? as u64,
                        row.get::<_, i64>(2)? as u64,
                        row.get::<_, String>(3)?,
                    ))
                },
            )
            .optional()?;
        Ok(value)
    }
}

#[derive(Debug, Clone)]
enum IngestOutcome {
    Accepted(String),
    Duplicate,
}

fn local_draft(customer_text: &str) -> String {
    let trimmed = customer_text.trim().to_lowercase();
    let shipping = [
        "发货",
        "物流",
        "快递",
        "配送",
        "到货",
        "shipping",
        "logistics",
        "delivery",
    ];
    let after_sale = [
        "退款", "退货", "换货", "售后", "refund", "return", "exchange",
    ];
    let quoted = quoted_excerpt(customer_text);

    if shipping.iter().any(|keyword| trimmed.contains(keyword)) {
        format!("您好，收到您关于{quoted}的物流问题。我这边马上帮您查询最新物流状态，并尽快给您反馈，请稍等。")
    } else if after_sale.iter().any(|keyword| trimmed.contains(keyword)) {
        format!("您好，收到{quoted}。我这边帮您登记售后处理，并尽快确认处理方案，请稍等。")
    } else {
        format!("您好，收到{quoted}。我这边先核对一下您的订单信息，马上给您准确答复，请稍等。")
    }
}

fn quoted_excerpt(customer_text: &str) -> String {
    let compact = customer_text
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ");
    let preview: String = compact.chars().take(32).collect();
    if compact.chars().count() > 32 {
        format!("“{preview}…”")
    } else {
        format!("“{preview}”")
    }
}
