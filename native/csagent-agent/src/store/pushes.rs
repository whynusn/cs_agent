//! Overlay push cache: read paths plus the T5 server-push upsert.

use csagent_proto::now_plus_seconds;
use rusqlite::{params, OptionalExtension};
use serde_json::Value;

use super::Store;
use super::StoreError;

impl Store {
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

    /// Upsert a decision push received over the T5 websocket into the local
    /// cache.  Returns `true` when the row was inserted, `false` when it was
    /// skipped as a duplicate or out-of-order replay.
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
        let max_sequence: Option<i64> = connection
            .query_row(
                "SELECT MAX(sequence) FROM overlay_pushes WHERE session_key = ?1",
                params![session_key],
                |row| row.get(0),
            )
            .optional()?
            .flatten();
        if sequence <= max_sequence.unwrap_or(0) {
            return Ok(false);
        }
        connection.execute(
            "INSERT INTO overlay_pushes(push_id, session_id, session_key, sequence, expires_at, replace_key, payload_json, created_at) \
             VALUES(?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)",
            params![
                push_id,
                session_id,
                session_key,
                sequence,
                expires_at,
                replace_key,
                serde_json::to_string(push)?,
                csagent_proto::now_rfc3339()
            ],
        )?;
        Ok(true)
    }

    /// Highest stored push sequence, globally or for one session.
    pub fn max_push_sequence(&self, session_key: Option<&str>) -> u64 {
        let connection = self.connection.lock().expect("sqlite mutex poisoned");
        let value: Option<Option<i64>> = if let Some(session_key) = session_key {
            connection
                .query_row(
                    "SELECT MAX(sequence) FROM overlay_pushes WHERE session_key = ?1",
                    params![session_key],
                    |row| row.get(0),
                )
                .optional()
                .ok()
                .flatten()
        } else {
            connection
                .query_row("SELECT MAX(sequence) FROM overlay_pushes", [], |row| {
                    row.get(0)
                })
                .optional()
                .ok()
                .flatten()
        };
        value.flatten().unwrap_or(0).max(0) as u64
    }
}
