use std::path::Path;
use std::sync::{Arc, Mutex, PoisonError};
use std::time::{SystemTime, UNIX_EPOCH};

use rusqlite::{params, Connection, OptionalExtension};
use serde_json::Value;
use thiserror::Error;

#[derive(Debug, Error)]
pub enum StoreError {
    #[error("sqlite error: {0}")]
    Sqlite(#[from] rusqlite::Error),
    #[error("json error: {0}")]
    Json(#[from] serde_json::Error),
    #[error("io error: {0}")]
    Io(#[from] std::io::Error),
}

#[derive(Clone)]
pub struct SqliteStore {
    conn: Arc<Mutex<Connection>>,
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

    fn from_connection(conn: Connection) -> Result<Self, StoreError> {
        conn.busy_timeout(std::time::Duration::from_secs(5))?;
        conn.execute_batch(
            "PRAGMA synchronous=NORMAL;\n\
             CREATE TABLE IF NOT EXISTS decisions (\n\
                 decision_id TEXT PRIMARY KEY,\n\
                 created_at INTEGER NOT NULL,\n\
                 conversation_id TEXT,\n\
                 shop_id TEXT,\n\
                 action TEXT NOT NULL,\n\
                 request_json TEXT NOT NULL,\n\
                 response_json TEXT NOT NULL\n\
             );\n\
             CREATE INDEX IF NOT EXISTS idx_decisions_created_at ON decisions(created_at);",
        )?;
        let _ = conn.pragma_update(None, "journal_mode", "WAL");
        Ok(Self {
            conn: Arc::new(Mutex::new(conn)),
        })
    }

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
        let created_at = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|duration| duration.as_secs() as i64)
            .unwrap_or(0);
        let conn = self.conn.lock().unwrap_or_else(PoisonError::into_inner);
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

    pub fn get_decision_response(&self, decision_id: &str) -> Result<Option<Value>, StoreError> {
        let conn = self.conn.lock().unwrap_or_else(PoisonError::into_inner);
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
        let conn = self.conn.lock().unwrap_or_else(PoisonError::into_inner);
        let count: i64 = conn.query_row("SELECT COUNT(*) FROM decisions", [], |row| row.get(0))?;
        Ok(count)
    }
}
