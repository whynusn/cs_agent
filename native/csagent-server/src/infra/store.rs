use std::collections::HashMap;
use std::num::NonZeroU32;
use std::path::Path;
use std::sync::{Arc, Mutex, PoisonError};
use std::time::{SystemTime, UNIX_EPOCH};

use base64::Engine as _;
use ring::pbkdf2;
use ring::rand::{SecureRandom, SystemRandom};

use csagent_proto::{
    is_platform_notice, is_platform_service_conversation, is_platform_service_text, new_id,
    normalize_message_text, now_rfc3339, CanonicalIdentity, EventBatchRequest, EventBatchResponse,
    FocusCandidate, FocusResolveRequest, FocusResolveResponse, PlatformEvent, RejectedEvent,
};
use rusqlite::{params, Connection, OptionalExtension};
use serde::Serialize;
use serde_json::{json, Map, Value};
use thiserror::Error;

use crate::knowledge::KnowledgeUnit;
use crate::rules::PriorState;

#[derive(Debug, Error)]
pub enum StoreError {
    #[error("sqlite error: {0}")]
    Sqlite(#[from] rusqlite::Error),
    #[error("json error: {0}")]
    Json(#[from] serde_json::Error),
    #[error("io error: {0}")]
    Io(#[from] std::io::Error),
    #[error("validation error: {0}")]
    Validation(String),
    #[error("not found: {0}")]
    NotFound(String),
    #[error("conflict: {0}")]
    Conflict(String),
}

#[derive(Clone)]
pub struct SqliteStore {
    conn: Arc<Mutex<Connection>>,
}

#[derive(Debug, Clone, Serialize)]
pub struct SessionRecord {
    pub session_id: String,
    pub session_key: String,
    pub platform: String,
    pub shop_id: String,
    pub account_id: String,
    pub conversation_id: String,
    pub state: String,
    pub revision: u64,
    pub latest_push_sequence: u64,
    pub buyer_id: Option<String>,
    pub product_ids: Vec<String>,
    pub negotiation: PriorState,
    pub created_at: String,
    pub updated_at: String,
}

#[derive(Debug, Clone)]
pub struct IngestOutcome {
    pub event_id: String,
    pub duplicate: bool,
    pub session_id: Option<String>,
    pub session_key: Option<String>,
    pub revision: u64,
    pub should_schedule: bool,
    pub message_type: String,
    pub customer_text: Option<String>,
}

pub struct BatchIngestResult {
    pub response: EventBatchResponse,
    pub outcomes: Vec<IngestOutcome>,
}

fn now_unix_secs() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_secs() as i64)
        .unwrap_or(0)
}

fn parse_json_column(raw: &str, fallback: Value) -> Value {
    serde_json::from_str(raw).unwrap_or(fallback)
}

fn normalize_limit(limit: usize) -> i64 {
    limit.clamp(1, 500) as i64
}

fn repair_legacy_messages(conn: &mut Connection) -> Result<(), StoreError> {
    let version: i64 = conn.query_row("PRAGMA user_version", [], |row| row.get(0))?;
    if version < 1 {
        repair_v1_legacy_messages(conn)?;
        conn.execute_batch("PRAGMA user_version = 1;")?;
    }
    if version < 2 {
        repair_platform_service_messages(conn)?;
        conn.execute_batch("PRAGMA user_version = 2;")?;
    }
    Ok(())
}

fn repair_v1_legacy_messages(conn: &mut Connection) -> Result<(), StoreError> {
    let rows: Vec<(String, String, String, String, String, String, String)> = {
        let mut statement = conn.prepare(
            "SELECT event_id, session_id, COALESCE(actor_type, ''), COALESCE(actor_id, ''), \
                    COALESCE(message_type, ''), COALESCE(text, ''), COALESCE(payload_json, '{}') \
             FROM session_messages",
        )?;
        let mapped = statement.query_map([], |row| {
            Ok((
                row.get(0)?,
                row.get(1)?,
                row.get(2)?,
                row.get(3)?,
                row.get(4)?,
                row.get(5)?,
                row.get(6)?,
            ))
        })?;
        let mut collected = Vec::new();
        for row in mapped {
            collected.push(row?);
        }
        collected
    };
    let mut aliases: Vec<String> = Vec::new();
    for (_, _, _, _, _, _, payload_json) in &rows {
        if let Ok(payload) = serde_json::from_str::<Value>(payload_json) {
            if let Some(alias) = operator_alias_from_payload(&payload) {
                if !aliases
                    .iter()
                    .any(|existing| existing.eq_ignore_ascii_case(&alias))
                {
                    aliases.push(alias);
                }
            }
        }
    }
    let sessions: Vec<(String, String)> = {
        let mut statement =
            conn.prepare("SELECT session_id, COALESCE(buyer_id, '') FROM sessions")?;
        let mapped = statement.query_map([], |row| Ok((row.get(0)?, row.get(1)?)))?;
        let mut collected = Vec::new();
        for row in mapped {
            collected.push(row?);
        }
        collected
    };
    let tx = conn.transaction()?;
    let mut customer_counts: HashMap<String, HashMap<String, usize>> = HashMap::new();
    for (event_id, session_id, actor_type, actor_id, message_type, text, _) in &rows {
        let display_text = normalize_message_text(text);
        let mut effective_actor = actor_type.clone();
        if effective_actor.eq_ignore_ascii_case("customer")
            && aliases
                .iter()
                .any(|alias| alias.eq_ignore_ascii_case(actor_id.trim()))
        {
            effective_actor = "agent".to_string();
            tx.execute(
                "UPDATE session_messages SET actor_type='agent' WHERE event_id=?1",
                params![event_id],
            )?;
        }
        let mut effective_type = message_type.clone();
        if (effective_type.eq_ignore_ascii_case("read") && !display_text.trim().is_empty())
            || (effective_type.eq_ignore_ascii_case("text") && is_platform_notice(&display_text))
        {
            effective_type = "internal".to_string();
            tx.execute(
                "UPDATE session_messages SET message_type='internal' WHERE event_id=?1",
                params![event_id],
            )?;
        }
        if effective_actor.eq_ignore_ascii_case("customer")
            && !actor_id.trim().is_empty()
            && !aliases
                .iter()
                .any(|alias| alias.eq_ignore_ascii_case(actor_id.trim()))
            && matches!(effective_type.as_str(), "text" | "image" | "file")
            && !display_text.trim().is_empty()
        {
            *customer_counts
                .entry(session_id.clone())
                .or_default()
                .entry(actor_id.clone())
                .or_default() += 1;
        }
    }
    for (session_id, buyer_id) in sessions {
        if !aliases
            .iter()
            .any(|alias| alias.eq_ignore_ascii_case(buyer_id.trim()))
        {
            continue;
        }
        let Some(customers) = customer_counts.get(&session_id) else {
            continue;
        };
        let Some((best, _)) = customers.iter().max_by_key(|(_, count)| **count) else {
            continue;
        };
        tx.execute(
            "UPDATE sessions SET buyer_id=?2 WHERE session_id=?1",
            params![session_id, best],
        )?;
    }
    tx.commit()?;
    Ok(())
}

fn repair_platform_service_messages(conn: &mut Connection) -> Result<(), StoreError> {
    let rows: Vec<(String, String, String)> = {
        let mut statement = conn.prepare(
            "SELECT m.event_id, COALESCE(m.text, ''), COALESCE(s.conversation_id, '') \
             FROM session_messages m JOIN sessions s ON s.session_id = m.session_id \
             WHERE LOWER(COALESCE(m.actor_type, '')) = 'customer'",
        )?;
        let mapped = statement.query_map([], |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)))?;
        let mut collected = Vec::new();
        for row in mapped {
            collected.push(row?);
        }
        collected
    };
    let tx = conn.transaction()?;
    for (event_id, text, conversation_id) in rows {
        if is_platform_service_conversation(&conversation_id) || is_platform_service_text(&text) {
            tx.execute(
                "UPDATE session_messages SET actor_type='platform' WHERE event_id=?1",
                params![event_id],
            )?;
        }
    }
    tx.commit()?;
    Ok(())
}

impl SqliteStore {
    pub fn open(path: &Path) -> Result<Self, StoreError> {
        if let Some(parent) = path.parent() {
            if !parent.as_os_str().is_empty() {
                std::fs::create_dir_all(parent)?;
            }
        }
        let conn = Connection::open(path)?;
        Self::from_connection(conn)
    }

    pub fn open_in_memory() -> Result<Self, StoreError> {
        let conn = Connection::open_in_memory()?;
        Self::from_connection(conn)
    }

    fn from_connection(mut conn: Connection) -> Result<Self, StoreError> {
        conn.busy_timeout(std::time::Duration::from_secs(5))?;
        conn.execute_batch(
            "PRAGMA synchronous=NORMAL;
             CREATE TABLE IF NOT EXISTS decisions (
                 decision_id TEXT PRIMARY KEY,
                 created_at INTEGER NOT NULL,
                 conversation_id TEXT,
                 shop_id TEXT,
                 action TEXT NOT NULL,
                 request_json TEXT NOT NULL,
                 response_json TEXT NOT NULL
             );
             CREATE INDEX IF NOT EXISTS idx_decisions_created_at ON decisions(created_at);
             CREATE TABLE IF NOT EXISTS decision_sessions (
                 decision_id TEXT PRIMARY KEY,
                 session_id TEXT,
                 session_key TEXT,
                 context_revision INTEGER NOT NULL DEFAULT 0,
                 push_id TEXT,
                 created_at INTEGER NOT NULL
             );
             CREATE TABLE IF NOT EXISTS sessions (
                 session_id TEXT PRIMARY KEY,
                 session_key TEXT NOT NULL UNIQUE,
                 platform TEXT NOT NULL,
                 shop_id TEXT NOT NULL,
                 account_id TEXT NOT NULL,
                 conversation_id TEXT NOT NULL,
                 state TEXT NOT NULL DEFAULT 'active',
                 revision INTEGER NOT NULL DEFAULT 0,
                 latest_push_sequence INTEGER NOT NULL DEFAULT 0,
                 buyer_id TEXT,
                 product_ids_json TEXT NOT NULL DEFAULT '[]',
                 negotiation_json TEXT NOT NULL DEFAULT '{}',
                 created_at TEXT NOT NULL,
                 updated_at TEXT NOT NULL
             );
             CREATE INDEX IF NOT EXISTS idx_sessions_identity
                 ON sessions(platform, shop_id, account_id, conversation_id);
             CREATE INDEX IF NOT EXISTS idx_sessions_conversation
                 ON sessions(platform, shop_id, conversation_id);
             CREATE TABLE IF NOT EXISTS session_messages (
                 event_id TEXT PRIMARY KEY,
                 session_id TEXT NOT NULL,
                 source_message_id TEXT,
                 occurred_at TEXT NOT NULL,
                 actor_type TEXT,
                 actor_id TEXT,
                 message_type TEXT,
                 text TEXT,
                 attachments_json TEXT NOT NULL DEFAULT '[]',
                 payload_json TEXT NOT NULL DEFAULT '{}',
                 trace_id TEXT,
                 created_at TEXT NOT NULL
             );
             CREATE INDEX IF NOT EXISTS idx_session_messages_session
                 ON session_messages(session_id, occurred_at);
             CREATE TABLE IF NOT EXISTS session_facts (
                 session_id TEXT NOT NULL,
                 kind TEXT NOT NULL,
                 order_id TEXT NOT NULL DEFAULT '',
                 payload_json TEXT NOT NULL,
                 updated_at TEXT NOT NULL,
                 PRIMARY KEY(session_id, kind, order_id)
             );
             CREATE TABLE IF NOT EXISTS platform_events (
                 event_id TEXT PRIMARY KEY,
                 idempotency_key TEXT NOT NULL UNIQUE,
                 message_type TEXT NOT NULL,
                 producer TEXT,
                 producer_instance TEXT,
                 occurred_at TEXT NOT NULL,
                 sequence INTEGER,
                 session_id TEXT,
                 session_key TEXT,
                 payload_json TEXT NOT NULL,
                 status TEXT NOT NULL DEFAULT 'accepted',
                 received_at TEXT NOT NULL
             );
             CREATE INDEX IF NOT EXISTS idx_platform_events_session
                 ON platform_events(session_id, occurred_at);
             CREATE TABLE IF NOT EXISTS overlay_pushes (
                 cursor INTEGER PRIMARY KEY,
                 push_id TEXT NOT NULL UNIQUE,
                 session_id TEXT NOT NULL,
                 session_key TEXT NOT NULL,
                 decision_id TEXT,
                 sequence INTEGER NOT NULL,
                 payload_json TEXT NOT NULL,
                 expires_at TEXT,
                 created_at TEXT NOT NULL,
                 acknowledged_at TEXT,
                 acknowledged_action TEXT
             );
             CREATE INDEX IF NOT EXISTS idx_overlay_pushes_session
                 ON overlay_pushes(session_key, sequence);
             CREATE TABLE IF NOT EXISTS session_push_counters (
                 session_id TEXT PRIMARY KEY,
                 value INTEGER NOT NULL
             );
             CREATE TABLE IF NOT EXISTS overlay_actions (
                 action_id TEXT PRIMARY KEY,
                 push_id TEXT NOT NULL,
                 action TEXT NOT NULL,
                 payload_json TEXT NOT NULL DEFAULT '{}',
                 created_at TEXT NOT NULL
             );
             CREATE TABLE IF NOT EXISTS audit_logs (
                 audit_id TEXT PRIMARY KEY,
                 actor TEXT NOT NULL,
                 action TEXT NOT NULL,
                 object_type TEXT NOT NULL,
                 object_id TEXT NOT NULL,
                 details_json TEXT NOT NULL DEFAULT '{}',
                 created_at TEXT NOT NULL
             );
             CREATE TABLE IF NOT EXISTS collectors (
                 collector_id TEXT PRIMARY KEY,
                 shop_id TEXT,
                 last_seen_at TEXT,
                 payload_json TEXT NOT NULL
             );
             CREATE TABLE IF NOT EXISTS focus_history (
                 entry_id TEXT PRIMARY KEY,
                 agent_id TEXT,
                 session_key TEXT,
                 state TEXT NOT NULL,
                 detail TEXT,
                 occurred_at TEXT NOT NULL,
                 created_at TEXT NOT NULL
             );
             CREATE INDEX IF NOT EXISTS idx_focus_history_occurred
                 ON focus_history(occurred_at);
             CREATE TABLE IF NOT EXISTS knowledge_units (
                 knowledge_id TEXT PRIMARY KEY,
                 tenant_id TEXT NOT NULL,
                 kind TEXT NOT NULL,
                 title TEXT NOT NULL,
                 status TEXT NOT NULL,
                 version INTEGER NOT NULL,
                 source_key TEXT,
                 updated_at TEXT NOT NULL,
                 payload_json TEXT NOT NULL
             );
             CREATE INDEX IF NOT EXISTS idx_knowledge_units_status
                 ON knowledge_units(status, tenant_id);
             CREATE TABLE IF NOT EXISTS knowledge_history (
                 knowledge_id TEXT NOT NULL,
                 version INTEGER NOT NULL,
                 tenant_id TEXT NOT NULL,
                 status TEXT NOT NULL,
                 payload_json TEXT NOT NULL,
                 recorded_at TEXT NOT NULL,
                 PRIMARY KEY (knowledge_id, version)
             );
             CREATE TABLE IF NOT EXISTS knowledge_proposals (
                 proposal_id TEXT PRIMARY KEY,
                 tenant_id TEXT NOT NULL,
                 operation TEXT NOT NULL,
                 status TEXT NOT NULL,
                 base_knowledge_id TEXT,
                 proposed_payload_json TEXT NOT NULL,
                 reason TEXT,
                 evidence_event_ids_json TEXT NOT NULL DEFAULT '[]',
                 expected_version INTEGER,
                 created_at TEXT NOT NULL,
                 decided_at TEXT,
                 decided_by TEXT,
                 applied_knowledge_id TEXT
             );
             CREATE TABLE IF NOT EXISTS knowledge_meta (
                 key TEXT PRIMARY KEY,
                 value TEXT NOT NULL
             );
             CREATE TABLE IF NOT EXISTS admin_users (
                 username TEXT PRIMARY KEY,
                 password_hash TEXT NOT NULL,
                 updated_at TEXT NOT NULL
             );",
        )?;
        let has_admin: bool = conn.query_row(
            "SELECT EXISTS(SELECT 1 FROM admin_users WHERE username = 'admin')",
            [],
            |row| row.get(0),
        )?;
        if !has_admin {
            let password_hash = hash_password("admin123")?;
            conn.execute(
                "INSERT INTO admin_users(username, password_hash, updated_at) VALUES ('admin', ?1, ?2)",
                params![password_hash, now_rfc3339()],
            )?;
        }
        repair_legacy_messages(&mut conn)?;
        let _ = conn.pragma_update(None, "journal_mode", "WAL");
        Ok(Self {
            conn: Arc::new(Mutex::new(conn)),
        })
    }

    fn lock_conn(&self) -> std::sync::MutexGuard<'_, Connection> {
        self.conn.lock().unwrap_or_else(PoisonError::into_inner)
    }

    // ------------------------------------------------------------------
    // Decisions and audit
    // ------------------------------------------------------------------

    #[allow(clippy::too_many_arguments)]
    pub fn save_decision(
        &self,
        decision_id: &str,
        conversation_id: Option<&str>,
        shop_id: Option<&str>,
        action: &str,
        request_json: &str,
        response_json: &str,
    ) -> Result<(), StoreError> {
        let created_at = now_unix_secs();
        let conn = self.lock_conn();
        conn.execute(
            "INSERT OR REPLACE INTO decisions (decision_id, created_at, conversation_id, shop_id, action, request_json, response_json) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
            params![
                decision_id,
                created_at,
                conversation_id,
                shop_id,
                action,
                request_json,
                response_json
            ],
        )?;
        Ok(())
    }

    pub fn attach_decision_context(
        &self,
        decision_id: &str,
        session_id: &str,
        session_key: &str,
        context_revision: u64,
        push_id: Option<&str>,
    ) -> Result<(), StoreError> {
        let conn = self.lock_conn();
        conn.execute(
            "INSERT OR REPLACE INTO decision_sessions (decision_id, session_id, session_key, context_revision, push_id, created_at) VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
            params![
                decision_id,
                session_id,
                session_key,
                context_revision as i64,
                push_id,
                now_unix_secs()
            ],
        )?;
        Ok(())
    }

    pub fn get_decision_response(&self, decision_id: &str) -> Result<Option<Value>, StoreError> {
        let conn = self.lock_conn();
        let raw: Option<String> = conn
            .query_row(
                "SELECT response_json FROM decisions WHERE decision_id = ?1",
                params![decision_id],
                |row| row.get(0),
            )
            .optional()?;
        match raw {
            Some(text) => Ok(Some(serde_json::from_str(&text)?)),
            None => Ok(None),
        }
    }

    pub fn decision_count(&self) -> Result<i64, StoreError> {
        let conn = self.lock_conn();
        let count: i64 = conn.query_row("SELECT COUNT(*) FROM decisions", [], |row| row.get(0))?;
        Ok(count)
    }

    pub fn latest_decision_revision(&self, session_id: &str) -> Result<Option<u64>, StoreError> {
        let conn = self.lock_conn();
        let revision: Option<i64> = conn
            .query_row(
                "SELECT context_revision FROM decision_sessions WHERE session_id=?1 \
                 ORDER BY created_at DESC, rowid DESC LIMIT 1",
                params![session_id],
                |row| row.get(0),
            )
            .optional()?;
        Ok(revision.map(|value| value.max(0) as u64))
    }

    pub fn add_audit(
        &self,
        actor: &str,
        action: &str,
        object_type: &str,
        object_id: &str,
        details: &Value,
    ) -> Result<(), StoreError> {
        let conn = self.lock_conn();
        conn.execute(
            "INSERT INTO audit_logs (audit_id, actor, action, object_type, object_id, details_json, created_at) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
            params![
                new_id("audit"),
                actor,
                action,
                object_type,
                object_id,
                serde_json::to_string(details)?,
                now_rfc3339()
            ],
        )?;
        Ok(())
    }

    pub fn list_audit(&self, limit: usize) -> Result<Vec<Value>, StoreError> {
        let conn = self.lock_conn();
        let mut statement = conn.prepare(
            "SELECT audit_id, actor, action, object_type, object_id, details_json, created_at \
             FROM audit_logs ORDER BY created_at DESC LIMIT ?1",
        )?;
        let rows = statement.query_map(params![normalize_limit(limit)], |row| {
            Ok((
                row.get::<_, String>(0)?,
                row.get::<_, String>(1)?,
                row.get::<_, String>(2)?,
                row.get::<_, String>(3)?,
                row.get::<_, String>(4)?,
                row.get::<_, String>(5)?,
                row.get::<_, String>(6)?,
            ))
        })?;
        let mut items = Vec::new();
        for row in rows {
            let (audit_id, actor, action, object_type, object_id, details_json, created_at) = row?;
            items.push(json!({
                "audit_id": audit_id,
                "actor": actor,
                "action": action,
                "object_type": object_type,
                "object_id": object_id,
                "details": parse_json_column(&details_json, json!({})),
                "created_at": created_at,
            }));
        }
        Ok(items)
    }

    // ------------------------------------------------------------------
    // Event ingestion, sessions, messages, facts
    // ------------------------------------------------------------------

    pub fn ingest_batch(
        &self,
        request: &EventBatchRequest,
    ) -> Result<BatchIngestResult, StoreError> {
        let mut conn = self.lock_conn();
        let mut accepted = Vec::new();
        let mut duplicates = Vec::new();
        let mut rejected = Vec::new();
        let mut outcomes = Vec::new();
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
            if let Some(existing) = existing_event(&conn, event)? {
                duplicates.push(event.event_id.clone());
                outcomes.push(duplicate_outcome(&conn, event, &existing)?);
                continue;
            }
            match ingest_one(&mut conn, event, &identity) {
                Ok(outcome) => {
                    accepted.push(event.event_id.clone());
                    outcomes.push(outcome);
                }
                Err(error) => {
                    rejected.push(RejectedEvent {
                        event_id: event.event_id.clone(),
                        code: "PROCESSING_ERROR".to_string(),
                        message: error.to_string(),
                    });
                }
            }
        }
        Ok(BatchIngestResult {
            response: EventBatchResponse {
                batch_id: request.batch_id.clone().unwrap_or_else(|| new_id("batch")),
                accepted,
                duplicates,
                rejected,
                server_time: now_rfc3339(),
            },
            outcomes,
        })
    }

    pub fn ingest_single(&self, event: &PlatformEvent) -> Result<IngestOutcome, StoreError> {
        let identity = event.canonical_identity().ok_or_else(|| {
            StoreError::Validation("account_id and conversation_id are required".to_string())
        })?;
        let mut conn = self.lock_conn();
        if let Some(existing) = existing_event(&conn, event)? {
            return duplicate_outcome(&conn, event, &existing);
        }
        ingest_one(&mut conn, event, &identity)
    }

    pub fn get_session(&self, session_id: &str) -> Result<Option<SessionRecord>, StoreError> {
        let conn = self.lock_conn();
        session_by_id(&conn, session_id)
    }

    pub fn get_session_by_key(
        &self,
        session_key: &str,
    ) -> Result<Option<SessionRecord>, StoreError> {
        let conn = self.lock_conn();
        let id: Option<String> = conn
            .query_row(
                "SELECT session_id FROM sessions WHERE session_key = ?1",
                params![session_key],
                |row| row.get(0),
            )
            .optional()?;
        match id {
            Some(id) => session_by_id(&conn, &id),
            None => Ok(None),
        }
    }

    pub fn find_session_by_conversation(
        &self,
        platform: Option<&str>,
        shop_id: Option<&str>,
        conversation_id: &str,
    ) -> Result<Option<SessionRecord>, StoreError> {
        let conn = self.lock_conn();
        let id: Option<String> = conn
            .query_row(
                "SELECT session_id FROM sessions \
                 WHERE conversation_id = ?1 \
                   AND (?2 IS NULL OR platform = ?2) \
                   AND (?3 IS NULL OR shop_id = ?3) \
                 ORDER BY updated_at DESC LIMIT 1",
                params![conversation_id, platform, shop_id],
                |row| row.get(0),
            )
            .optional()?;
        match id {
            Some(id) => session_by_id(&conn, &id),
            None => Ok(None),
        }
    }

    pub fn find_session_by_identity(
        &self,
        platform: &str,
        shop_id: &str,
        account_id: &str,
        conversation_id: &str,
    ) -> Result<Option<SessionRecord>, StoreError> {
        let conn = self.lock_conn();
        let id: Option<String> = conn
            .query_row(
                "SELECT session_id FROM sessions WHERE platform=?1 AND shop_id=?2 AND account_id=?3 AND conversation_id=?4",
                params![platform, shop_id, account_id, conversation_id],
                |row| row.get(0),
            )
            .optional()?;
        match id {
            Some(id) => session_by_id(&conn, &id),
            None => Ok(None),
        }
    }

    pub fn list_sessions(&self, limit: usize) -> Result<Vec<SessionRecord>, StoreError> {
        let conn = self.lock_conn();
        let mut statement = conn.prepare(
            "SELECT session_id, session_key, platform, shop_id, account_id, conversation_id, state, \
                    revision, latest_push_sequence, buyer_id, product_ids_json, negotiation_json, created_at, updated_at \
             FROM sessions ORDER BY updated_at DESC LIMIT ?1",
        )?;
        let rows = statement.query_map(params![normalize_limit(limit)], session_from_row)?;
        let mut items = Vec::new();
        for row in rows {
            items.push(row?);
        }
        Ok(items)
    }

    pub fn session_count(&self) -> Result<i64, StoreError> {
        let conn = self.lock_conn();
        let count: i64 = conn.query_row("SELECT COUNT(*) FROM sessions", [], |row| row.get(0))?;
        Ok(count)
    }

    pub fn list_session_messages(
        &self,
        session_id: &str,
        limit: usize,
    ) -> Result<Vec<Value>, StoreError> {
        let conn = self.lock_conn();
        let mut statement = conn.prepare(
            "SELECT event_id, session_id, source_message_id, occurred_at, actor_type, actor_id, \
                    message_type, text, attachments_json, payload_json, trace_id, created_at \
             FROM session_messages WHERE session_id = ?1 \
               AND (TRIM(COALESCE(text, '')) != '' OR attachments_json != '[]') \
             ORDER BY occurred_at DESC, event_id DESC LIMIT ?2",
        )?;
        let rows = statement.query_map(params![session_id, normalize_limit(limit)], |row| {
            Ok((
                row.get::<_, String>(0)?,
                row.get::<_, String>(1)?,
                row.get::<_, Option<String>>(2)?,
                row.get::<_, String>(3)?,
                row.get::<_, Option<String>>(4)?,
                row.get::<_, Option<String>>(5)?,
                row.get::<_, Option<String>>(6)?,
                row.get::<_, Option<String>>(7)?,
                row.get::<_, String>(8)?,
                row.get::<_, String>(9)?,
                row.get::<_, Option<String>>(10)?,
                row.get::<_, String>(11)?,
            ))
        })?;
        let mut items = Vec::new();
        for row in rows {
            let (
                event_id,
                session_id,
                source_message_id,
                occurred_at,
                actor_type,
                actor_id,
                message_type,
                text,
                attachments_json,
                payload_json,
                trace_id,
                created_at,
            ) = row?;
            let display_text = normalize_message_text(text.as_deref().unwrap_or(""));
            items.push(json!({
                "event_id": event_id,
                "session_id": session_id,
                "source_message_id": source_message_id,
                "occurred_at": occurred_at,
                "actor_type": actor_type,
                "actor_id": actor_id,
                "message_type": message_type,
                "text": text,
                "display_text": display_text,
                "attachments": parse_json_column(&attachments_json, json!([])),
                "payload": parse_json_column(&payload_json, json!({})),
                "trace_id": trace_id,
                "created_at": created_at,
            }));
        }
        items.reverse();
        apply_message_presentation(&mut items);
        Ok(items)
    }

    pub fn verify_admin(&self, username: &str, password: &str) -> Result<bool, StoreError> {
        let conn = self.lock_conn();
        let stored: Option<String> = conn
            .query_row(
                "SELECT password_hash FROM admin_users WHERE username = ?1",
                params![username],
                |row| row.get(0),
            )
            .optional()?;
        Ok(stored
            .as_deref()
            .is_some_and(|password_hash| verify_password(password, password_hash)))
    }

    pub fn update_admin_password(
        &self,
        username: &str,
        new_password: &str,
    ) -> Result<bool, StoreError> {
        let password_hash = hash_password(new_password)?;
        let conn = self.lock_conn();
        let changed = conn.execute(
            "UPDATE admin_users SET password_hash = ?2, updated_at = ?3 WHERE username = ?1",
            params![username, password_hash, now_rfc3339()],
        )?;
        Ok(changed > 0)
    }

    pub fn list_customers(
        &self,
        limit: usize,
        query: Option<&str>,
    ) -> Result<Vec<Value>, StoreError> {
        let conn = self.lock_conn();
        query_customers(&conn, limit, query, None)
    }

    pub fn get_customer(&self, customer_id: &str) -> Result<Option<Value>, StoreError> {
        let conn = self.lock_conn();
        let mut items = query_customers(&conn, 1, Some(customer_id), Some(customer_id))?;
        Ok(items.pop())
    }

    pub fn list_customer_sessions(&self, customer_id: &str) -> Result<Vec<Value>, StoreError> {
        let conn = self.lock_conn();
        let mut statement = conn.prepare(
            "SELECT s.session_id, s.session_key, s.platform, s.shop_id, s.account_id, s.conversation_id, \
                    s.state, s.revision, s.latest_push_sequence, s.buyer_id, s.product_ids_json, s.negotiation_json, \
                    s.created_at, s.updated_at, COUNT(m.event_id) AS message_count, MAX(m.occurred_at) AS last_message_at \
             FROM sessions s LEFT JOIN session_messages m ON m.session_id = s.session_id \
               AND (TRIM(COALESCE(m.text, '')) != '' OR m.attachments_json != '[]') \
             WHERE (TRIM(COALESCE(s.buyer_id, '')) = ?1 OR s.conversation_id = ?1) \
             GROUP BY s.session_id \
             ORDER BY COALESCE(MAX(m.occurred_at), s.updated_at) DESC",
        )?;
        let rows = statement.query_map(params![customer_id], |row| {
            let session = session_from_row(row)?;
            let message_count: i64 = row.get(14)?;
            let last_message_at: Option<String> = row.get(15)?;
            Ok((session, message_count, last_message_at))
        })?;
        let mut items = Vec::new();
        for row in rows {
            let (session, message_count, last_message_at) = row?;
            let mut value = serde_json::to_value(session)?;
            if let Some(object) = value.as_object_mut() {
                object.insert("message_count".to_string(), json!(message_count.max(0)));
                object.insert("last_message_at".to_string(), json!(last_message_at));
            }
            items.push(value);
        }
        Ok(items)
    }

    pub fn list_customer_messages(
        &self,
        customer_id: &str,
        session_id: Option<&str>,
        limit: usize,
    ) -> Result<Vec<Value>, StoreError> {
        let conn = self.lock_conn();
        let mut statement = conn.prepare(
            "SELECT m.event_id, m.session_id, m.source_message_id, m.occurred_at, m.actor_type, m.actor_id, \
                    m.message_type, m.text, m.attachments_json, m.payload_json, m.trace_id, m.created_at, \
                    s.conversation_id, s.shop_id, s.account_id, s.buyer_id \
             FROM session_messages m JOIN sessions s ON s.session_id = m.session_id \
             WHERE (TRIM(COALESCE(s.buyer_id, '')) = ?1 OR s.conversation_id = ?1) \
               AND (?2 = '' OR m.session_id = ?2) \
               AND (TRIM(COALESCE(m.text, '')) != '' OR m.attachments_json != '[]') \
             ORDER BY m.occurred_at DESC, m.event_id DESC LIMIT ?3",
        )?;
        let session_filter = session_id.unwrap_or("");
        let rows = statement.query_map(
            params![customer_id, session_filter, normalize_limit(limit)],
            |row| {
                Ok((
                    row.get::<_, String>(0)?,
                    row.get::<_, String>(1)?,
                    row.get::<_, Option<String>>(2)?,
                    row.get::<_, String>(3)?,
                    row.get::<_, Option<String>>(4)?,
                    row.get::<_, Option<String>>(5)?,
                    row.get::<_, Option<String>>(6)?,
                    row.get::<_, Option<String>>(7)?,
                    row.get::<_, String>(8)?,
                    row.get::<_, String>(9)?,
                    row.get::<_, Option<String>>(10)?,
                    row.get::<_, String>(11)?,
                    row.get::<_, String>(12)?,
                    row.get::<_, String>(13)?,
                    row.get::<_, String>(14)?,
                    row.get::<_, Option<String>>(15)?,
                ))
            },
        )?;
        let mut items = Vec::new();
        for row in rows {
            let (
                event_id,
                session_id,
                source_message_id,
                occurred_at,
                actor_type,
                actor_id,
                message_type,
                text,
                attachments_json,
                payload_json,
                trace_id,
                created_at,
                conversation_id,
                shop_id,
                account_id,
                buyer_id,
            ) = row?;
            let display_text = normalize_message_text(text.as_deref().unwrap_or(""));
            items.push(json!({
                "event_id": event_id,
                "session_id": session_id,
                "conversation_id": conversation_id,
                "shop_id": shop_id,
                "account_id": account_id,
                "buyer_id": buyer_id,
                "source_message_id": source_message_id,
                "occurred_at": occurred_at,
                "actor_type": actor_type,
                "actor_id": actor_id,
                "message_type": message_type,
                "text": text,
                "display_text": display_text,
                "attachments": parse_json_column(&attachments_json, json!([])),
                "payload": parse_json_column(&payload_json, json!({})),
                "trace_id": trace_id,
                "created_at": created_at,
            }));
        }
        items.reverse();
        apply_message_presentation(&mut items);
        Ok(items)
    }

    pub fn latest_session_message(&self, session_id: &str) -> Result<Option<Value>, StoreError> {
        let mut items = self.list_session_messages(session_id, 1)?;
        Ok(items.pop())
    }

    pub fn latest_customer_session_message(
        &self,
        session_id: &str,
    ) -> Result<Option<Value>, StoreError> {
        let items = self.list_session_messages(session_id, 500)?;
        Ok(items.into_iter().rev().find(|item| {
            item.get("actor_type").and_then(Value::as_str) == Some("customer")
                && matches!(
                    item.get("message_type").and_then(Value::as_str),
                    Some("text" | "image" | "file" | "")
                )
        }))
    }

    pub fn get_session_facts(&self, session_id: &str) -> Result<Vec<Value>, StoreError> {
        let conn = self.lock_conn();
        let mut statement = conn.prepare(
            "SELECT kind, order_id, payload_json, updated_at FROM session_facts \
             WHERE session_id = ?1 ORDER BY kind, order_id",
        )?;
        let rows = statement.query_map(params![session_id], |row| {
            Ok((
                row.get::<_, String>(0)?,
                row.get::<_, String>(1)?,
                row.get::<_, String>(2)?,
                row.get::<_, String>(3)?,
            ))
        })?;
        let mut facts = Vec::new();
        for row in rows {
            let (kind, order_id, payload_json, updated_at) = row?;
            let payload = parse_json_column(&payload_json, json!({}));
            let mut object = match payload {
                Value::Object(map) => map,
                other => {
                    let mut map = Map::new();
                    map.insert("value".to_string(), other);
                    map
                }
            };
            object.insert("kind".to_string(), Value::String(kind.clone()));
            if !order_id.is_empty() {
                object
                    .entry("order_id".to_string())
                    .or_insert(Value::String(order_id));
            }
            object.insert("updated_at".to_string(), Value::String(updated_at));
            facts.push(Value::Object(object));
        }
        Ok(facts)
    }

    pub fn get_session_negotiation(&self, session_id: &str) -> Result<PriorState, StoreError> {
        let conn = self.lock_conn();
        let raw: Option<String> = conn
            .query_row(
                "SELECT negotiation_json FROM sessions WHERE session_id=?1",
                params![session_id],
                |row| row.get(0),
            )
            .optional()?;
        Ok(raw
            .and_then(|value| serde_json::from_str::<PriorState>(&value).ok())
            .unwrap_or_default())
    }

    pub fn update_session_negotiation(
        &self,
        session_id: &str,
        prior: &PriorState,
    ) -> Result<(), StoreError> {
        let conn = self.lock_conn();
        conn.execute(
            "UPDATE sessions SET negotiation_json=?2, updated_at=?3 WHERE session_id=?1",
            params![session_id, serde_json::to_string(prior)?, now_rfc3339()],
        )?;
        Ok(())
    }

    pub fn list_recent_session_cache(&self, limit: usize) -> Result<Vec<Value>, StoreError> {
        let sessions = self.list_sessions(limit)?;
        let mut items = Vec::with_capacity(sessions.len());
        for session in sessions {
            let push = self.latest_overlay_push(&session.session_id)?;
            let message = self.latest_session_message(&session.session_id)?;
            let customer_message = match &message {
                Some(value)
                    if value.get("actor_type").and_then(Value::as_str) == Some("customer") =>
                {
                    Some(value.clone())
                }
                _ => self.latest_customer_session_message(&session.session_id)?,
            };
            let customer_at = customer_message
                .as_ref()
                .and_then(|value| value.get("occurred_at"))
                .and_then(Value::as_str)
                .map(str::to_string);
            let push_at = push
                .as_ref()
                .and_then(|value| value.get("created_at"))
                .and_then(Value::as_str)
                .map(str::to_string);
            let recommendation_pending = customer_at
                .as_deref()
                .is_some_and(|customer| push_at.as_deref().is_none_or(|push| customer > push));
            let push_context_revision = push
                .as_ref()
                .and_then(|value| value.pointer("/decision/context_revision"))
                .and_then(Value::as_u64)
                .unwrap_or(0);
            let latest_message = message.map(|value| {
                json!({
                    "event_id": value.get("event_id"),
                    "occurred_at": value.get("occurred_at"),
                    "actor_type": value.get("actor_type"),
                    "actor_id": value.get("actor_id"),
                    "message_type": value.get("message_type"),
                    "text": value.get("text"),
                })
            });
            let latest_customer_message = customer_message.map(|value| {
                json!({
                    "event_id": value.get("event_id"),
                    "occurred_at": value.get("occurred_at"),
                    "actor_id": value.get("actor_id"),
                    "text": value.get("text"),
                })
            });
            items.push(json!({
                "session_id": session.session_id,
                "session_key": session.session_key,
                "platform": session.platform,
                "shop_id": session.shop_id,
                "account_id": session.account_id,
                "conversation_id": session.conversation_id,
                "state": session.state,
                "revision": session.revision,
                "last_seen_at": session.updated_at,
                "latest_push_sequence": session.latest_push_sequence,
                "latest_push": push,
                "latest_push_created_at": push_at,
                "latest_push_context_revision": push_context_revision,
                "latest_message": latest_message,
                "latest_customer_message": latest_customer_message,
                "recommendation_pending": recommendation_pending,
            }));
        }
        Ok(items)
    }

    pub fn resolve_session(
        &self,
        platform: &str,
        shop_id: &str,
        account_id: Option<&str>,
        conversation_id: Option<&str>,
        evidence: &Value,
    ) -> Result<Value, StoreError> {
        let platform = platform.trim();
        let shop_id = shop_id.trim();
        if platform.is_empty() || shop_id.is_empty() {
            return Err(StoreError::Validation(
                "platform and shop_id are required".to_string(),
            ));
        }
        let account_id = account_id.map(str::trim).filter(|value| !value.is_empty());
        let conversation_id = conversation_id
            .map(str::trim)
            .filter(|value| !value.is_empty());
        if let (Some(account_id), Some(conversation_id)) = (account_id, conversation_id) {
            if let Some(existing) =
                self.find_session_by_identity(platform, shop_id, account_id, conversation_id)?
            {
                return Ok(json!({
                    "matched": true,
                    "state": existing.state,
                    "session_id": existing.session_id,
                    "session_key": existing.session_key,
                    "confidence": 0.99,
                    "match_reason": ["platform", "shop_id", "account_id", "conversation_id"],
                    "candidates": [],
                }));
            }
            let identity = CanonicalIdentity {
                platform: platform.to_string(),
                shop_id: shop_id.to_string(),
                account_id: account_id.to_string(),
                conversation_id: conversation_id.to_string(),
            };
            let session_id = new_id("sess");
            let now = now_rfc3339();
            let buyer_id = evidence.get("buyer_id").and_then(Value::as_str);
            let conn = self.lock_conn();
            conn.execute(
                "INSERT INTO sessions(session_id, session_key, platform, shop_id, account_id, conversation_id, state, revision, latest_push_sequence, buyer_id, product_ids_json, negotiation_json, created_at, updated_at) \
                 VALUES(?1, ?2, ?3, ?4, ?5, ?6, 'active', 0, 0, ?7, '[]', '{}', ?8, ?8)",
                params![
                    session_id,
                    identity.session_key(),
                    platform,
                    shop_id,
                    account_id,
                    conversation_id,
                    buyer_id,
                    now
                ],
            )?;
            drop(conn);
            self.add_audit(
                "session-service",
                "session.created",
                "session",
                &session_id,
                &json!({"session_key": identity.session_key(), "platform": platform, "shop_id": shop_id}),
            )?;
            return Ok(json!({
                "matched": true,
                "state": "active",
                "session_id": session_id,
                "session_key": identity.session_key(),
                "confidence": 0.98,
                "match_reason": ["platform", "shop_id", "account_id", "conversation_id"],
                "candidates": [],
            }));
        }
        let candidates = if let Some(conversation_id) = conversation_id {
            self.list_sessions(50)?
                .into_iter()
                .filter(|session| {
                    session.platform == platform
                        && session.shop_id == shop_id
                        && session.conversation_id == conversation_id
                })
                .map(|session| {
                    json!({
                        "session_id": session.session_id,
                        "session_key": session.session_key,
                        "state": session.state,
                        "revision": session.revision,
                    })
                })
                .collect::<Vec<_>>()
        } else {
            Vec::new()
        };
        Ok(json!({
            "matched": false,
            "state": "ambiguous",
            "confidence": if candidates.is_empty() { 0.1 } else { 0.2 },
            "match_reason": if conversation_id.is_some() { json!(["conversation_id"]) } else { json!(["missing_account_and_conversation"]) },
            "candidates": candidates,
        }))
    }

    pub fn resolve_focus(
        &self,
        request: &FocusResolveRequest,
    ) -> Result<FocusResolveResponse, StoreError> {
        let sessions = self.list_sessions(200)?;
        let conn = self.lock_conn();
        let mut candidates = Vec::new();
        let needles = request
            .hint_text
            .iter()
            .chain(request.recent_texts.iter())
            .map(|text| text.trim())
            .filter(|text| text.chars().count() >= 2)
            .collect::<Vec<_>>();
        for session in sessions {
            if session.platform != request.platform || session.shop_id != request.shop_id {
                continue;
            }
            let mut confidence = 0.0f32;
            let mut reasons: Vec<String> = Vec::new();
            if let Some(conversation_id) = request.conversation_id.as_deref() {
                if !conversation_id.trim().is_empty()
                    && session.conversation_id == conversation_id.trim()
                {
                    confidence += 0.65;
                    reasons.push("conversation_id".to_string());
                }
            }
            if let Some(account_id) = request.account_id.as_deref() {
                if !account_id.trim().is_empty() && session.account_id == account_id.trim() {
                    confidence += 0.25;
                    reasons.push("account_id".to_string());
                }
            }
            if let Some(buyer_id) = request.buyer_id.as_deref() {
                if !buyer_id.trim().is_empty()
                    && session.buyer_id.as_deref() == Some(buyer_id.trim())
                {
                    confidence += 0.45;
                    reasons.push("buyer_id".to_string());
                }
            }
            if !needles.is_empty() {
                let mut matched_text = false;
                for needle in &needles {
                    let pattern = format!("%{needle}%");
                    let found: Option<i64> = conn
                        .query_row(
                            "SELECT 1 FROM session_messages WHERE session_id=?1 AND text LIKE ?2 LIMIT 1",
                            params![session.session_id, pattern],
                            |row| row.get(0),
                        )
                        .optional()?;
                    if found.is_some() {
                        matched_text = true;
                        break;
                    }
                }
                if matched_text {
                    confidence += 0.35;
                    reasons.push("message_text".to_string());
                }
            }
            if confidence <= 0.0 {
                continue;
            }
            candidates.push(FocusCandidate {
                session_id: session.session_id,
                session_key: session.session_key,
                account_id: Some(session.account_id),
                conversation_id: Some(session.conversation_id),
                state: session.state,
                latest_push_sequence: session.latest_push_sequence,
                confidence: confidence.min(1.0),
                match_reason: reasons,
            });
        }
        candidates.sort_by(|left, right| {
            right
                .confidence
                .partial_cmp(&left.confidence)
                .unwrap_or(std::cmp::Ordering::Equal)
                .then_with(|| right.latest_push_sequence.cmp(&left.latest_push_sequence))
        });
        candidates.truncate(20);
        let top = candidates.first().cloned();
        let matched = top
            .as_ref()
            .is_some_and(|candidate| candidate.confidence >= 0.5);
        Ok(FocusResolveResponse {
            matched,
            session_id: top.as_ref().map(|candidate| candidate.session_id.clone()),
            session_key: top.as_ref().map(|candidate| candidate.session_key.clone()),
            latest_push_sequence: top
                .as_ref()
                .map_or(0, |candidate| candidate.latest_push_sequence),
            confidence: top.as_ref().map_or(0.0, |candidate| candidate.confidence),
            match_reason: top
                .as_ref()
                .map(|candidate| candidate.match_reason.clone())
                .unwrap_or_default(),
            candidates,
        })
    }

    // ------------------------------------------------------------------
    // Overlay pushes
    // ------------------------------------------------------------------

    pub fn save_overlay_push(
        &self,
        session_id: &str,
        session_key: &str,
        decision_id: Option<&str>,
        payload: &Value,
        expires_at: &str,
    ) -> Result<Value, StoreError> {
        let mut conn = self.lock_conn();
        let tx = conn.transaction()?;
        tx.execute(
            "INSERT INTO session_push_counters(session_id, value) VALUES(?1, 1) \
             ON CONFLICT(session_id) DO UPDATE SET value = session_push_counters.value + 1",
            params![session_id],
        )?;
        let sequence: i64 = tx.query_row(
            "SELECT value FROM session_push_counters WHERE session_id = ?1",
            params![session_id],
            |row| row.get(0),
        )?;
        let cursor: i64 = tx.query_row(
            "SELECT COALESCE(MAX(cursor), 0) + 1 FROM overlay_pushes",
            [],
            |row| row.get(0),
        )?;
        let push_id = new_id("push");
        let mut stored = payload.clone();
        let Some(object) = stored.as_object_mut() else {
            return Err(StoreError::Validation(
                "overlay push payload must be an object".to_string(),
            ));
        };
        object.insert("type".to_string(), Value::String("decision".to_string()));
        object.insert("push_id".to_string(), Value::String(push_id.clone()));
        object.insert(
            "session_id".to_string(),
            Value::String(session_id.to_string()),
        );
        object.insert(
            "session_key".to_string(),
            Value::String(session_key.to_string()),
        );
        object.insert(
            "decision_id".to_string(),
            decision_id
                .map(|value| Value::String(value.to_string()))
                .unwrap_or(Value::Null),
        );
        object.insert("sequence".to_string(), Value::Number(sequence.into()));
        object.insert("cursor".to_string(), Value::Number(cursor.into()));
        object.insert(
            "expires_at".to_string(),
            Value::String(expires_at.to_string()),
        );
        let created_at = now_rfc3339();
        let payload_json = serde_json::to_string(&stored)?;
        tx.execute(
            "INSERT INTO overlay_pushes(cursor, push_id, session_id, session_key, decision_id, sequence, payload_json, expires_at, created_at) \
             VALUES(?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9)",
            params![
                cursor,
                push_id,
                session_id,
                session_key,
                decision_id,
                sequence,
                payload_json,
                expires_at,
                created_at
            ],
        )?;
        tx.execute(
            "UPDATE sessions SET latest_push_sequence = MAX(latest_push_sequence, ?2) WHERE session_id = ?1",
            params![session_id, sequence],
        )?;
        tx.commit()?;
        Ok(stored)
    }

    #[allow(clippy::too_many_arguments)]
    fn attach_overlay_fields(
        &self,
        cursor: i64,
        push_id: String,
        session_id: String,
        session_key: String,
        decision_id: Option<String>,
        sequence: i64,
        payload_json: String,
        expires_at: Option<String>,
        created_at: String,
        acknowledged_at: Option<String>,
    ) -> Value {
        let mut payload = parse_json_column(&payload_json, json!({}));
        if let Some(object) = payload.as_object_mut() {
            object.insert("cursor".to_string(), Value::Number(cursor.into()));
            object.insert("push_id".to_string(), Value::String(push_id));
            object.insert("session_id".to_string(), Value::String(session_id));
            object.insert("session_key".to_string(), Value::String(session_key));
            object.insert(
                "decision_id".to_string(),
                decision_id.map(Value::String).unwrap_or(Value::Null),
            );
            object.insert("sequence".to_string(), Value::Number(sequence.into()));
            if let Some(expires_at) = expires_at {
                object.insert("expires_at".to_string(), Value::String(expires_at));
            }
            if let Some(acknowledged_at) = acknowledged_at {
                object.insert(
                    "acknowledged_at".to_string(),
                    Value::String(acknowledged_at),
                );
            }
            object.insert("created_at".to_string(), Value::String(created_at));
        }
        payload
    }

    pub fn list_overlay_pushes(
        &self,
        session_key: Option<&str>,
        after_sequence: u64,
        limit: usize,
    ) -> Result<Vec<Value>, StoreError> {
        let conn = self.lock_conn();
        let limit = normalize_limit(limit);
        let rows = if let Some(session_key) = session_key {
            let mut statement = conn.prepare(
                "SELECT cursor, push_id, session_id, session_key, decision_id, sequence, payload_json, expires_at, created_at, acknowledged_at \
                 FROM overlay_pushes WHERE session_key = ?1 AND sequence > ?2 ORDER BY sequence ASC LIMIT ?3",
            )?;
            let rows = statement
                .query_map(
                    params![session_key, after_sequence as i64, limit],
                    overlay_row,
                )?
                .collect::<Result<Vec<_>, _>>()?;
            rows
        } else {
            let mut statement = conn.prepare(
                "SELECT cursor, push_id, session_id, session_key, decision_id, sequence, payload_json, expires_at, created_at, acknowledged_at \
                 FROM overlay_pushes WHERE sequence > ?1 ORDER BY cursor ASC LIMIT ?2",
            )?;
            let rows = statement
                .query_map(params![after_sequence as i64, limit], overlay_row)?
                .collect::<Result<Vec<_>, _>>()?;
            rows
        };
        Ok(rows
            .into_iter()
            .map(|row| self.overlay_row_to_value(row))
            .collect())
    }

    pub fn list_overlay_pushes_after_cursor(
        &self,
        cursor: u64,
        limit: usize,
    ) -> Result<Vec<Value>, StoreError> {
        let conn = self.lock_conn();
        let mut statement = conn.prepare(
            "SELECT cursor, push_id, session_id, session_key, decision_id, sequence, payload_json, expires_at, created_at, acknowledged_at \
             FROM overlay_pushes WHERE cursor > ?1 ORDER BY cursor ASC LIMIT ?2",
        )?;
        let rows = statement
            .query_map(params![cursor as i64, normalize_limit(limit)], overlay_row)?
            .collect::<Result<Vec<_>, _>>()?;
        Ok(rows
            .into_iter()
            .map(|row| self.overlay_row_to_value(row))
            .collect())
    }

    pub fn list_latest_overlay_pushes(
        &self,
        session_key: &str,
        limit: usize,
    ) -> Result<Vec<Value>, StoreError> {
        let conn = self.lock_conn();
        let mut statement = conn.prepare(
            "SELECT cursor, push_id, session_id, session_key, decision_id, sequence, payload_json, expires_at, created_at, acknowledged_at \
             FROM overlay_pushes WHERE session_key = ?1 ORDER BY cursor DESC LIMIT ?2",
        )?;
        let rows = statement
            .query_map(params![session_key, normalize_limit(limit)], overlay_row)?
            .collect::<Result<Vec<_>, _>>()?;
        let mut items = rows
            .into_iter()
            .map(|row| self.overlay_row_to_value(row))
            .collect::<Vec<_>>();
        items.reverse();
        Ok(items)
    }

    pub fn latest_overlay_push(&self, session_id: &str) -> Result<Option<Value>, StoreError> {
        let conn = self.lock_conn();
        let row = conn
            .query_row(
                "SELECT cursor, push_id, session_id, session_key, decision_id, sequence, payload_json, expires_at, created_at, acknowledged_at \
                 FROM overlay_pushes WHERE session_id = ?1 ORDER BY sequence DESC LIMIT 1",
                params![session_id],
                overlay_row,
            )
            .optional()?;
        Ok(row.map(|row| self.overlay_row_to_value(row)))
    }

    fn overlay_row_to_value(&self, row: OverlayRow) -> Value {
        let (
            cursor,
            push_id,
            session_id,
            session_key,
            decision_id,
            sequence,
            payload_json,
            expires_at,
            created_at,
            acknowledged_at,
        ) = row;
        self.attach_overlay_fields(
            cursor,
            push_id,
            session_id,
            session_key,
            decision_id,
            sequence,
            payload_json,
            expires_at,
            created_at,
            acknowledged_at,
        )
    }

    pub fn max_push_cursor(&self) -> Result<u64, StoreError> {
        let conn = self.lock_conn();
        let cursor: i64 = conn.query_row(
            "SELECT COALESCE(MAX(cursor), 0) FROM overlay_pushes",
            [],
            |row| row.get(0),
        )?;
        Ok(cursor.max(0) as u64)
    }

    pub fn overlay_push_count(&self) -> Result<i64, StoreError> {
        let conn = self.lock_conn();
        let count: i64 =
            conn.query_row("SELECT COUNT(*) FROM overlay_pushes", [], |row| row.get(0))?;
        Ok(count)
    }

    pub fn acknowledge_overlay_push(
        &self,
        push_id: &str,
        action: Option<&str>,
    ) -> Result<bool, StoreError> {
        let mut conn = self.lock_conn();
        let tx = conn.transaction()?;
        let now = now_rfc3339();
        let updated = tx.execute(
            "UPDATE overlay_pushes SET acknowledged_at=?2, acknowledged_action=?3 \
             WHERE push_id=?1 AND acknowledged_at IS NULL",
            params![push_id, now, action],
        )?;
        if updated == 1 {
            if let Some(action) = action {
                tx.execute(
                    "INSERT INTO overlay_actions(action_id, push_id, action, payload_json, created_at) \
                     VALUES(?1, ?2, ?3, '{}', ?4)",
                    params![new_id("act"), push_id, action, now],
                )?;
            }
        }
        tx.commit()?;
        Ok(updated == 1)
    }

    // ------------------------------------------------------------------
    // Collector heartbeats and focus history
    // ------------------------------------------------------------------

    pub fn save_collector_heartbeat(
        &self,
        collector_id: &str,
        payload: &Value,
    ) -> Result<(), StoreError> {
        let now = now_rfc3339();
        let shop_id = payload.get("shop_id").and_then(Value::as_str);
        let conn = self.lock_conn();
        conn.execute(
            "INSERT INTO collectors(collector_id, shop_id, last_seen_at, payload_json) VALUES(?1, ?2, ?3, ?4) \
             ON CONFLICT(collector_id) DO UPDATE SET shop_id=excluded.shop_id, last_seen_at=excluded.last_seen_at, payload_json=excluded.payload_json",
            params![collector_id, shop_id, now, serde_json::to_string(payload)?],
        )?;
        Ok(())
    }

    pub fn list_collectors(&self) -> Result<Vec<Value>, StoreError> {
        let conn = self.lock_conn();
        let mut statement = conn.prepare(
            "SELECT collector_id, shop_id, last_seen_at, payload_json FROM collectors ORDER BY last_seen_at DESC",
        )?;
        let rows = statement.query_map([], |row| {
            Ok((
                row.get::<_, String>(0)?,
                row.get::<_, Option<String>>(1)?,
                row.get::<_, Option<String>>(2)?,
                row.get::<_, String>(3)?,
            ))
        })?;
        let mut items = Vec::new();
        for row in rows {
            let (collector_id, shop_id, last_seen_at, payload_json) = row?;
            let mut payload = parse_json_column(&payload_json, json!({}));
            if let Some(object) = payload.as_object_mut() {
                object.insert("collector_id".to_string(), Value::String(collector_id));
                object.insert(
                    "shop_id".to_string(),
                    shop_id.map(Value::String).unwrap_or(Value::Null),
                );
                object.insert(
                    "received_at".to_string(),
                    last_seen_at.map(Value::String).unwrap_or(Value::Null),
                );
            }
            items.push(payload);
        }
        Ok(items)
    }

    pub fn add_focus_history_entries(&self, entries: &[Value]) -> Result<usize, StoreError> {
        let conn = self.lock_conn();
        let now = now_rfc3339();
        let mut stored = 0usize;
        for entry in entries {
            let Some(object) = entry.as_object() else {
                continue;
            };
            let state = object
                .get("state")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|value| !value.is_empty())
                .ok_or_else(|| {
                    StoreError::Validation("focus entry state is required".to_string())
                })?;
            let occurred_at = object
                .get("occurred_at")
                .and_then(Value::as_str)
                .map(str::to_string)
                .unwrap_or_else(|| now.clone());
            conn.execute(
                "INSERT INTO focus_history(entry_id, agent_id, session_key, state, detail, occurred_at, created_at) \
                 VALUES(?1, ?2, ?3, ?4, ?5, ?6, ?7)",
                params![
                    new_id("fh"),
                    object.get("agent_id").and_then(Value::as_str),
                    object.get("session_key").and_then(Value::as_str),
                    state,
                    object.get("detail").and_then(Value::as_str),
                    occurred_at,
                    now
                ],
            )?;
            stored += 1;
        }
        Ok(stored)
    }

    pub fn list_focus_history(&self, limit: usize) -> Result<Vec<Value>, StoreError> {
        let conn = self.lock_conn();
        let mut statement = conn.prepare(
            "SELECT entry_id, agent_id, session_key, state, detail, occurred_at, created_at \
             FROM focus_history ORDER BY occurred_at DESC, created_at DESC LIMIT ?1",
        )?;
        let rows = statement.query_map(params![normalize_limit(limit)], |row| {
            Ok((
                row.get::<_, String>(0)?,
                row.get::<_, Option<String>>(1)?,
                row.get::<_, Option<String>>(2)?,
                row.get::<_, String>(3)?,
                row.get::<_, Option<String>>(4)?,
                row.get::<_, String>(5)?,
                row.get::<_, String>(6)?,
            ))
        })?;
        let mut items = Vec::new();
        for row in rows {
            let (entry_id, agent_id, session_key, state, detail, occurred_at, created_at) = row?;
            items.push(json!({
                "entry_id": entry_id,
                "agent_id": agent_id,
                "session_key": session_key,
                "state": state,
                "detail": detail,
                "occurred_at": occurred_at,
                "created_at": created_at,
            }));
        }
        items.reverse();
        Ok(items)
    }

    // ------------------------------------------------------------------
    // Knowledge units, proposals, history, metadata
    // ------------------------------------------------------------------

    pub fn get_meta(&self, key: &str) -> Result<Option<String>, StoreError> {
        let conn = self.lock_conn();
        let value: Option<String> = conn
            .query_row(
                "SELECT value FROM knowledge_meta WHERE key=?1",
                params![key],
                |row| row.get(0),
            )
            .optional()?;
        Ok(value)
    }

    pub fn set_meta(&self, key: &str, value: &str) -> Result<(), StoreError> {
        let conn = self.lock_conn();
        conn.execute(
            "INSERT INTO knowledge_meta(key, value) VALUES(?1, ?2) \
             ON CONFLICT(key) DO UPDATE SET value=excluded.value",
            params![key, value],
        )?;
        Ok(())
    }

    pub fn bump_knowledge_revision(&self) -> Result<u64, StoreError> {
        let mut conn = self.lock_conn();
        let tx = conn.transaction()?;
        let current: Option<String> = tx
            .query_row(
                "SELECT value FROM knowledge_meta WHERE key='pack_revision'",
                [],
                |row| row.get(0),
            )
            .optional()?;
        let next = current
            .and_then(|value| value.parse::<u64>().ok())
            .unwrap_or(0)
            + 1;
        tx.execute(
            "INSERT INTO knowledge_meta(key, value) VALUES('pack_revision', ?1) \
             ON CONFLICT(key) DO UPDATE SET value=excluded.value",
            params![next.to_string()],
        )?;
        tx.commit()?;
        Ok(next)
    }

    pub fn seed_knowledge_units(&self, units: &[KnowledgeUnit]) -> Result<usize, StoreError> {
        let mut conn = self.lock_conn();
        let tx = conn.transaction()?;
        let now = now_rfc3339();
        let mut inserted = 0usize;
        for unit in units {
            let exists: Option<i64> = tx
                .query_row(
                    "SELECT 1 FROM knowledge_units WHERE knowledge_id=?1",
                    params![unit.knowledge_id],
                    |row| row.get(0),
                )
                .optional()?;
            if exists.is_some() {
                continue;
            }
            let payload = serde_json::to_string(unit)?;
            tx.execute(
                "INSERT INTO knowledge_units(knowledge_id, tenant_id, kind, title, status, version, source_key, updated_at, payload_json) \
                 VALUES(?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9)",
                params![
                    unit.knowledge_id,
                    unit.tenant_id,
                    unit.kind,
                    unit.title,
                    unit.status,
                    unit.version as i64,
                    unit.source_key,
                    unit.created_at.clone().unwrap_or_else(|| now.clone()),
                    payload
                ],
            )?;
            tx.execute(
                "INSERT OR IGNORE INTO knowledge_history(knowledge_id, version, tenant_id, status, payload_json, recorded_at) \
                 VALUES(?1, ?2, ?3, ?4, ?5, ?6)",
                params![
                    unit.knowledge_id,
                    unit.version as i64,
                    unit.tenant_id,
                    unit.status,
                    payload,
                    now
                ],
            )?;
            inserted += 1;
        }
        tx.commit()?;
        Ok(inserted)
    }

    pub fn list_knowledge_units(
        &self,
        status: Option<&str>,
        tenant_id: Option<&str>,
    ) -> Result<Vec<KnowledgeUnit>, StoreError> {
        let conn = self.lock_conn();
        let mut statement = conn.prepare(
            "SELECT payload_json FROM knowledge_units \
             WHERE (?1 IS NULL OR status = ?1) AND (?2 IS NULL OR tenant_id = ?2) \
             ORDER BY updated_at ASC, knowledge_id ASC",
        )?;
        let rows =
            statement.query_map(params![status, tenant_id], |row| row.get::<_, String>(0))?;
        let mut units = Vec::new();
        for row in rows {
            let raw = row?;
            units.push(serde_json::from_str::<KnowledgeUnit>(&raw)?);
        }
        Ok(units)
    }

    pub fn get_knowledge_unit(
        &self,
        knowledge_id: &str,
    ) -> Result<Option<KnowledgeUnit>, StoreError> {
        let conn = self.lock_conn();
        let raw: Option<String> = conn
            .query_row(
                "SELECT payload_json FROM knowledge_units WHERE knowledge_id=?1",
                params![knowledge_id],
                |row| row.get(0),
            )
            .optional()?;
        match raw {
            Some(raw) => Ok(Some(serde_json::from_str(&raw)?)),
            None => Ok(None),
        }
    }

    pub fn find_knowledge_by_source_key(
        &self,
        tenant_id: &str,
        source_key: &str,
    ) -> Result<Option<KnowledgeUnit>, StoreError> {
        let conn = self.lock_conn();
        let raw: Option<String> = conn
            .query_row(
                "SELECT payload_json FROM knowledge_units WHERE tenant_id=?1 AND source_key=?2 LIMIT 1",
                params![tenant_id, source_key],
                |row| row.get(0),
            )
            .optional()?;
        match raw {
            Some(raw) => Ok(Some(serde_json::from_str(&raw)?)),
            None => Ok(None),
        }
    }

    pub fn save_knowledge_unit(&self, unit: &KnowledgeUnit) -> Result<KnowledgeUnit, StoreError> {
        let mut conn = self.lock_conn();
        let tx = conn.transaction()?;
        let existing_raw: Option<String> = tx
            .query_row(
                "SELECT payload_json FROM knowledge_units WHERE knowledge_id=?1",
                params![unit.knowledge_id],
                |row| row.get(0),
            )
            .optional()?;
        let existing = match existing_raw {
            Some(raw) => Some(serde_json::from_str::<KnowledgeUnit>(&raw)?),
            None => None,
        };
        let now = now_rfc3339();
        let mut saved = unit.clone();
        if let Some(existing) = &existing {
            if saved.content_equals(existing) {
                saved.version = existing.version;
            } else {
                saved.version = existing.version + 1;
            }
            saved.created_at = existing
                .created_at
                .clone()
                .or_else(|| saved.created_at.clone())
                .or_else(|| Some(now.clone()));
        } else {
            saved.version = saved.version.max(1);
            if saved.created_at.is_none() {
                saved.created_at = Some(now.clone());
            }
        }
        let payload = serde_json::to_string(&saved)?;
        tx.execute(
            "INSERT INTO knowledge_units(knowledge_id, tenant_id, kind, title, status, version, source_key, updated_at, payload_json) \
             VALUES(?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9) \
             ON CONFLICT(knowledge_id) DO UPDATE SET \
                tenant_id=excluded.tenant_id, kind=excluded.kind, title=excluded.title, \
                status=excluded.status, version=excluded.version, source_key=excluded.source_key, \
                updated_at=excluded.updated_at, payload_json=excluded.payload_json",
            params![
                saved.knowledge_id,
                saved.tenant_id,
                saved.kind,
                saved.title,
                saved.status,
                saved.version as i64,
                saved.source_key,
                now,
                payload
            ],
        )?;
        tx.execute(
            "INSERT OR REPLACE INTO knowledge_history(knowledge_id, version, tenant_id, status, payload_json, recorded_at) \
             VALUES(?1, ?2, ?3, ?4, ?5, ?6)",
            params![
                saved.knowledge_id,
                saved.version as i64,
                saved.tenant_id,
                saved.status,
                payload,
                now
            ],
        )?;
        tx.commit()?;
        Ok(saved)
    }

    pub fn get_knowledge_history(&self, knowledge_id: &str) -> Result<Vec<Value>, StoreError> {
        let conn = self.lock_conn();
        let mut statement = conn.prepare(
            "SELECT version, status, payload_json, recorded_at FROM knowledge_history \
             WHERE knowledge_id=?1 ORDER BY version ASC",
        )?;
        let rows = statement.query_map(params![knowledge_id], |row| {
            Ok((
                row.get::<_, i64>(0)?,
                row.get::<_, String>(1)?,
                row.get::<_, String>(2)?,
                row.get::<_, String>(3)?,
            ))
        })?;
        let mut items = Vec::new();
        for row in rows {
            let (version, status, payload_json, recorded_at) = row?;
            let mut value = parse_json_column(&payload_json, json!({}));
            if let Some(object) = value.as_object_mut() {
                object.insert("version".to_string(), Value::Number(version.into()));
                object.insert("status".to_string(), Value::String(status));
                object.insert("recorded_at".to_string(), Value::String(recorded_at));
            }
            items.push(value);
        }
        Ok(items)
    }

    #[allow(clippy::too_many_arguments)]
    pub fn insert_knowledge_proposal(
        &self,
        proposal_id: &str,
        tenant_id: &str,
        operation: &str,
        status: &str,
        base_knowledge_id: Option<&str>,
        proposed_payload: &Value,
        reason: &str,
        evidence_event_ids: &Value,
        expected_version: Option<i64>,
        created_at: &str,
        decided_at: Option<&str>,
        decided_by: Option<&str>,
        applied_knowledge_id: Option<&str>,
    ) -> Result<(), StoreError> {
        let conn = self.lock_conn();
        conn.execute(
            "INSERT OR REPLACE INTO knowledge_proposals(proposal_id, tenant_id, operation, status, base_knowledge_id, proposed_payload_json, reason, evidence_event_ids_json, expected_version, created_at, decided_at, decided_by, applied_knowledge_id) \
             VALUES(?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13)",
            params![
                proposal_id,
                tenant_id,
                operation,
                status,
                base_knowledge_id,
                serde_json::to_string(proposed_payload)?,
                reason,
                serde_json::to_string(evidence_event_ids)?,
                expected_version,
                created_at,
                decided_at,
                decided_by,
                applied_knowledge_id
            ],
        )?;
        Ok(())
    }

    #[allow(clippy::too_many_arguments)]
    fn proposal_from_row(
        &self,
        proposal_id: String,
        tenant_id: String,
        operation: String,
        status: String,
        base_knowledge_id: Option<String>,
        proposed_payload_json: String,
        reason: Option<String>,
        evidence_event_ids_json: String,
        expected_version: Option<i64>,
        created_at: String,
        decided_at: Option<String>,
        decided_by: Option<String>,
        applied_knowledge_id: Option<String>,
    ) -> Value {
        let proposed_payload = parse_json_column(&proposed_payload_json, json!({}));
        let evidence_event_ids = parse_json_column(&evidence_event_ids_json, json!([]));
        json!({
            "proposal_id": proposal_id,
            "tenant_id": tenant_id,
            "operation": operation,
            "status": status,
            "base_knowledge_id": base_knowledge_id,
            "proposed_payload": proposed_payload,
            "reason": reason.unwrap_or_default(),
            "evidence_event_ids": evidence_event_ids,
            "expected_version": expected_version,
            "created_at": created_at,
            "decided_at": decided_at,
            "decided_by": decided_by,
            "applied_knowledge_id": applied_knowledge_id,
        })
    }

    pub fn get_knowledge_proposal(&self, proposal_id: &str) -> Result<Option<Value>, StoreError> {
        let conn = self.lock_conn();
        let row = conn
            .query_row(
                "SELECT proposal_id, tenant_id, operation, status, base_knowledge_id, proposed_payload_json, reason, evidence_event_ids_json, expected_version, created_at, decided_at, decided_by, applied_knowledge_id \
                 FROM knowledge_proposals WHERE proposal_id=?1",
                params![proposal_id],
                |row| {
                    Ok((
                        row.get::<_, String>(0)?,
                        row.get::<_, String>(1)?,
                        row.get::<_, String>(2)?,
                        row.get::<_, String>(3)?,
                        row.get::<_, Option<String>>(4)?,
                        row.get::<_, String>(5)?,
                        row.get::<_, Option<String>>(6)?,
                        row.get::<_, String>(7)?,
                        row.get::<_, Option<i64>>(8)?,
                        row.get::<_, String>(9)?,
                        row.get::<_, Option<String>>(10)?,
                        row.get::<_, Option<String>>(11)?,
                        row.get::<_, Option<String>>(12)?,
                    ))
                },
            )
            .optional()?;
        Ok(row.map(|row| {
            self.proposal_from_row(
                row.0, row.1, row.2, row.3, row.4, row.5, row.6, row.7, row.8, row.9, row.10,
                row.11, row.12,
            )
        }))
    }

    pub fn list_knowledge_proposals(
        &self,
        status: Option<&str>,
        limit: usize,
    ) -> Result<Vec<Value>, StoreError> {
        let conn = self.lock_conn();
        let mut statement = conn.prepare(
            "SELECT proposal_id, tenant_id, operation, status, base_knowledge_id, proposed_payload_json, reason, evidence_event_ids_json, expected_version, created_at, decided_at, decided_by, applied_knowledge_id \
             FROM knowledge_proposals WHERE (?1 IS NULL OR status=?1) ORDER BY created_at DESC LIMIT ?2",
        )?;
        let rows = statement.query_map(params![status, normalize_limit(limit)], |row| {
            Ok((
                row.get::<_, String>(0)?,
                row.get::<_, String>(1)?,
                row.get::<_, String>(2)?,
                row.get::<_, String>(3)?,
                row.get::<_, Option<String>>(4)?,
                row.get::<_, String>(5)?,
                row.get::<_, Option<String>>(6)?,
                row.get::<_, String>(7)?,
                row.get::<_, Option<i64>>(8)?,
                row.get::<_, String>(9)?,
                row.get::<_, Option<String>>(10)?,
                row.get::<_, Option<String>>(11)?,
                row.get::<_, Option<String>>(12)?,
            ))
        })?;
        let mut items = Vec::new();
        for row in rows {
            let row = row?;
            items.push(self.proposal_from_row(
                row.0, row.1, row.2, row.3, row.4, row.5, row.6, row.7, row.8, row.9, row.10,
                row.11, row.12,
            ));
        }
        Ok(items)
    }

    pub fn update_knowledge_proposal_status(
        &self,
        proposal_id: &str,
        status: &str,
        decided_by: &str,
        applied_knowledge_id: Option<&str>,
    ) -> Result<Option<Value>, StoreError> {
        let conn = self.lock_conn();
        let changed = conn.execute(
            "UPDATE knowledge_proposals SET status=?2, decided_at=?3, decided_by=?4, applied_knowledge_id=COALESCE(?5, applied_knowledge_id) WHERE proposal_id=?1",
            params![proposal_id, status, now_rfc3339(), decided_by, applied_knowledge_id],
        )?;
        drop(conn);
        if changed == 0 {
            return Ok(None);
        }
        self.get_knowledge_proposal(proposal_id)
    }
}

const PASSWORD_HASH_ITERATIONS: u32 = 100_000;
const PASSWORD_SALT_BYTES: usize = 16;
const PASSWORD_HASH_BYTES: usize = 32;

fn hash_password(password: &str) -> Result<String, StoreError> {
    let mut salt = [0u8; PASSWORD_SALT_BYTES];
    SystemRandom::new()
        .fill(&mut salt)
        .map_err(|_| StoreError::Validation("failed to generate password salt".to_string()))?;
    let mut digest = [0u8; PASSWORD_HASH_BYTES];
    pbkdf2::derive(
        pbkdf2::PBKDF2_HMAC_SHA256,
        NonZeroU32::new(PASSWORD_HASH_ITERATIONS).expect("non-zero iterations"),
        &salt,
        password.as_bytes(),
        &mut digest,
    );
    Ok(format!(
        "pbkdf2-sha256${}${}${}",
        PASSWORD_HASH_ITERATIONS,
        base64::engine::general_purpose::STANDARD.encode(salt),
        base64::engine::general_purpose::STANDARD.encode(digest)
    ))
}

fn verify_password(password: &str, stored: &str) -> bool {
    let mut parts = stored.split('$');
    let (Some("pbkdf2-sha256"), Some(iterations), Some(salt), Some(expected)) =
        (parts.next(), parts.next(), parts.next(), parts.next())
    else {
        return false;
    };
    let Ok(iterations) = iterations.parse::<u32>() else {
        return false;
    };
    let Some(iterations) = NonZeroU32::new(iterations) else {
        return false;
    };
    let Ok(salt) = base64::engine::general_purpose::STANDARD.decode(salt) else {
        return false;
    };
    let Ok(expected) = base64::engine::general_purpose::STANDARD.decode(expected) else {
        return false;
    };
    pbkdf2::verify(
        pbkdf2::PBKDF2_HMAC_SHA256,
        iterations,
        &salt,
        password.as_bytes(),
        &expected,
    )
    .is_ok()
}

fn message_preview(message_type: Option<&str>, text: Option<&str>) -> String {
    let normalized = normalize_message_text(text.unwrap_or(""));
    let trimmed = normalized.trim();
    if !trimmed.is_empty() {
        let mut preview = trimmed.chars().take(80).collect::<String>();
        if trimmed.chars().count() > 80 {
            preview.push('…');
        }
        return preview;
    }
    match message_type.unwrap_or("") {
        "image" => "[图片]".to_string(),
        "file" => "[文件]".to_string(),
        "read" => "[已读]".to_string(),
        "sender" => "[系统消息]".to_string(),
        "internal" => "[系统消息]".to_string(),
        _ => String::new(),
    }
}

fn operator_alias_from_nick(raw: &str) -> Option<String> {
    let trimmed = raw.trim();
    let colon = trimmed.find([':', '：'])?;
    let base = trimmed[..colon].trim();
    let base = base.strip_prefix("cntaobao").unwrap_or(base).trim();
    if base.len() < 2 || base.len() > 64 || base.chars().any(char::is_whitespace) {
        return None;
    }
    Some(base.to_string())
}

fn operator_alias_from_payload(payload: &Value) -> Option<String> {
    let source = payload.get("source")?;
    for key in ["receiver_nick", "sender_nick"] {
        if let Some(raw) = source.get(key).and_then(Value::as_str) {
            if let Some(alias) = operator_alias_from_nick(raw) {
                return Some(alias);
            }
        }
    }
    None
}

fn apply_message_presentation(items: &mut [Value]) {
    let mut aliases: Vec<String> = Vec::new();
    for item in items.iter() {
        let Some(payload) = item.get("payload") else {
            continue;
        };
        if let Some(alias) = operator_alias_from_payload(payload) {
            if !aliases.iter().any(|existing| existing == &alias) {
                aliases.push(alias);
            }
        }
    }
    for item in items.iter_mut() {
        let text = item
            .get("text")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string();
        let display_text = normalize_message_text(&text);
        let raw_type = item
            .get("message_type")
            .and_then(Value::as_str)
            .unwrap_or("text")
            .to_string();
        let display_type = if raw_type.eq_ignore_ascii_case("read")
            || (raw_type.eq_ignore_ascii_case("text") && is_platform_notice(&display_text))
        {
            "internal".to_string()
        } else {
            raw_type
        };
        let current_actor = item
            .get("actor_type")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string();
        let actor_id = item
            .get("actor_id")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string();
        let platform_service = item
            .get("conversation_id")
            .and_then(Value::as_str)
            .is_some_and(is_platform_service_conversation)
            || is_platform_service_text(&display_text);
        let actor_type = if current_actor.eq_ignore_ascii_case("customer") && platform_service {
            "platform".to_string()
        } else if current_actor.eq_ignore_ascii_case("customer")
            && aliases
                .iter()
                .any(|alias| alias.eq_ignore_ascii_case(&actor_id))
        {
            "agent".to_string()
        } else {
            current_actor
        };
        if let Some(object) = item.as_object_mut() {
            object.insert("display_text".to_string(), json!(display_text));
            object.insert("message_type".to_string(), json!(display_type));
            object.insert("actor_type".to_string(), json!(actor_type));
        }
    }
}

fn query_customers(
    conn: &Connection,
    limit: usize,
    query: Option<&str>,
    exact: Option<&str>,
) -> Result<Vec<Value>, StoreError> {
    let filter = if exact.is_some() {
        "stats.customer_id = ?1"
    } else {
        "(?1 = '' OR stats.customer_id LIKE '%' || ?1 || '%' OR COALESCE(stats.buyer_id, '') LIKE '%' || ?1 || '%')"
    };
    let sql = format!(
        "WITH customer_sessions AS ( \
             SELECT s.session_id, s.conversation_id, s.shop_id, s.account_id, s.updated_at, s.buyer_id, \
                    CASE WHEN TRIM(COALESCE(s.buyer_id, '')) = '' THEN s.conversation_id ELSE TRIM(s.buyer_id) END AS customer_id, \
                    CASE \
                        WHEN s.conversation_id LIKE '%#11005@%' THEN 'platform' \
                        WHEN s.conversation_id LIKE '%@cntaobao%' \
                             AND s.conversation_id NOT LIKE '1000_VU_%' \
                             AND s.conversation_id NOT LIKE '1000_V%' THEN 'chat' \
                        WHEN s.conversation_id LIKE '1000_VU_%' OR s.conversation_id LIKE '1000_V%' THEN 'notice' \
                        WHEN instr(s.conversation_id, '_') > 0 THEN 'notice' \
                        WHEN EXISTS ( \
                            SELECT 1 FROM session_messages cm \
                            WHERE cm.session_id = s.session_id \
                              AND COALESCE(cm.message_type, '') IN ('text', 'image', 'file', '') \
                              AND (TRIM(COALESCE(cm.text, '')) != '' OR cm.attachments_json != '[]') \
                        ) THEN 'chat' \
                        ELSE 'notice' \
                    END AS session_kind \
             FROM sessions s \
         ), customer_stats AS ( \
             SELECT cs.customer_id, MAX(cs.buyer_id) AS buyer_id, \
                    COUNT(DISTINCT cs.session_id) AS session_count, \
                    COUNT(m.event_id) AS message_count, \
                    MAX(m.occurred_at) AS last_message_at, \
                    MAX(cs.updated_at) AS last_session_at, \
                    MAX(CASE WHEN cs.session_kind = 'chat' THEN 1 ELSE 0 END) AS is_chat, \
                    MAX(CASE WHEN cs.session_kind = 'platform' THEN 1 ELSE 0 END) AS is_platform \
             FROM customer_sessions cs \
             LEFT JOIN session_messages m ON m.session_id = cs.session_id \
               AND (TRIM(COALESCE(m.text, '')) != '' OR m.attachments_json != '[]') \
             WHERE cs.customer_id != '' AND cs.buyer_id IS NOT NULL AND TRIM(cs.buyer_id) != '' \
             GROUP BY cs.customer_id \
             HAVING COUNT(m.event_id) > 0 \
         ), latest_message AS ( \
             SELECT cs.customer_id, m.session_id, m.occurred_at, m.actor_type, m.message_type, m.text, \
                    ROW_NUMBER() OVER (PARTITION BY cs.customer_id ORDER BY \
                        CASE WHEN cs.session_kind = 'chat' AND COALESCE(m.message_type, '') IN ('internal', 'sender') THEN 1 ELSE 0 END, \
                        m.occurred_at DESC, m.event_id DESC) AS rn \
             FROM session_messages m JOIN customer_sessions cs ON cs.session_id = m.session_id \
             WHERE (TRIM(COALESCE(m.text, '')) != '' OR m.attachments_json != '[]') \
         ) \
         SELECT stats.customer_id, stats.buyer_id, stats.session_count, stats.message_count, \
                stats.last_message_at, stats.last_session_at, \
                lm.session_id, lm.actor_type, lm.message_type, lm.text, stats.is_chat, stats.is_platform \
         FROM customer_stats stats \
         LEFT JOIN latest_message lm ON lm.customer_id = stats.customer_id AND lm.rn = 1 \
         WHERE {filter} \
         ORDER BY COALESCE(stats.last_message_at, stats.last_session_at) DESC, stats.customer_id ASC \
         LIMIT ?2"
    );
    let mut statement = conn.prepare(&sql)?;
    let search = exact.or(query).unwrap_or("").trim();
    let rows = statement.query_map(params![search, normalize_limit(limit)], |row| {
        Ok((
            row.get::<_, String>(0)?,
            row.get::<_, Option<String>>(1)?,
            row.get::<_, i64>(2)?,
            row.get::<_, i64>(3)?,
            row.get::<_, Option<String>>(4)?,
            row.get::<_, Option<String>>(5)?,
            row.get::<_, Option<String>>(6)?,
            row.get::<_, Option<String>>(7)?,
            row.get::<_, Option<String>>(8)?,
            row.get::<_, Option<String>>(9)?,
            row.get::<_, i64>(10)?,
            row.get::<_, i64>(11)?,
        ))
    })?;
    let mut items = Vec::new();
    for row in rows {
        let (
            customer_id,
            buyer_id,
            session_count,
            message_count,
            last_message_at,
            last_session_at,
            last_session_id,
            last_actor_type,
            last_message_type,
            last_text,
            is_chat,
            is_platform,
        ) = row?;
        let kind = if is_platform > 0 {
            "platform"
        } else if is_chat > 0 {
            "chat"
        } else {
            "notice"
        };
        let display_name = buyer_id
            .clone()
            .filter(|value| !value.trim().is_empty())
            .unwrap_or_else(|| customer_id.clone());
        items.push(json!({
            "customer_id": customer_id,
            "buyer_id": buyer_id,
            "display_name": display_name,
            "kind": kind,
            "session_count": session_count.max(0),
            "message_count": message_count.max(0),
            "last_message_at": last_message_at,
            "last_session_at": last_session_at,
            "last_session_id": last_session_id,
            "last_message_preview": message_preview(last_message_type.as_deref(), last_text.as_deref()),
            "last_message_actor_type": last_actor_type,
            "last_message_type": last_message_type,
        }));
    }
    Ok(items)
}

fn session_from_row(row: &rusqlite::Row<'_>) -> rusqlite::Result<SessionRecord> {
    let product_ids_json: String = row.get(10)?;
    let negotiation_json: String = row.get(11)?;
    Ok(SessionRecord {
        session_id: row.get(0)?,
        session_key: row.get(1)?,
        platform: row.get(2)?,
        shop_id: row.get(3)?,
        account_id: row.get(4)?,
        conversation_id: row.get(5)?,
        state: row.get(6)?,
        revision: row.get::<_, i64>(7)?.max(0) as u64,
        latest_push_sequence: row.get::<_, i64>(8)?.max(0) as u64,
        buyer_id: row.get(9)?,
        product_ids: parse_json_column(&product_ids_json, json!([]))
            .as_array()
            .map(|items| {
                items
                    .iter()
                    .filter_map(Value::as_str)
                    .map(str::to_string)
                    .collect()
            })
            .unwrap_or_default(),
        negotiation: parse_json_column(&negotiation_json, json!({})).pipe_prior_state(),
        created_at: row.get(12)?,
        updated_at: row.get(13)?,
    })
}

trait PipePriorState {
    fn pipe_prior_state(self) -> PriorState;
}

impl PipePriorState for Value {
    fn pipe_prior_state(self) -> PriorState {
        serde_json::from_value(self).unwrap_or_default()
    }
}

fn session_by_id(conn: &Connection, session_id: &str) -> Result<Option<SessionRecord>, StoreError> {
    let row = conn
        .query_row(
            "SELECT session_id, session_key, platform, shop_id, account_id, conversation_id, state, \
                    revision, latest_push_sequence, buyer_id, product_ids_json, negotiation_json, created_at, updated_at \
             FROM sessions WHERE session_id = ?1",
            params![session_id],
            session_from_row,
        )
        .optional()?;
    Ok(row)
}

type OverlayRow = (
    i64,
    String,
    String,
    String,
    Option<String>,
    i64,
    String,
    Option<String>,
    String,
    Option<String>,
);

fn overlay_row(row: &rusqlite::Row<'_>) -> rusqlite::Result<OverlayRow> {
    Ok((
        row.get(0)?,
        row.get(1)?,
        row.get(2)?,
        row.get(3)?,
        row.get(4)?,
        row.get(5)?,
        row.get(6)?,
        row.get(7)?,
        row.get(8)?,
        row.get(9)?,
    ))
}

fn existing_event(conn: &Connection, event: &PlatformEvent) -> Result<Option<String>, StoreError> {
    let existing: Option<String> = conn
        .query_row(
            "SELECT event_id FROM platform_events WHERE event_id=?1 OR idempotency_key=?2 LIMIT 1",
            params![event.event_id, event.idempotency_key],
            |row| row.get(0),
        )
        .optional()?;
    Ok(existing)
}

fn duplicate_outcome(
    conn: &Connection,
    event: &PlatformEvent,
    existing_event_id: &str,
) -> Result<IngestOutcome, StoreError> {
    let row: Option<(Option<String>, Option<String>)> = conn
        .query_row(
            "SELECT session_id, session_key FROM platform_events WHERE event_id=?1",
            params![existing_event_id],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .optional()?;
    let (session_id, session_key) = row.unwrap_or((None, None));
    let revision = match &session_id {
        Some(session_id) => conn
            .query_row(
                "SELECT revision FROM sessions WHERE session_id=?1",
                params![session_id],
                |row| row.get::<_, i64>(0),
            )
            .optional()?
            .unwrap_or(0)
            .max(0) as u64,
        None => 0,
    };
    Ok(IngestOutcome {
        event_id: event.event_id.clone(),
        duplicate: true,
        session_id,
        session_key,
        revision,
        should_schedule: false,
        message_type: event.message_type.clone(),
        customer_text: None,
    })
}

fn upsert_fact(
    tx: &rusqlite::Transaction<'_>,
    session_id: &str,
    kind: &str,
    order_id: &str,
    payload: &Value,
    now: &str,
) -> Result<bool, StoreError> {
    let payload_json = serde_json::to_string(payload)?;
    let previous: Option<String> = tx
        .query_row(
            "SELECT payload_json FROM session_facts WHERE session_id=?1 AND kind=?2 AND order_id=?3",
            params![session_id, kind, order_id],
            |row| row.get(0),
        )
        .optional()?;
    if previous.as_deref() == Some(payload_json.as_str()) {
        return Ok(false);
    }
    tx.execute(
        "INSERT INTO session_facts(session_id, kind, order_id, payload_json, updated_at) \
         VALUES(?1, ?2, ?3, ?4, ?5) \
         ON CONFLICT(session_id, kind, order_id) DO UPDATE SET payload_json=excluded.payload_json, updated_at=excluded.updated_at",
        params![session_id, kind, order_id, payload_json, now],
    )?;
    Ok(true)
}

fn merge_product_ids(
    existing_json: &str,
    incoming: &[String],
) -> Result<(Vec<String>, bool), StoreError> {
    let mut merged: Vec<String> = parse_json_column(existing_json, json!([]))
        .as_array()
        .map(|items| {
            items
                .iter()
                .filter_map(Value::as_str)
                .map(str::to_string)
                .collect()
        })
        .unwrap_or_default();
    let before = merged.len();
    for id in incoming {
        let trimmed = id.trim();
        if !trimmed.is_empty() && !merged.iter().any(|existing| existing == trimmed) {
            merged.push(trimmed.to_string());
        }
    }
    let changed = merged.len() != before;
    Ok((merged, changed))
}

fn ingest_one(
    conn: &mut Connection,
    event: &PlatformEvent,
    identity: &CanonicalIdentity,
) -> Result<IngestOutcome, StoreError> {
    let tx = conn.transaction()?;
    let now = now_rfc3339();
    let session_key = identity.session_key();
    let existing_session: Option<(String, i64, i64, String, String, String)> = tx
        .query_row(
            "SELECT session_id, revision, latest_push_sequence, product_ids_json, buyer_id, updated_at \
             FROM sessions WHERE platform=?1 AND shop_id=?2 AND account_id=?3 AND conversation_id=?4",
            params![
                identity.platform,
                identity.shop_id,
                identity.account_id,
                identity.conversation_id
            ],
            |row| {
                Ok((
                    row.get(0)?,
                    row.get(1)?,
                    row.get(2)?,
                    row.get(3)?,
                    row.get::<_, Option<String>>(4)?.unwrap_or_default(),
                    row.get(5)?,
                ))
            },
        )
        .optional()?;
    let (session_id, old_revision, product_ids_json, old_updated_at) = match existing_session {
        Some((session_id, revision, _push_sequence, product_ids_json, _buyer_id, updated_at)) => {
            (session_id, revision, product_ids_json, updated_at)
        }
        None => {
            let session_id = new_id("sess");
            tx.execute(
                "INSERT INTO sessions(session_id, session_key, platform, shop_id, account_id, conversation_id, state, revision, latest_push_sequence, buyer_id, product_ids_json, negotiation_json, created_at, updated_at) \
                 VALUES(?1, ?2, ?3, ?4, ?5, ?6, 'active', 0, 0, ?7, '[]', '{}', ?8, ?8)",
                params![
                    session_id,
                    session_key,
                    identity.platform,
                    identity.shop_id,
                    identity.account_id,
                    identity.conversation_id,
                    event.payload.buyer_id,
                    now
                ],
            )?;
            (session_id, 0, "[]".to_string(), now.clone())
        }
    };
    let new_revision = (old_revision.max(0) as u64) + 1;
    let is_message = event.message_type == "platform.message.created";
    let operator = event.is_operator_message();
    let mut should_schedule = false;
    let mut customer_text: Option<String> = None;
    let mut fact_changed = false;
    let mut product_ids_update: Option<Vec<String>> = None;
    let mut buyer_id_update: Option<String> = event.payload.buyer_id.clone();

    if is_message {
        let message = event.payload.message.as_ref();
        let raw_text = message.map(|value| value.text.clone()).unwrap_or_default();
        let text = normalize_message_text(&raw_text);
        let mut message_kind = message
            .map(|value| value.message_type.clone())
            .filter(|value| !value.is_empty())
            .unwrap_or_else(|| "text".to_string());
        if (message_kind.eq_ignore_ascii_case("read") && !text.trim().is_empty())
            || (message_kind.eq_ignore_ascii_case("text") && is_platform_notice(&text))
        {
            message_kind = "internal".to_string();
        }
        let message_kind_lower = message_kind.to_ascii_lowercase();
        let source_message_id = message
            .map(|value| value.source_message_id.clone())
            .filter(|value| !value.is_empty())
            .unwrap_or_else(|| event.idempotency_key.clone());
        let mut actor_type = if operator {
            "agent".to_string()
        } else {
            event
                .payload
                .actor
                .as_ref()
                .map(|actor| actor.actor_type.trim().to_lowercase())
                .filter(|value| !value.is_empty())
                .unwrap_or_else(|| "customer".to_string())
        };
        if actor_type == "customer"
            && (is_platform_service_conversation(&identity.conversation_id)
                || is_platform_service_text(&text))
        {
            actor_type = "platform".to_string();
        }
        let actor_id = event
            .payload
            .actor
            .as_ref()
            .map(|actor| actor.id.clone())
            .filter(|value| !value.is_empty())
            .or_else(|| {
                if operator {
                    Some(identity.account_id.clone())
                } else {
                    event.payload.buyer_id.clone()
                }
            });
        let attachments = message
            .and_then(|value| value.attachments.clone())
            .unwrap_or_default();
        let store_message = !text.trim().is_empty() || !attachments.is_empty();
        if store_message {
            let stored_payload = if actor_type == "platform" {
                let mut payload = event.payload.clone();
                if let Some(actor) = payload.actor.as_mut() {
                    actor.actor_type = "platform".to_string();
                }
                if let Some(source) = payload.source.as_mut().and_then(Value::as_object_mut) {
                    source.insert("platform_service".to_string(), json!(true));
                    source.insert(
                        "platform_marker".to_string(),
                        json!(
                            if is_platform_service_conversation(&identity.conversation_id) {
                                "conversation_domain:11005"
                            } else {
                                "text:official_customer_service"
                            }
                        ),
                    );
                }
                serde_json::to_string(&payload)?
            } else {
                serde_json::to_string(&event.payload)?
            };
            tx.execute(
                "INSERT INTO session_messages(event_id, session_id, source_message_id, occurred_at, actor_type, actor_id, message_type, text, attachments_json, payload_json, trace_id, created_at) \
                 VALUES(?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12)",
                params![
                    event.event_id,
                    session_id,
                    source_message_id,
                    event.occurred_at,
                    actor_type,
                    actor_id,
                    message_kind,
                    text,
                    serde_json::to_string(&attachments)?,
                    stored_payload,
                    event.trace_id,
                    now
                ],
            )?;
            let is_notice = matches!(
                message_kind_lower.as_str(),
                "read" | "sender" | "internal" | "system"
            );
            if actor_type == "customer" && !is_notice && !text.trim().is_empty() {
                should_schedule = true;
                customer_text = Some(text);
            }
        }
    } else {
        match event.message_type.as_str() {
            "platform.order.updated" => {
                if let Some(order) = &event.payload.order {
                    let value = serde_json::to_value(order)?;
                    fact_changed =
                        upsert_fact(&tx, &session_id, "order", &order.order_id, &value, &now)?;
                    let mut ids = order.product_ids.clone();
                    for item in &order.items {
                        if !item.product_id.trim().is_empty() {
                            ids.push(item.product_id.clone());
                        }
                    }
                    if !ids.is_empty() {
                        product_ids_update = Some(ids);
                    }
                }
            }
            "platform.logistics.updated" => {
                if let Some(logistics) = &event.payload.logistics {
                    let value = serde_json::to_value(logistics)?;
                    fact_changed = upsert_fact(
                        &tx,
                        &session_id,
                        "logistics",
                        &logistics.order_id,
                        &value,
                        &now,
                    )?;
                }
            }
            "platform.customer.updated" => {
                let profile = event
                    .payload
                    .customer_profile
                    .as_ref()
                    .map(serde_json::to_value)
                    .transpose()?
                    .unwrap_or_else(|| json!({}));
                fact_changed =
                    upsert_fact(&tx, &session_id, "customer_profile", "", &profile, &now)?;
            }
            "platform.attachment.created" => {
                let value = event
                    .payload
                    .source
                    .clone()
                    .or_else(|| {
                        event
                            .payload
                            .message
                            .as_ref()
                            .map(|m| json!({"attachments": m.attachments}))
                    })
                    .unwrap_or_else(|| json!({}));
                fact_changed = upsert_fact(
                    &tx,
                    &session_id,
                    "attachment",
                    &event.event_id,
                    &value,
                    &now,
                )?;
            }
            _ => {}
        }
        if fact_changed {
            let message_count: i64 = tx.query_row(
                "SELECT COUNT(*) FROM session_messages WHERE session_id=?1",
                params![session_id],
                |row| row.get(0),
            )?;
            should_schedule = message_count > 0;
        }
    }

    let mut updated_product_ids = product_ids_json;
    let mut products_changed = false;
    if let Some(incoming) = product_ids_update {
        let (merged, changed) = merge_product_ids(&updated_product_ids, &incoming)?;
        if changed {
            updated_product_ids = serde_json::to_string(&merged)?;
            products_changed = true;
        }
    }
    let _ = products_changed;
    if let Some(buyer_id) = buyer_id_update.take() {
        let incoming = buyer_id.trim();
        if !incoming.is_empty() {
            let current: Option<String> = tx
                .query_row(
                    "SELECT buyer_id FROM sessions WHERE session_id=?1",
                    params![session_id],
                    |row| row.get(0),
                )
                .optional()?;
            let current = current.unwrap_or_default();
            let current = current.trim();
            let incoming_numeric = incoming.chars().all(|character| character.is_ascii_digit());
            if current.is_empty() || (!incoming_numeric && !current.eq_ignore_ascii_case(incoming))
            {
                tx.execute(
                    "UPDATE sessions SET buyer_id=?2 WHERE session_id=?1",
                    params![session_id, incoming],
                )?;
            }
        }
    }
    tx.execute(
        "UPDATE sessions SET revision=?2, updated_at=?3, product_ids_json=?4 WHERE session_id=?1",
        params![session_id, new_revision as i64, now, updated_product_ids],
    )?;
    let _ = old_updated_at;
    tx.execute(
        "INSERT INTO platform_events(event_id, idempotency_key, message_type, producer, producer_instance, occurred_at, sequence, session_id, session_key, payload_json, status, received_at) \
         VALUES(?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, 'accepted', ?11)",
        params![
            event.event_id,
            event.idempotency_key,
            event.message_type,
            event.producer,
            event.producer_instance,
            event.occurred_at,
            event.sequence as i64,
            session_id,
            session_key,
            serde_json::to_string(event)?,
            now
        ],
    )?;
    tx.commit()?;
    Ok(IngestOutcome {
        event_id: event.event_id.clone(),
        duplicate: false,
        session_id: Some(session_id),
        session_key: Some(session_key),
        revision: new_revision,
        should_schedule,
        message_type: event.message_type.clone(),
        customer_text,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn message_presentation_normalizes_cards_and_operator_direction() {
        let mut items = vec![
            json!({
                "event_id": "e1",
                "actor_type": "customer",
                "actor_id": "王恒tttttytttyyyhu",
                "message_type": "text",
                "text": r#"{\"cnName\":\"买家已付款\",\"content\":[\"买家ID: 王恒\",\"金额: 1�Jwangx://x\"]}"#,
                "payload": {"source": {"receiver_nick": "cntaobao谢罗123456789:七月"}},
            }),
            json!({
                "event_id": "e2",
                "actor_type": "customer",
                "actor_id": "谢罗123456789",
                "message_type": "text",
                "text": "大部分市区县城里都是包送货安装的",
                "payload": {"source": {"receiver_nick": "cntaobao王恒tttttytttyyyhu"}},
            }),
            json!({
                "event_id": "e3",
                "actor_type": "customer",
                "actor_id": "王恒tttttytttyyyhu",
                "message_type": "text",
                "text": "买家正在向您提出退换货、催派件、修改收件信息、核实物流状态等要求，若因您未经用户授权擅自将消费者个人信息复制到公开群组上导致数据泄露事件发生，您将因此承担数据泄露的法律责任，平台也有权追究您的责任！",
                "payload": {"source": {"receiver_nick": "cntaobao谢罗123456789"}},
            }),
            json!({
                "event_id": "e4",
                "actor_type": "customer",
                "actor_id": "王恒tttttytttyyyhu",
                "message_type": "read",
                "text": "产业带",
                "payload": {"source": {"receiver_nick": "cntaobao谢罗123456789"}},
            }),
        ];

        apply_message_presentation(&mut items);

        assert!(items[0]["display_text"]
            .as_str()
            .unwrap()
            .starts_with("[买家已付款]"));
        assert!(!items[0]["display_text"]
            .as_str()
            .unwrap()
            .contains("wangx://"));
        assert_eq!(items[1]["actor_type"], json!("agent"));
        assert_eq!(items[2]["message_type"], json!("internal"));
        assert_eq!(items[3]["message_type"], json!("internal"));
        assert_eq!(items[3]["display_text"], json!("产业带"));
    }

    #[test]
    fn legacy_repair_fixes_operator_buyer_and_internal_notice() {
        let mut conn = Connection::open_in_memory().expect("memory db");
        conn.execute_batch(
            "CREATE TABLE sessions(session_id TEXT PRIMARY KEY, buyer_id TEXT, conversation_id TEXT);
             CREATE TABLE session_messages(
                 event_id TEXT PRIMARY KEY, session_id TEXT, actor_type TEXT, actor_id TEXT,
                 message_type TEXT, text TEXT, payload_json TEXT
             );",
        )
        .expect("schema");
        conn.execute(
            "INSERT INTO sessions(session_id, buyer_id, conversation_id) VALUES ('s1', '谢罗123456789', '57633953.1-3074455331.1#11001@cntaobao')",
            [],
        )
        .expect("session");
        let rows = [
            (
                "e1",
                "customer",
                "王恒tttttytttyyyhu",
                "text",
                "哪种床垫严丝合缝",
                r#"{"source":{"receiver_nick":"cntaobao谢罗123456789:七月"}}"#,
            ),
            (
                "e2",
                "customer",
                "谢罗123456789",
                "text",
                "箱框结构的床是有2个抽屉储物功能的",
                r#"{"source":{"receiver_nick":"cntaobao王恒tttttytttyyyhu"}}"#,
            ),
            (
                "e3",
                "customer",
                "王恒tttttytttyyyhu",
                "text",
                "买家正在向您提出退换货、催派件、修改收件信息、核实物流状态等要求，若因您未经用户授权擅自将消费者个人信息复制到公开群组上导致数据泄露事件发生，您将因此承担数据泄露的法律责任，平台也有权追究您的责任！",
                r#"{"source":{"receiver_nick":"cntaobao谢罗123456789"}}"#,
            ),
        ];
        for (event_id, actor_type, actor_id, message_type, text, payload) in rows {
            conn.execute(
                "INSERT INTO session_messages VALUES (?1,'s1',?2,?3,?4,?5,?6)",
                params![event_id, actor_type, actor_id, message_type, text, payload],
            )
            .expect("message");
        }

        conn.execute(
            "INSERT INTO sessions(session_id, buyer_id, conversation_id) VALUES ('s2', '徐栖鹤', '2221905107656.1-2216377197480.2#11005@cntaobao')",
            [],
        )
        .expect("platform session");
        conn.execute(
            "INSERT INTO session_messages VALUES ('e4','s2','customer','徐栖鹤','text','官方客服与您协商，请立即跟进','{}')",
            [],
        )
        .expect("platform conversation message");
        conn.execute(
            "INSERT INTO session_messages VALUES ('e5','s1','customer','王恒tttttytttyyyhu','text','亲爱的商家您好，这边是淘宝平台官方客服','{}')",
            [],
        )
        .expect("platform text message");

        repair_legacy_messages(&mut conn).expect("repair");

        let buyer: String = conn
            .query_row(
                "SELECT buyer_id FROM sessions WHERE session_id='s1'",
                [],
                |row| row.get(0),
            )
            .expect("buyer");
        assert_eq!(buyer, "王恒tttttytttyyyhu");
        let e2_actor: String = conn
            .query_row(
                "SELECT actor_type FROM session_messages WHERE event_id='e2'",
                [],
                |row| row.get(0),
            )
            .expect("actor");
        assert_eq!(e2_actor, "agent");
        let e3_type: String = conn
            .query_row(
                "SELECT message_type FROM session_messages WHERE event_id='e3'",
                [],
                |row| row.get(0),
            )
            .expect("type");
        assert_eq!(e3_type, "internal");
        for event_id in ["e4", "e5"] {
            let actor: String = conn
                .query_row(
                    "SELECT actor_type FROM session_messages WHERE event_id=?1",
                    params![event_id],
                    |row| row.get(0),
                )
                .expect("platform actor");
            assert_eq!(actor, "platform", "{event_id}");
        }
        let version: i64 = conn
            .query_row("PRAGMA user_version", [], |row| row.get(0))
            .expect("version");
        assert_eq!(version, 2);
    }

    #[test]
    fn platform_service_messages_are_stored_as_platform_and_not_scheduled() {
        use csagent_proto::{Actor, MessageContent, PlatformEventPayload};

        let store = SqliteStore::open_in_memory().expect("store");
        let event = PlatformEvent {
            schema_version: csagent_proto::PROTOCOL_VERSION.to_string(),
            event_id: "qn-platform-1".to_string(),
            message_type: "platform.message.created".to_string(),
            producer: "csagent-native-collector".to_string(),
            producer_instance: "vm-1".to_string(),
            trace_id: None,
            causation_id: None,
            occurred_at: "2027-01-02T09:53:00.000Z".to_string(),
            sent_at: "2027-01-02T09:53:00.000Z".to_string(),
            sequence: 1_794_704_327_469,
            idempotency_key: "qn-platform-1".to_string(),
            payload: PlatformEventPayload {
                platform: "taobao".to_string(),
                shop_id: "391610546".to_string(),
                account_id: Some("ZhangYue".to_string()),
                buyer_id: Some("徐栖鹤".to_string()),
                customer_profile: None,
                conversation_id: Some("2221905107656.1-2216377197480.2#11005@cntaobao".to_string()),
                actor: Some(Actor {
                    actor_type: "customer".to_string(),
                    id: "徐栖鹤".to_string(),
                }),
                message: Some(MessageContent {
                    source_message_id: "4470292339183.PNM".to_string(),
                    message_type: "text".to_string(),
                    text: "亲爱的商家您好，这边是淘宝平台官方客服".to_string(),
                    attachments: None,
                }),
                order: None,
                logistics: None,
                source: Some(json!({"detection_source": "memory_msgpack"})),
            },
        };

        let outcome = store.ingest_single(&event).expect("ingest");
        assert!(!outcome.should_schedule);
        let messages = store
            .list_customer_messages("徐栖鹤", None, 10)
            .expect("messages");
        assert_eq!(messages.len(), 1);
        assert_eq!(messages[0]["actor_type"], json!("platform"));
        assert_eq!(messages[0]["payload"]["actor"]["type"], json!("platform"));
        assert_eq!(
            messages[0]["payload"]["source"]["platform_marker"],
            json!("conversation_domain:11005")
        );
        let customers = store.list_customers(10, None).expect("customers");
        assert_eq!(customers.len(), 1);
        assert_eq!(customers[0]["customer_id"], json!("徐栖鹤"));
        assert_eq!(customers[0]["kind"], json!("platform"));
    }
}
