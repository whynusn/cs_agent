//! Small bounded SQLite store for the native local backend.
//!
//! The store is split by domain: [`ingest`] accepts canonical collector
//! batches, [`sessions`] answers session/message queries and focus matching,
//! and [`pushes`] owns the overlay push cache.

mod ingest;
mod pushes;
mod sessions;

use std::path::Path;
use std::sync::Mutex;

use rusqlite::Connection;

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
                origin TEXT NOT NULL DEFAULT 'server',
                payload_json TEXT NOT NULL,
                created_at TEXT NOT NULL
            );
            CREATE INDEX IF NOT EXISTS idx_overlay_pushes_session_sequence
                ON overlay_pushes(session_key, sequence);

            CREATE TABLE IF NOT EXISTS relay_meta (
                key TEXT PRIMARY KEY,
                value TEXT NOT NULL
            );
            "#,
        )?;
        let push_columns: Vec<String> = connection
            .prepare("PRAGMA table_info(overlay_pushes)")?
            .query_map([], |row| row.get::<_, String>(1))?
            .collect::<Result<Vec<_>, _>>()?;
        if !push_columns.iter().any(|name| name == "origin") {
            connection.execute(
                "ALTER TABLE overlay_pushes ADD COLUMN origin TEXT NOT NULL DEFAULT 'server'",
                [],
            )?;
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use csagent_proto::{
        Actor, CustomerProfile, EventBatchRequest, FocusResolveRequest, LogisticsFact,
        LogisticsNode, MessageContent, OrderFact, PlatformEvent, PlatformEventPayload,
        PROTOCOL_VERSION,
    };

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
                buyer_id: Some("buyer".to_string()),
                customer_profile: None,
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
                order: None,
                logistics: None,
                source: None,
            },
        }
    }

    fn order_event(event_id: &str) -> PlatformEvent {
        let mut event = event(event_id, "customer", "");
        event.message_type = "platform.order.updated".to_string();
        event.payload.actor = None;
        event.payload.message = None;
        event.payload.order = Some(OrderFact {
            order_id: "order-202611270001".to_string(),
            status: "paid".to_string(),
            product_ids: vec!["sku-1".to_string(), "sku-2".to_string()],
            amount: Some(1299.0),
            ..Default::default()
        });
        event
    }

    fn logistics_event(event_id: &str) -> PlatformEvent {
        let mut event = event(event_id, "customer", "");
        event.message_type = "platform.logistics.updated".to_string();
        event.payload.actor = None;
        event.payload.message = None;
        event.payload.logistics = Some(LogisticsFact {
            order_id: "order-202611270001".to_string(),
            company: "Example Express".to_string(),
            status: "in_transit".to_string(),
            mail_no: "TRACK-123".to_string(),
            nodes: vec![LogisticsNode {
                time: "2026-11-27T08:30:00Z".to_string(),
                description: "Arrived at sorting center".to_string(),
            }],
        });
        event
    }

    fn customer_event(event_id: &str) -> PlatformEvent {
        let mut event = event(event_id, "customer", "");
        event.message_type = "platform.customer.updated".to_string();
        event.payload.actor = None;
        event.payload.message = None;
        event.payload.customer_profile = Some(CustomerProfile {
            buyer_nick: "buyer".to_string(),
            sns_nick: "tb_buyer".to_string(),
            member_level: "vip".to_string(),
            order_count: Some(3),
            tags: vec!["loyal".to_string()],
            ..Default::default()
        });
        event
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
    fn order_and_logistics_facts_update_context_without_messages_or_buyer_pushes() {
        let store = open_store();
        let order = order_event("evt-order");
        let logistics = logistics_event("evt-logistics");
        let batch = EventBatchRequest {
            batch_id: Some("batch-facts".to_string()),
            events: vec![order.clone(), logistics.clone()],
        };

        let response = store.ingest_batch(&batch).expect("ingest facts");

        assert_eq!(response.accepted, vec!["evt-order", "evt-logistics"]);
        assert!(response.duplicates.is_empty());
        assert!(response.rejected.is_empty());

        let sessions = store.list_sessions(10).expect("sessions");
        assert_eq!(sessions.len(), 1);
        assert_eq!(sessions[0]["platform"], "taobao");
        assert_eq!(sessions[0]["shop_id"], "shop");
        assert_eq!(sessions[0]["account_id"], "operator");
        assert_eq!(sessions[0]["conversation_id"], "conversation");
        assert_eq!(sessions[0]["context_revision"], 2);
        assert_eq!(sessions[0]["latest_push_sequence"], 0);

        let session_id = sessions[0]["session_id"].as_str().expect("session id");
        assert!(store
            .list_messages(session_id, 10)
            .expect("messages")
            .expect("session exists")
            .is_empty());
        let (pushes, last_sequence) = store.list_pushes(None, 0, 10).expect("pushes");
        assert!(pushes.is_empty());
        assert_eq!(last_sequence, 0);

        let duplicate_batch = EventBatchRequest {
            batch_id: Some("batch-facts-replay".to_string()),
            events: vec![order, logistics],
        };
        let duplicate_response = store
            .ingest_batch(&duplicate_batch)
            .expect("ack duplicate facts");

        assert!(duplicate_response.accepted.is_empty());
        assert_eq!(
            duplicate_response.duplicates,
            vec!["evt-order", "evt-logistics"]
        );
        assert!(duplicate_response.rejected.is_empty());
        let sessions_after_replay = store.list_sessions(10).expect("sessions after replay");
        assert_eq!(sessions_after_replay.len(), 1);
        assert_eq!(sessions_after_replay[0]["context_revision"], 2);
        assert!(store
            .list_messages(session_id, 10)
            .expect("messages after replay")
            .expect("session exists")
            .is_empty());
        assert!(store
            .list_pushes(None, 0, 10)
            .expect("pushes after replay")
            .0
            .is_empty());
    }

    #[test]
    fn customer_profile_facts_update_context_without_messages_or_buyer_pushes() {
        let store = open_store();
        let batch = EventBatchRequest {
            batch_id: Some("batch-customer".to_string()),
            events: vec![customer_event("evt-customer")],
        };

        let response = store.ingest_batch(&batch).expect("ingest customer fact");

        assert_eq!(response.accepted, vec!["evt-customer"]);
        assert!(response.duplicates.is_empty());
        assert!(response.rejected.is_empty());

        let sessions = store.list_sessions(10).expect("sessions");
        assert_eq!(sessions.len(), 1);
        assert_eq!(sessions[0]["context_revision"], 1);
        assert_eq!(sessions[0]["latest_push_sequence"], 0);
        let session_id = sessions[0]["session_id"].as_str().expect("session id");
        assert!(store
            .list_messages(session_id, 10)
            .expect("messages")
            .expect("session exists")
            .is_empty());
        let (pushes, last_sequence) = store.list_pushes(None, 0, 10).expect("pushes");
        assert!(pushes.is_empty());
        assert_eq!(last_sequence, 0);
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

    #[test]
    fn focus_resolution_falls_back_across_shops() {
        let store = open_store();
        let batch = EventBatchRequest {
            batch_id: Some("batch-1".to_string()),
            events: vec![event("evt-1", "customer", "你好")],
        };
        store.ingest_batch(&batch).expect("ingest");

        // The agent's configured shop id can be a placeholder while the
        // ingested session carries the real shop id; focus must still land on
        // the session that actually holds the messages and pushes.
        let request = FocusResolveRequest {
            platform: "taobao".to_string(),
            shop_id: "unknown-shop".to_string(),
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

    #[test]
    fn focus_resolution_prefers_content_over_same_conversation_shadow() {
        let store = open_store();
        let real = EventBatchRequest {
            batch_id: Some("batch-1".to_string()),
            events: vec![event("evt-1", "customer", "你好")],
        };
        store.ingest_batch(&real).expect("ingest real session");
        let mut shadow_event = event("evt-2", "customer", "");
        shadow_event.payload.shop_id = "unknown-shop".to_string();
        shadow_event.payload.message = None;
        let shadow = EventBatchRequest {
            batch_id: Some("batch-2".to_string()),
            events: vec![shadow_event],
        };
        store.ingest_batch(&shadow).expect("ingest shadow session");

        let request = FocusResolveRequest {
            platform: "taobao".to_string(),
            shop_id: "unknown-shop".to_string(),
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

    #[test]
    fn focus_resolution_prefers_recent_activity_over_stale_shadow() {
        let store = open_store();
        // A stale session under the placeholder shop matches the configured
        // identity exactly but has been inactive for days; the live session
        // under the real shop id must win the focus.
        let mut stale_event = event("evt-1", "agent", "都是这样的");
        stale_event.payload.shop_id = "unknown-shop".to_string();
        let stale = EventBatchRequest {
            batch_id: Some("batch-1".to_string()),
            events: vec![stale_event],
        };
        store.ingest_batch(&stale).expect("ingest stale session");
        let mut live_event = event("evt-2", "customer", "你好");
        live_event.occurred_at = "2026-11-24T08:00:00Z".to_string();
        let live = EventBatchRequest {
            batch_id: Some("batch-2".to_string()),
            events: vec![live_event],
        };
        store.ingest_batch(&live).expect("ingest live session");

        let request = FocusResolveRequest {
            platform: "taobao".to_string(),
            shop_id: "unknown-shop".to_string(),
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

    fn server_push(
        session_key: &str,
        session_id: &str,
        sequence: i64,
        context_revision: i64,
        draft: &str,
    ) -> serde_json::Value {
        serde_json::json!({
            "type": "decision",
            "push_id": format!("srv-push-{session_id}-{context_revision}-{sequence}"),
            "session_id": session_id,
            "session_key": session_key,
            "decision_id": format!("srv-dec-{context_revision}"),
            "sequence": sequence,
            "expires_at": csagent_proto::now_plus_seconds(30),
            "replace_key": format!("{session_id}:{context_revision}"),
            "decision": {
                "decision": "present",
                "reply_draft": draft,
                "context_revision": context_revision,
            }
        })
    }

    #[test]
    fn server_draft_supersedes_local_placeholder_even_with_lower_sequence() {
        let store = open_store();
        let batch = EventBatchRequest {
            batch_id: Some("batch-p0".to_string()),
            events: vec![
                event("evt-p0-1", "customer", "第一个问题"),
                event("evt-p0-2", "customer", "第二个问题"),
            ],
        };
        store.ingest_batch(&batch).expect("ingest buyer turns");
        let session_key = "v1/taobao/c2hvcA/b3BlcmF0b3I/Y29udmVyc2F0aW9u";
        assert_eq!(store.max_push_sequence(Some(session_key)), 0);

        let server = server_push(session_key, "srv-session-uuid", 1, 2, "服务端真实模型草稿");
        assert!(store
            .upsert_push_value(&server)
            .expect("upsert server push"));

        let latest = store
            .latest_push_for_session(session_key)
            .expect("latest push")
            .expect("push exists");
        assert_eq!(latest["decision"]["reply_draft"], "服务端真实模型草稿");

        let (pushes, _) = store.list_pushes(None, 0, 10).expect("list pushes");
        assert_eq!(pushes.len(), 1, "superseded local placeholders removed");
    }

    #[test]
    fn same_revision_redecision_with_higher_sequence_replaces_previous_push() {
        let store = open_store();
        let batch = EventBatchRequest {
            batch_id: Some("batch-redecision".to_string()),
            events: vec![
                event("evt-rd-1", "customer", "第一个问题"),
                event("evt-rd-2", "customer", "第二个问题"),
            ],
        };
        store.ingest_batch(&batch).expect("ingest buyer turns");
        let session_key = "v1/taobao/c2hvcA/b3BlcmF0b3I/Y29udmVyc2F0aW9u";

        let first = server_push(session_key, "srv-session-uuid", 1, 2, "第一次草稿");
        assert!(store.upsert_push_value(&first).expect("upsert first"));
        let recomputed = server_push(session_key, "srv-session-uuid", 2, 2, "重算后的草稿");
        assert!(store
            .upsert_push_value(&recomputed)
            .expect("same revision higher sequence replaces"));

        let latest = store
            .latest_push_for_session(session_key)
            .expect("latest push")
            .expect("push exists");
        assert_eq!(latest["decision"]["reply_draft"], "重算后的草稿");
        let (pushes, _) = store.list_pushes(None, 0, 10).expect("list pushes");
        assert_eq!(pushes.len(), 1, "replace_key keeps one push per revision");
    }

    #[test]
    fn stale_server_draft_does_not_overwrite_newer_local_placeholder() {
        let store = open_store();
        let batch = EventBatchRequest {
            batch_id: Some("batch-p0-stale".to_string()),
            events: vec![
                event("evt-s-1", "customer", "第一个问题"),
                event("evt-s-2", "customer", "第二个问题"),
            ],
        };
        store.ingest_batch(&batch).expect("ingest buyer turns");
        let session_key = "v1/taobao/c2hvcA/b3BlcmF0b3I/Y29udmVyc2F0aW9u";

        let stale = server_push(session_key, "srv-session-uuid", 1, 1, "迟到的旧版答案");
        assert!(!store.upsert_push_value(&stale).expect("upsert stale"));
        let latest = store
            .latest_push_for_session(session_key)
            .expect("latest push")
            .expect("local placeholder exists");
        assert_eq!(latest["decision"]["context_revision"], 2);

        let current = server_push(session_key, "srv-session-uuid", 2, 2, "当前问题的模型答案");
        assert!(store
            .upsert_push_value(&current)
            .expect("upsert current revision"));
        let latest = store
            .latest_push_for_session(session_key)
            .expect("latest push")
            .expect("server push exists");
        assert_eq!(latest["decision"]["reply_draft"], "当前问题的模型答案");

        assert!(!store.upsert_push_value(&current).expect("replay push"));
        let (pushes, _) = store.list_pushes(None, 0, 10).expect("list pushes");
        assert_eq!(pushes.len(), 1);
    }

    #[test]
    fn global_push_cursor_is_monotonic_and_persisted() {
        let store = open_store();
        assert_eq!(store.last_push_cursor(), 0);
        let mut server = server_push(
            "v1/taobao/c2hvcA/b3BlcmF0b3I/Y29udmVyc2F0aW9u",
            "srv-session-uuid",
            1,
            2,
            "服务端草稿",
        );
        server["cursor"] = serde_json::json!(42);
        assert!(store
            .upsert_push_value(&server)
            .expect("upsert with cursor"));
        assert_eq!(store.last_push_cursor(), 42);
        assert!(!store.advance_push_cursor(41).expect("older cursor ignored"));
        assert!(store.advance_push_cursor(57).expect("advance cursor"));
        assert_eq!(store.last_push_cursor(), 57);
        assert!(!store
            .advance_push_cursor(57)
            .expect("duplicate cursor ignored"));
        assert_eq!(store.last_push_cursor(), 57);
    }
}
