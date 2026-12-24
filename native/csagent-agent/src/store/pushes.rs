//! Overlay push cache: read paths plus the T5 server-push upsert.
//!
//! Two producers share `overlay_pushes` with separate sequence namespaces:
//! local placeholder drafts (`origin = 'local'`, `session_id = sess_*`) and
//! server T5 decision pushes (`origin = 'server'`, `sequence = revision`).
//! Display selection and server sequence cursors must never compare across
//! these two sequence namespaces as if they were one counter.

use csagent_proto::{now_plus_seconds, now_rfc3339};
use rusqlite::{params, OptionalExtension};
use serde_json::Value;

use super::Store;
use super::StoreError;

impl Store {
    /// Return the best push belonging to one focused session.
    ///
    /// Preference order is newest `context_revision` first, and for the same
    /// context revision a real server LLM push beats a local placeholder draft.
    pub fn latest_push_for_session(&self, session_key: &str) -> Result<Option<Value>, StoreError> {
        let connection = self.connection.lock().expect("sqlite mutex poisoned");
        let mut statement = connection.prepare(
            "SELECT payload_json, origin, sequence FROM overlay_pushes \
             WHERE session_key = ?1 ORDER BY created_at DESC, rowid DESC LIMIT 64",
        )?;
        let rows = statement.query_map(params![session_key], |row| {
            Ok((
                row.get::<_, String>(0)?,
                row.get::<_, String>(1)?,
                row.get::<_, i64>(2)?,
            ))
        })?;
        let now = now_rfc3339();
        let mut candidates: Vec<(Value, (u64, u8, i64), bool)> = Vec::new();
        for row in rows {
            let (payload_json, origin, sequence) = row?;
            let payload: Value = serde_json::from_str(&payload_json)?;
            let is_server = origin == "server";
            // Server pushes carry a short delivery TTL; do not hide an already
            // delivered server draft on refocus just because that TTL elapsed.
            let expired_local = !is_server && local_placeholder_expired(&payload, &now);
            let rank = (
                push_context_revision(&payload, sequence),
                u8::from(is_server),
                sequence,
            );
            candidates.push((payload, rank, expired_local));
        }
        let best_active = candidates
            .iter()
            .filter(|(_, _, expired_local)| !expired_local)
            .max_by_key(|(_, rank, _)| *rank)
            .map(|(payload, _, _)| payload.clone());
        if best_active.is_some() {
            return Ok(best_active);
        }
        Ok(candidates
            .into_iter()
            .max_by_key(|(_, rank, _)| *rank)
            .map(|(payload, _, _)| payload))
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

    /// Upsert a decision push received over the T5 websocket into the local
    /// cache.  Returns `true` when the cache changed, `false` when the frame was
    /// a duplicate, an out-of-order server replay or older than the current
    /// local buyer turn.
    pub fn upsert_push_value(&self, push: &Value) -> Result<bool, StoreError> {
        let Some(push_id) = push.get("push_id").and_then(Value::as_str) else {
            return Ok(false);
        };
        let session_key = push
            .get("session_key")
            .and_then(Value::as_str)
            .unwrap_or_default();
        let session_id = push
            .get("session_id")
            .and_then(Value::as_str)
            .unwrap_or_default();
        let sequence = push.get("sequence").and_then(Value::as_i64).unwrap_or(0);
        let expires_at = push
            .get("expires_at")
            .and_then(Value::as_str)
            .map(str::to_string)
            .unwrap_or_else(|| now_plus_seconds(900));
        let replace_key = push
            .get("replace_key")
            .and_then(Value::as_str)
            .map(str::to_string)
            .unwrap_or_else(|| push_id.to_string());
        let incoming_revision = push_context_revision(push, sequence) as i64;

        let connection = self.connection.lock().expect("sqlite mutex poisoned");
        let exists: Option<i64> = connection
            .query_row(
                "SELECT 1 FROM overlay_pushes WHERE push_id = ?1",
                params![push_id],
                |row| row.get(0),
            )
            .optional()?;
        if exists.is_some() {
            return Ok(false);
        }

        // Server sequences are only comparable within the same server session.
        // Local placeholder pushes never raise this cursor.
        let max_server_sequence: Option<i64> = connection
            .query_row(
                "SELECT MAX(sequence) FROM overlay_pushes \
                 WHERE origin = 'server' AND session_id = ?1 AND session_key = ?2",
                params![session_id, session_key],
                |row| row.get(0),
            )
            .optional()?
            .flatten();
        if sequence <= max_server_sequence.unwrap_or(0) {
            return Ok(false);
        }

        // Compare by session context revision so a late answer for an older
        // question cannot overwrite the placeholder of a newer buyer message.
        let mut local_statement = connection.prepare(
            "SELECT push_id, sequence, payload_json FROM overlay_pushes \
             WHERE origin = 'local' AND session_key = ?1",
        )?;
        let local_rows: Vec<(String, i64, String)> = local_statement
            .query_map(params![session_key], |row| {
                Ok((
                    row.get::<_, String>(0)?,
                    row.get::<_, i64>(1)?,
                    row.get::<_, String>(2)?,
                ))
            })?
            .collect::<Result<Vec<_>, _>>()?;
        let mut superseded_local_ids = Vec::new();
        for (local_push_id, local_sequence, payload_json) in local_rows {
            let local_payload: Value = serde_json::from_str(&payload_json)?;
            let local_revision = push_context_revision(&local_payload, local_sequence) as i64;
            if local_revision > incoming_revision {
                return Ok(false);
            }
            superseded_local_ids.push(local_push_id);
        }

        for local_push_id in &superseded_local_ids {
            connection.execute(
                "DELETE FROM overlay_pushes WHERE push_id = ?1",
                params![local_push_id],
            )?;
        }
        connection.execute(
            "DELETE FROM overlay_pushes \
             WHERE session_key = ?1 AND origin = 'server' AND replace_key = ?2",
            params![session_key, replace_key],
        )?;

        let mut stored = push.clone();
        if let Some(object) = stored.as_object_mut() {
            object.insert("expires_at".to_string(), Value::String(expires_at.clone()));
            object.insert(
                "replace_key".to_string(),
                Value::String(replace_key.clone()),
            );
        }
        connection.execute(
            "INSERT INTO overlay_pushes(push_id, session_id, session_key, sequence, expires_at, replace_key, payload_json, created_at, origin) \
             VALUES(?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, 'server')",
            params![
                push_id,
                session_id,
                session_key,
                sequence,
                expires_at,
                replace_key,
                serde_json::to_string(&stored)?,
                now_rfc3339()
            ],
        )?;
        let cursor = push
            .get("cursor")
            .and_then(Value::as_u64)
            .unwrap_or_else(|| connection.last_insert_rowid().max(0) as u64);
        update_cursor_locked(&connection, cursor)?;
        Ok(true)
    }

    /// Highest global server push cursor observed from upstream, monotonic.
    pub fn last_push_cursor(&self) -> u64 {
        let connection = self.connection.lock().expect("sqlite mutex poisoned");
        let value: Option<String> = connection
            .query_row(
                "SELECT value FROM relay_meta WHERE key = 'last_push_cursor'",
                [],
                |row| row.get(0),
            )
            .optional()
            .ok()
            .flatten();
        value.and_then(|raw| raw.parse::<u64>().ok()).unwrap_or(0)
    }

    /// Persist the high-water upstream cursor; older or duplicate values are ignored.
    pub fn advance_push_cursor(&self, cursor: u64) -> Result<bool, StoreError> {
        let connection = self.connection.lock().expect("sqlite mutex poisoned");
        update_cursor_locked(&connection, cursor)
    }

    /// Highest stored server push sequence, globally or for one session.
    ///
    /// Local placeholder sequences belong to a different namespace and are
    /// excluded so T5 reconnect cursors match the server's sequence space.
    pub fn max_push_sequence(&self, session_key: Option<&str>) -> u64 {
        let connection = self.connection.lock().expect("sqlite mutex poisoned");
        let value: Option<Option<i64>> = if let Some(session_key) = session_key {
            connection
                .query_row(
                    "SELECT MAX(sequence) FROM overlay_pushes WHERE session_key = ?1 AND origin = 'server'",
                    params![session_key],
                    |row| row.get(0),
                )
                .optional()
                .ok()
                .flatten()
        } else {
            connection
                .query_row(
                    "SELECT MAX(sequence) FROM overlay_pushes WHERE origin = 'server'",
                    [],
                    |row| row.get(0),
                )
                .optional()
                .ok()
                .flatten()
        };
        value.flatten().unwrap_or(0).max(0) as u64
    }
}

fn push_context_revision(payload: &Value, sequence: i64) -> u64 {
    payload
        .get("decision")
        .and_then(|decision| decision.get("context_revision"))
        .and_then(Value::as_u64)
        .unwrap_or_else(|| sequence.max(0) as u64)
}

fn update_cursor_locked(
    connection: &rusqlite::Connection,
    cursor: u64,
) -> Result<bool, StoreError> {
    let current: Option<String> = connection
        .query_row(
            "SELECT value FROM relay_meta WHERE key = 'last_push_cursor'",
            [],
            |row| row.get(0),
        )
        .optional()?;
    let current = current.and_then(|raw| raw.parse::<u64>().ok()).unwrap_or(0);
    if cursor <= current {
        return Ok(false);
    }
    connection.execute(
        "INSERT INTO relay_meta(key, value) VALUES('last_push_cursor', ?1) \
         ON CONFLICT(key) DO UPDATE SET value = excluded.value",
        params![cursor.to_string()],
    )?;
    Ok(true)
}

fn local_placeholder_expired(payload: &Value, now: &str) -> bool {
    payload
        .get("expires_at")
        .and_then(Value::as_str)
        // Local expires_at and now both use unix_to_rfc3339 UTC second precision.
        .is_some_and(|expires_at| expires_at <= now)
}
