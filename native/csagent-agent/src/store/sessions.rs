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
            add_candidates(
                &mut candidates,
                find_candidate(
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
                )?,
            );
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
                add_candidates(&mut candidates, Some(candidate));
            }
        }

        // The agent's configured shop id can be a placeholder (for example
        // `unknown-shop`) while ingested events carry the real shop id, and a
        // stale empty session under the placeholder shop must not shadow the
        // real one. Also consider the same conversation across shops.
        if let (Some(conversation_id), Some(account_id)) = (
            request.conversation_id.as_deref(),
            request.account_id.as_deref(),
        ) {
            add_candidates(
                &mut candidates,
                find_candidate(
                    &connection,
                    "platform = ?1 AND conversation_id = ?2 AND account_id = ?3",
                    params![request.platform, conversation_id, account_id],
                    &["conversation_id_cross_shop"],
                    0.9,
                )?,
            );
        }
        if let Some(conversation_id) = request.conversation_id.as_deref() {
            add_candidates(
                &mut candidates,
                find_candidate(
                    &connection,
                    "platform = ?1 AND conversation_id = ?2",
                    params![request.platform, conversation_id],
                    &["conversation_id_cross_shop"],
                    0.85,
                )?,
            );
        }

        // Sessions holding actual conversation content (non-empty buyer/agent
        // texts or pushes) win over empty shadows of the same conversation.
        let has_content = |session_id: &str| -> bool {
            connection
                .query_row(
                    "SELECT (EXISTS (SELECT 1 FROM messages WHERE session_id = ?1 AND TRIM(text) <> '')) \
                     OR (EXISTS (SELECT 1 FROM overlay_pushes WHERE session_id = ?1))",
                    params![session_id],
                    |row| row.get::<_, i64>(0),
                )
                .unwrap_or(0)
                == 1
        };

        // When several shop-scoped rows describe the same logical
        // conversation, follow the one with the most recent activity: the
        // configured shop id can be a placeholder, and an exact match on it
        // must not pin focus to a stale shadow of the live conversation.
        let latest_activity = |session_id: &str| -> String {
            connection
                .query_row(
                    "SELECT COALESCE(MAX(ts), '') FROM (\
                     SELECT occurred_at AS ts FROM messages \
                     WHERE session_id = ?1 AND TRIM(text) <> '' \
                     UNION ALL \
                     SELECT created_at AS ts FROM overlay_pushes WHERE session_id = ?1)",
                    params![session_id],
                    |row| row.get::<_, String>(0),
                )
                .unwrap_or_default()
        };

        let mut pool: Vec<(&FocusCandidate, String)> = candidates
            .iter()
            .filter(|candidate| has_content(&candidate.session_id))
            .map(|candidate| (candidate, latest_activity(&candidate.session_id)))
            .collect();
        if pool.is_empty() {
            pool = candidates.iter().map(|c| (c, String::new())).collect();
        }
        pool.sort_by(|(left, left_activity), (right, right_activity)| {
            right_activity
                .cmp(left_activity)
                .then(
                    right
                        .confidence
                        .partial_cmp(&left.confidence)
                        .unwrap_or(std::cmp::Ordering::Equal),
                )
                .then(right.latest_push_sequence.cmp(&left.latest_push_sequence))
        });

        // Candidates for one conversation under several shop ids are the same
        // logical conversation; only distinct conversations stay ambiguous.
        let chosen = match pool.first() {
            Some((best, _)) => {
                let conversations: std::collections::HashSet<Option<&str>> = pool
                    .iter()
                    .map(|(c, _)| c.conversation_id.as_deref())
                    .collect();
                let matched = conversations.len() == 1;
                (
                    matched,
                    matched.then(|| best.session_id.clone()),
                    matched.then(|| best.session_key.clone()),
                    if matched {
                        best.latest_push_sequence
                    } else {
                        0
                    },
                    if matched { best.confidence } else { 0.0 },
                    if matched {
                        best.match_reason.clone()
                    } else {
                        Vec::new()
                    },
                )
            }
            None => (false, None, None, 0, 0.0, Vec::new()),
        };
        Ok(FocusResolveResponse {
            matched: chosen.0,
            session_id: chosen.1,
            session_key: chosen.2,
            latest_push_sequence: chosen.3,
            confidence: chosen.4,
            match_reason: chosen.5,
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
        "SELECT session_id, session_key, account_id, conversation_id, state, latest_push_sequence FROM sessions \
         WHERE {where_clause} ORDER BY latest_push_sequence DESC, created_at DESC LIMIT 1"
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
