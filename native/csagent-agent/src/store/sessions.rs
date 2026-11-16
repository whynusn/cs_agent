//! Session/message queries and focus resolution over the canonical store.

use csagent_proto::{FocusCandidate, FocusResolveRequest, FocusResolveResponse};
use rusqlite::{params, Connection, OptionalExtension};
use serde_json::{json, Value};

use super::Store;
use super::StoreError;

impl Store {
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
