//! Small bounded SQLite store for the native local backend.

use std::path::Path;
use std::sync::Mutex;

use csagent_proto::{
    CanonicalIdentity, EventBatchRequest, EventBatchResponse, FocusCandidate, FocusResolveRequest,
    FocusResolveResponse, OverlayPush, PlatformEvent, RejectedEvent,
};
use rusqlite::{params, Connection, OptionalExtension, Transaction};
use serde_json::{json, Value};

use crate::time::{now_plus_seconds, now_rfc3339};
use csagent_proto::new_id;

/// Storage-layer failure.
#[derive(Debug, thiserror::Error)]
pub enum StoreError {
    #[error("database error: {0}")]
    Database(#[from] rusqlite::Error),
    #[error("serialization error: {0}")]
    Serialization(#[from] serde_json::Error),
}

/// SQLite-backed canonical session store.
pub struct Store {
    connection: Mutex<Connection>,
}

impl Store {
    /// Open (and migrate) the local database.
    pub fn open(path: &Path) -> Result<Self, StoreError> {
        if let Some(parent) = path.parent() {
            let _ = std::fs::create_dir_all(parent);
        }
        let connection = Connection::open(path)?;
        connection.pragma_update(None, "journal_mode", "WAL")?;
        connection.pragma_update(None, "synchronous", "NORMAL")?;
        connection.pragma_update(None, "busy_timeout", 5_000)?;
        // Keep SQLite's page cache small on customer desktops.
        connection.pragma_update(None, "cache_size", -4_096)?;
        connection.pragma_update(None, "mmap_size", 0)?;
        Self::migrate(&connection)?;
        Ok(Self {
            connection: Mutex::new(connection),
        })
    }

    fn migrate(connection: &Connection) -> Result<(), StoreError> {
        connection.execute_batch(
            r#"
            CREATE TABLE IF NOT EXISTS sessions (
                session_id TEXT PRIMARY KEY,
                session_key TEXT NOT NULL UNIQUE,
                platform TEXT NOT NULL,
                shop_id TEXT NOT NULL,
                account_id TEXT NOT NULL,
                conversation_id TEXT NOT NULL,
                state TEXT NOT NULL DEFAULT 'active',
                context_revision INTEGER NOT NULL DEFAULT 0,
                latest_push_sequence INTEGER NOT NULL DEFAULT 0,
                created_at TEXT NOT NULL,
                updated_at TEXT NOT NULL
            );
            CREATE UNIQUE INDEX IF NOT EXISTS idx_sessions_identity
                ON sessions(platform, shop_id, account_id, conversation_id);
            CREATE INDEX IF NOT EXISTS idx_sessions_updated_at
                ON sessions(updated_at DESC);

            CREATE TABLE IF NOT EXISTS processed_events (
                event_id TEXT PRIMARY KEY,
                idempotency_key TEXT NOT NULL UNIQUE,
                session_id TEXT,
                accepted_at TEXT NOT NULL
            );

            CREATE TABLE IF NOT EXISTS messages (
                event_id TEXT PRIMARY KEY,
                session_id TEXT NOT NULL,
                source_message_id TEXT,
                sender_role TEXT NOT NULL,
                sender_id TEXT,
                receiver_id TEXT,
                direction TEXT NOT NULL,
                message_type TEXT NOT NULL,
                text TEXT NOT NULL,
                occurred_at TEXT NOT NULL,
                sequence INTEGER NOT NULL,
                FOREIGN KEY(session_id) REFERENCES sessions(session_id)
            );
            CREATE INDEX IF NOT EXISTS idx_messages_session_sequence
                ON messages(session_id, sequence DESC);

            CREATE TABLE IF NOT EXISTS overlay_pushes (
                push_id TEXT PRIMARY KEY,
                session_id TEXT NOT NULL,
                session_key TEXT NOT NULL,
                sequence INTEGER NOT NULL,
                expires_at TEXT NOT NULL,
                replace_key TEXT NOT NULL,
                payload_json TEXT NOT NULL,
                created_at TEXT NOT NULL
            );
            CREATE INDEX IF NOT EXISTS idx_overlay_pushes_session_sequence
                ON overlay_pushes(session_key, sequence);
            "#,
        )?;
        Ok(())
    }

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
        if !operator && !text.trim().is_empty() {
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
            "INSERT INTO overlay_pushes(push_id, session_id, session_key, sequence, expires_at, replace_key, payload_json, created_at) \
             VALUES(?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)",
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

    /// List recent canonical sessions.
    pub fn list_sessions(&self, limit: usize) -> Result<Vec<Value>, StoreError> {
        let connection = self.connection.lock().expect("sqlite mutex poisoned");
        let mut statement = connection.prepare(
            "SELECT session_id, session_key, platform, shop_id, account_id, conversation_id, state, context_revision, latest_push_sequence, created_at, updated_at \
             FROM sessions ORDER BY updated_at DESC LIMIT ?1",
        )?;
        let rows = statement.query_map(params![limit as i64], |row| {
            Ok(json!({
                "session_id": row.get::<_, String>(0)?,
                "session_key": row.get::<_, String>(1)?,
                "platform": row.get::<_, String>(2)?,
                "shop_id": row.get::<_, String>(3)?,
                "account_id": row.get::<_, String>(4)?,
                "conversation_id": row.get::<_, String>(5)?,
                "state": row.get::<_, String>(6)?,
                "context_revision": row.get::<_, i64>(7)?,
                "latest_push_sequence": row.get::<_, i64>(8)?,
                "created_at": row.get::<_, String>(9)?,
                "updated_at": row.get::<_, String>(10)?,
            }))
        })?;
        let mut items = Vec::new();
        for row in rows {
            items.push(row?);
        }
        Ok(items)
    }

    /// List messages for one canonical session.
    pub fn list_messages(
        &self,
        session_id: &str,
        limit: usize,
    ) -> Result<Option<Vec<Value>>, StoreError> {
        let connection = self.connection.lock().expect("sqlite mutex poisoned");
        let exists: Option<i64> = connection
            .query_row(
                "SELECT 1 FROM sessions WHERE session_id = ?1",
                params![session_id],
                |row| row.get(0),
            )
            .optional()?;
        if exists.is_none() {
            return Ok(None);
        }
        let mut statement = connection.prepare(
            "SELECT event_id, source_message_id, sender_role, sender_id, receiver_id, direction, message_type, text, occurred_at, sequence \
             FROM messages WHERE session_id = ?1 ORDER BY sequence ASC, occurred_at ASC LIMIT ?2",
        )?;
        let rows = statement.query_map(params![session_id, limit as i64], |row| {
            Ok(json!({
                "event_id": row.get::<_, String>(0)?,
                "source_message_id": row.get::<_, Option<String>>(1)?,
                "sender_role": row.get::<_, String>(2)?,
                "sender_id": row.get::<_, Option<String>>(3)?,
                "receiver_id": row.get::<_, Option<String>>(4)?,
                "direction": row.get::<_, String>(5)?,
                "message_type": row.get::<_, String>(6)?,
                "text": row.get::<_, String>(7)?,
                "occurred_at": row.get::<_, String>(8)?,
                "sequence": row.get::<_, i64>(9)?,
            }))
        })?;
        let mut items = Vec::new();
        for row in rows {
            items.push(row?);
        }
        Ok(Some(items))
    }

    /// Return the most recent buyer-visible text stored in the canonical log.
    #[cfg(test)]
    pub fn latest_customer_message(&self) -> Result<Option<String>, StoreError> {
        let connection = self.connection.lock().expect("sqlite mutex poisoned");
        let mut statement = connection.prepare(
            "SELECT text FROM messages WHERE sender_role = 'customer'              ORDER BY sequence DESC LIMIT 1",
        )?;
        let mut rows = statement.query([])?;
        if let Some(row) = rows.next()? {
            let text = row.get::<_, String>(0)?;
            Ok(Some(text).filter(|value| !value.trim().is_empty()))
        } else {
            Ok(None)
        }
    }

    /// Return the newest push belonging to one focused session.
    pub fn latest_push_for_session(&self, session_key: &str) -> Result<Option<Value>, StoreError> {
        let connection = self.connection.lock().expect("sqlite mutex poisoned");
        let mut statement = connection.prepare(
            "SELECT payload_json FROM overlay_pushes \
             WHERE session_key = ?1 ORDER BY sequence DESC LIMIT 1",
        )?;
        let mut rows = statement.query(params![session_key])?;
        if let Some(row) = rows.next()? {
            Ok(Some(serde_json::from_str(&row.get::<_, String>(0)?)?))
        } else {
            Ok(None)
        }
    }

    /// Return the latest buyer text belonging to one focused session.
    pub fn latest_customer_message_for_session(
        &self,
        session_key: &str,
    ) -> Result<Option<String>, StoreError> {
        let connection = self.connection.lock().expect("sqlite mutex poisoned");
        let mut statement = connection.prepare(
            "SELECT m.text FROM messages m \
             JOIN sessions s ON s.session_id = m.session_id \
             WHERE s.session_key = ?1 AND m.sender_role = 'customer' \
             ORDER BY m.sequence DESC LIMIT 1",
        )?;
        let mut rows = statement.query(params![session_key])?;
        if let Some(row) = rows.next()? {
            let text = row.get::<_, String>(0)?;
            Ok(Some(text).filter(|value| !value.trim().is_empty()))
        } else {
            Ok(None)
        }
    }

    /// Return overlay pushes after a sequence, newest last.
    pub fn list_pushes(
        &self,
        session_key: Option<&str>,
        after_sequence: u64,
        limit: usize,
    ) -> Result<(Vec<Value>, u64), StoreError> {
        let connection = self.connection.lock().expect("sqlite mutex poisoned");
        let mut statement = connection.prepare(
            "SELECT payload_json, sequence FROM overlay_pushes \
             WHERE (?1 IS NULL OR session_key = ?1) AND sequence > ?2 \
             ORDER BY sequence ASC LIMIT ?3",
        )?;
        let rows = statement.query_map(
            params![session_key, after_sequence as i64, limit as i64],
            |row| Ok((row.get::<_, String>(0)?, row.get::<_, i64>(1)? as u64)),
        )?;
        let mut items = Vec::new();
        let mut last_sequence = after_sequence;
        for row in rows {
            let (payload, sequence) = row?;
            items.push(serde_json::from_str::<Value>(&payload)?);
            last_sequence = sequence;
        }
        Ok((items, last_sequence))
    }

    /// Resolve a UIA focus observation against existing sessions only.
    pub fn resolve_focus(
        &self,
        request: &FocusResolveRequest,
    ) -> Result<FocusResolveResponse, StoreError> {
        let connection = self.connection.lock().expect("sqlite mutex poisoned");
        let mut candidates: Vec<FocusCandidate> = Vec::new();

        if let (Some(conversation_id), Some(account_id)) = (
            request.conversation_id.as_deref(),
            request.account_id.as_deref(),
        ) {
            if let Some(candidate) = find_candidate(
                &connection,
                "platform = ?1 AND shop_id = ?2 AND conversation_id = ?3 AND account_id = ?4",
                params![
                    request.platform,
                    request.shop_id,
                    conversation_id,
                    account_id
                ],
                &["explicit_identity", "match_only"],
                0.99,
            )? {
                return Ok(FocusResolveResponse {
                    matched: true,
                    session_id: Some(candidate.session_id.clone()),
                    session_key: Some(candidate.session_key.clone()),
                    latest_push_sequence: candidate.latest_push_sequence,
                    confidence: candidate.confidence,
                    match_reason: candidate.match_reason.clone(),
                    candidates: vec![candidate],
                });
            }
        }

        if let Some(conversation_id) = request.conversation_id.as_deref() {
            add_candidates(
                &mut candidates,
                find_candidate(
                    &connection,
                    "platform = ?1 AND shop_id = ?2 AND conversation_id = ?3",
                    params![request.platform, request.shop_id, conversation_id],
                    &["conversation_id"],
                    0.95,
                )?,
            );
        }
        if let Some(buyer_id) = request.buyer_id.as_deref() {
            let mut statement = connection.prepare(
                "SELECT DISTINCT s.session_id, s.session_key, s.account_id, s.conversation_id, s.state, s.latest_push_sequence \
                 FROM sessions s JOIN messages m ON m.session_id = s.session_id \
                 WHERE s.platform = ?1 AND s.shop_id = ?2 AND m.sender_id = ?3 LIMIT 20",
            )?;
            let rows = statement.query_map(
                params![request.platform, request.shop_id, buyer_id],
                map_candidate_row,
            )?;
            for row in rows {
                let mut candidate: FocusCandidate = row?;
                candidate.confidence = 0.85;
                candidate.match_reason = vec!["buyer_actor_id".to_string()];
                candidates.push(candidate);
            }
        }

        let matched = candidates.len() == 1;
        Ok(FocusResolveResponse {
            matched,
            session_id: matched.then(|| candidates[0].session_id.clone()),
            session_key: matched.then(|| candidates[0].session_key.clone()),
            latest_push_sequence: if matched {
                candidates[0].latest_push_sequence
            } else {
                0
            },
            confidence: if matched {
                candidates[0].confidence
            } else {
                0.0
            },
            match_reason: if matched {
                candidates[0].match_reason.clone()
            } else {
                Default::default()
            },
            candidates: candidates.into_iter().take(20).collect(),
        })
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

fn add_candidates(candidates: &mut Vec<FocusCandidate>, candidate: Option<FocusCandidate>) {
    if let Some(candidate) = candidate {
        if !candidates
            .iter()
            .any(|existing| existing.session_id == candidate.session_id)
        {
            candidates.push(candidate);
        }
    }
}

fn find_candidate(
    connection: &Connection,
    where_clause: &str,
    params: impl rusqlite::Params,
    reasons: &[&str],
    confidence: f32,
) -> Result<Option<FocusCandidate>, StoreError> {
    let sql = format!(
        "SELECT session_id, session_key, account_id, conversation_id, state, latest_push_sequence FROM sessions WHERE {where_clause} LIMIT 1"
    );
    let mut statement = connection.prepare(&sql)?;
    let mut rows = statement.query_map(params, map_candidate_row)?;
    match rows.next() {
        Some(row) => {
            let mut candidate: FocusCandidate = row?;
            candidate.confidence = confidence;
            candidate.match_reason = reasons.iter().map(|value| value.to_string()).collect();
            Ok(Some(candidate))
        }
        None => Ok(None),
    }
}

fn map_candidate_row(row: &rusqlite::Row<'_>) -> rusqlite::Result<FocusCandidate> {
    Ok(FocusCandidate {
        session_id: row.get(0)?,
        session_key: row.get(1)?,
        account_id: row.get(2)?,
        conversation_id: row.get(3)?,
        state: row.get(4)?,
        latest_push_sequence: row.get::<_, i64>(5)? as u64,
        confidence: 0.0,
        match_reason: Vec::new(),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use csagent_proto::{Actor, MessageContent, PlatformEventPayload, PROTOCOL_VERSION};

    fn event(event_id: &str, actor_type: &str, text: &str) -> PlatformEvent {
        PlatformEvent {
            schema_version: PROTOCOL_VERSION.to_string(),
            event_id: event_id.to_string(),
            message_type: "platform.message.created".to_string(),
            producer: "collector".to_string(),
            producer_instance: "test".to_string(),
            trace_id: None,
            causation_id: None,
            occurred_at: "2026-11-15T08:00:00Z".to_string(),
            sent_at: "2026-11-15T08:00:00Z".to_string(),
            sequence: 1,
            idempotency_key: event_id.to_string(),
            payload: PlatformEventPayload {
                platform: "taobao".to_string(),
                shop_id: "shop".to_string(),
                account_id: Some("operator".to_string()),
                conversation_id: Some("conversation".to_string()),
                actor: Some(Actor {
                    actor_type: actor_type.to_string(),
                    id: if actor_type == "agent" {
                        "operator".to_string()
                    } else {
                        "buyer".to_string()
                    },
                }),
                message: Some(MessageContent {
                    source_message_id: event_id.to_string(),
                    message_type: "text".to_string(),
                    text: text.to_string(),
                    attachments: None,
                }),
                source: None,
            },
        }
    }

    fn open_store() -> Store {
        let path = std::env::temp_dir().join(format!(
            "csagent-store-test-{}",
            uuid::Uuid::new_v4().simple()
        ));
        Store::open(&path).expect("open store")
    }

    #[test]
    fn ingests_session_messages_and_generates_one_buyer_push() {
        let store = open_store();
        let batch = EventBatchRequest {
            batch_id: Some("batch-1".to_string()),
            events: vec![
                event("evt-buyer", "customer", "付款失败了"),
                event("evt-agent", "agent", "正在帮您处理"),
            ],
        };

        let response = store.ingest_batch(&batch).expect("ingest");
        assert_eq!(response.accepted, vec!["evt-buyer", "evt-agent"]);
        assert!(response.duplicates.is_empty());

        let sessions = store.list_sessions(10).expect("sessions");
        assert_eq!(sessions.len(), 1);
        assert_eq!(sessions[0]["context_revision"], 2);
        assert_eq!(sessions[0]["latest_push_sequence"], 1);

        let (pushes, last_sequence) = store.list_pushes(None, 0, 10).expect("pushes");
        assert_eq!(pushes.len(), 1);
        assert_eq!(last_sequence, 1);
        assert_eq!(
            pushes[0]["decision"]["reply_draft"],
            "您好，收到“付款失败了”。我这边先核对一下您的订单信息，马上给您准确答复，请稍等。"
        );
    }

    #[test]
    fn long_customer_text_generates_a_compact_reply() {
        let store = open_store();
        let text = "这个问题非常长".repeat(40);
        let batch = EventBatchRequest {
            batch_id: Some("batch-long".to_string()),
            events: vec![event("evt-long", "customer", &text)],
        };

        store.ingest_batch(&batch).expect("ingest long text");
        let (pushes, _) = store.list_pushes(None, 0, 10).expect("pushes");

        assert_eq!(pushes.len(), 1);
        assert!(
            pushes[0]["decision"]["reply_draft"]
                .as_str()
                .expect("draft")
                .chars()
                .count()
                < 100
        );
    }

    #[test]
    fn returns_latest_customer_message_for_overlay_restart() {
        let store = open_store();
        let batch = EventBatchRequest {
            batch_id: Some("batch-message".to_string()),
            events: vec![
                event("evt-agent", "agent", "正在处理"),
                event("evt-customer", "customer", "付款失败了"),
            ],
        };

        store.ingest_batch(&batch).expect("ingest");

        assert_eq!(
            store.latest_customer_message().expect("latest"),
            Some("付款失败了".to_string())
        );
    }

    #[test]
    fn duplicate_event_is_acknowledged_but_not_stored_twice() {
        let store = open_store();
        let first = EventBatchRequest {
            batch_id: Some("batch-1".to_string()),
            events: vec![event("evt-1", "customer", "hello")],
        };
        let duplicate = EventBatchRequest {
            batch_id: Some("batch-2".to_string()),
            events: vec![event("evt-1", "customer", "hello")],
        };

        let first_response = store.ingest_batch(&first).expect("first");
        let second_response = store.ingest_batch(&duplicate).expect("duplicate");

        assert_eq!(first_response.accepted, vec!["evt-1"]);
        assert_eq!(second_response.duplicates, vec!["evt-1"]);
    }

    #[test]
    fn focus_resolution_matches_without_creating_session() {
        let store = open_store();
        let batch = EventBatchRequest {
            batch_id: Some("batch-1".to_string()),
            events: vec![event("evt-1", "customer", "hello")],
        };
        store.ingest_batch(&batch).expect("ingest");

        let request = FocusResolveRequest {
            platform: "taobao".to_string(),
            shop_id: "shop".to_string(),
            conversation_id: Some("conversation".to_string()),
            account_id: Some("operator".to_string()),
            buyer_id: None,
            hint_text: None,
            recent_texts: Vec::new(),
        };
        let response = store.resolve_focus(&request).expect("resolve");

        assert!(response.matched);
        assert_eq!(
            response.session_key,
            Some("v1/taobao/c2hvcA/b3BlcmF0b3I/Y29udmVyc2F0aW9u".to_string())
        );
    }
}
