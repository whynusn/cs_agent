//! T4 event uplink: forward accepted collector batches to the decision server.
//!
//! Batches are persisted to the relay outbox first, so a crash between
//! ingestion and delivery never loses events. Delivery follows the collector
//! convention: 2xx without rejected events deletes the item, per-event
//! rejections and other 4xx responses dead-letter it, and 5xx/network or invalid
//! acknowledgements keep it queued with an escalating backoff.

use std::path::Path;
use std::sync::{Arc, Condvar, Mutex};
use std::time::Duration;

use csagent_proto::{EventBatchRequest, EventBatchResponse};

use super::outbox::RelayOutbox;
use super::{post_relay_json, RelayAuth};

const MAX_BACKOFF_MS: u64 = 30_000;

#[derive(Debug, PartialEq, Eq)]
enum AckOutcome {
    Delivered,
    Rejected { count: usize },
    Invalid(String),
}

fn parse_acknowledgement(body: &[u8]) -> Result<EventBatchResponse, serde_json::Error> {
    serde_json::from_slice(body)
}

/// Persistent sender for agent-originated batches (trunk T4).
pub(crate) struct Uplink {
    base_url: String,
    auth: RelayAuth,
    outbox: Arc<RelayOutbox>,
    client: ureq::Agent,
    pending: Mutex<bool>,
    signal: Condvar,
}

impl Uplink {
    /// Create an uplink over `outbox` pointing at the decision server.
    pub(crate) fn new(base_url: String, auth: RelayAuth, outbox: Arc<RelayOutbox>) -> Self {
        let client = ureq::AgentBuilder::new()
            .timeout(Duration::from_secs(10))
            .max_idle_connections(1)
            .build();
        Self {
            base_url: base_url.trim_end_matches('/').to_string(),
            auth,
            outbox,
            client,
            pending: Mutex::new(false),
            signal: Condvar::new(),
        }
    }

    /// Persist an accepted batch and wake the delivery loop.
    pub(crate) fn enqueue_events(&self, request: &EventBatchRequest) {
        let Ok(value) = serde_json::to_value(request) else {
            return;
        };
        self.outbox.push(&value);
        let mut pending = self
            .pending
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        *pending = true;
        self.signal.notify_one();
    }

    /// Delivery loop; runs on its own thread until the process exits.
    pub(crate) fn run(&self) {
        let mut backoff_ms = 1_000u64;
        loop {
            self.wait_signal(Duration::from_millis(2_000));
            let Some((path, value)) = self.outbox.pop_oldest() else {
                backoff_ms = 1_000;
                continue;
            };
            let body = match serde_json::to_vec(&value) {
                Ok(body) => body,
                Err(_) => {
                    self.outbox.dead_letter(&path, 0);
                    continue;
                }
            };
            match post_relay_json(
                &self.client,
                &self.base_url,
                &self.auth,
                "/v1/platform/events/batch",
                &body,
            ) {
                Ok((status, response_body)) if (200..300).contains(&status) => {
                    match self.acknowledge_success(&path, status, &response_body) {
                        AckOutcome::Delivered => backoff_ms = 1_000,
                        AckOutcome::Rejected { count } => {
                            eprintln!(
                                "csagent-agent: relay uplink acknowledged with rejections rejected={count} pending={}",
                                self.outbox.len()
                            );
                            backoff_ms = 1_000;
                        }
                        AckOutcome::Invalid(error) => {
                            eprintln!(
                                "csagent-agent: relay uplink invalid acknowledgement error={error} pending={}",
                                self.outbox.len()
                            );
                            std::thread::sleep(Duration::from_millis(backoff_ms));
                            backoff_ms = (backoff_ms.saturating_mul(2)).min(MAX_BACKOFF_MS);
                        }
                    }
                }
                Ok((status, _)) if (400..500).contains(&status) => {
                    self.outbox.dead_letter(&path, status);
                    backoff_ms = 1_000;
                }
                Ok((status, _)) => {
                    eprintln!(
                        "csagent-agent: relay uplink server error status={status} pending={}",
                        self.outbox.len()
                    );
                    std::thread::sleep(Duration::from_millis(backoff_ms));
                    backoff_ms = (backoff_ms.saturating_mul(2)).min(MAX_BACKOFF_MS);
                }
                Err(error) => {
                    eprintln!("csagent-agent: relay uplink unavailable error={error}");
                    std::thread::sleep(Duration::from_millis(backoff_ms));
                    backoff_ms = (backoff_ms.saturating_mul(2)).min(MAX_BACKOFF_MS);
                }
            }
        }
    }

    fn acknowledge_success(&self, path: &Path, status: u16, body: &[u8]) -> AckOutcome {
        match parse_acknowledgement(body) {
            Ok(response) if response.rejected.is_empty() => {
                self.outbox.delete(path);
                AckOutcome::Delivered
            }
            Ok(response) => {
                let rejected = response.rejected.len();
                self.outbox.dead_letter(path, status);
                AckOutcome::Rejected { count: rejected }
            }
            Err(error) => AckOutcome::Invalid(error.to_string()),
        }
    }

    fn wait_signal(&self, timeout: Duration) {
        let mut pending = self
            .pending
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if !*pending {
            let result = self.signal.wait_timeout(pending, timeout);
            match result {
                Ok((guard, _)) => pending = guard,
                Err(poisoned) => pending = poisoned.into_inner().0,
            }
        }
        *pending = false;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use csagent_proto::{
        EventBatchRequest, LogisticsFact, LogisticsNode, OrderFact, PlatformEvent,
        PlatformEventPayload, RejectedEvent, PROTOCOL_VERSION,
    };
    use serde_json::{json, Value};
    use std::path::PathBuf;

    fn temp_dir(name: &str) -> PathBuf {
        let path = std::env::temp_dir().join(format!(
            "csagent-uplink-{name}-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap_or_default()
                .as_nanos()
        ));
        let _ = std::fs::remove_dir_all(&path);
        path
    }

    fn auth() -> RelayAuth {
        RelayAuth {
            collector_id: "csagent-agent".to_string(),
            shop_id: "shop-1".to_string(),
            token: String::new(),
        }
    }

    fn event(
        event_id: &str,
        message_type: &str,
        order: Option<OrderFact>,
        logistics: Option<LogisticsFact>,
    ) -> PlatformEvent {
        PlatformEvent {
            schema_version: PROTOCOL_VERSION.to_string(),
            event_id: event_id.to_string(),
            message_type: message_type.to_string(),
            producer: "csagent-native-collector".to_string(),
            producer_instance: "collector-test".to_string(),
            trace_id: None,
            causation_id: None,
            occurred_at: "2026-11-27T00:00:00.000Z".to_string(),
            sent_at: "2026-11-27T00:00:00.000Z".to_string(),
            sequence: 1,
            idempotency_key: event_id.to_string(),
            payload: PlatformEventPayload {
                platform: "taobao".to_string(),
                shop_id: "shop-1".to_string(),
                account_id: Some("operator-1".to_string()),
                buyer_id: Some("buyer-1".to_string()),
                customer_profile: None,
                conversation_id: Some("conversation-1".to_string()),
                actor: None,
                message: None,
                order,
                logistics,
                source: None,
            },
        }
    }

    fn batch_ack(rejected: Vec<RejectedEvent>) -> Vec<u8> {
        serde_json::to_vec(&EventBatchResponse {
            batch_id: "batch-1".to_string(),
            accepted: Vec::new(),
            duplicates: Vec::new(),
            rejected,
            server_time: "2026-11-27T00:00:00.000Z".to_string(),
        })
        .expect("acknowledgement serializes")
    }

    fn queued_item(outbox: &RelayOutbox) -> (PathBuf, Value) {
        outbox.pop_oldest().expect("outbox item")
    }

    #[test]
    fn rejected_2xx_ack_dead_letters_the_single_event_instead_of_deleting_it() {
        let root = temp_dir("rejected-ack");
        let outbox = Arc::new(RelayOutbox::new(&root, 10));
        let uplink = Uplink::new("http://127.0.0.1:1".to_string(), auth(), outbox.clone());
        let item = json!({"batch_id": "batch-1", "events": [{"event_id": "evt-rejected"}]});
        outbox.push(&item);
        let (path, _) = queued_item(&outbox);
        let body = batch_ack(vec![RejectedEvent {
            event_id: "evt-rejected".to_string(),
            code: "VALIDATION_ERROR".to_string(),
            message: "invalid event".to_string(),
        }]);

        let outcome = uplink.acknowledge_success(&path, 200, &body);

        assert_eq!(outcome, AckOutcome::Rejected { count: 1 });
        assert_eq!(outbox.len(), 0);
        let files = std::fs::read_dir(root.join("dead-letter"))
            .expect("dead-letter directory")
            .map(|entry| entry.expect("dead-letter entry").path())
            .collect::<Vec<_>>();
        assert_eq!(files.len(), 1);
        let archived: Value =
            serde_json::from_slice(&std::fs::read(&files[0]).expect("read dead-letter item"))
                .expect("dead-letter item remains JSON");
        assert_eq!(archived, item);
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn successful_2xx_ack_deletes_the_outbox_item() {
        let root = temp_dir("accepted-ack");
        let outbox = Arc::new(RelayOutbox::new(&root, 10));
        let uplink = Uplink::new("http://127.0.0.1:1".to_string(), auth(), outbox.clone());
        outbox.push(&json!({"batch_id": "batch-1", "events": []}));
        let (path, _) = queued_item(&outbox);

        let outcome = uplink.acknowledge_success(&path, 200, &batch_ack(Vec::new()));

        assert_eq!(outcome, AckOutcome::Delivered);
        assert_eq!(outbox.len(), 0);
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn malformed_2xx_ack_keeps_the_outbox_item_for_retry() {
        let root = temp_dir("invalid-ack");
        let outbox = Arc::new(RelayOutbox::new(&root, 10));
        let uplink = Uplink::new("http://127.0.0.1:1".to_string(), auth(), outbox.clone());
        let item = json!({"batch_id": "batch-1", "events": []});
        outbox.push(&item);
        let (path, _) = queued_item(&outbox);

        let outcome = uplink.acknowledge_success(&path, 200, b"not-json");

        assert!(matches!(outcome, AckOutcome::Invalid(_)));
        assert_eq!(outbox.len(), 1);
        assert_eq!(queued_item(&outbox).1, item);
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn agent_t4_serialization_preserves_nested_order_and_logistics_facts() {
        let root = temp_dir("nested-facts");
        let outbox = Arc::new(RelayOutbox::new(&root, 10));
        let uplink = Uplink::new("http://127.0.0.1:1".to_string(), auth(), outbox.clone());
        let request = EventBatchRequest {
            batch_id: Some("facts-batch".to_string()),
            events: vec![
                event(
                    "evt-order",
                    "platform.order.updated",
                    Some(OrderFact {
                        order_id: "order-1001".to_string(),
                        status: "paid".to_string(),
                        product_ids: vec!["sku-7".to_string(), "sku-8".to_string()],
                        amount: Some(42.5),
                        ..Default::default()
                    }),
                    None,
                ),
                event(
                    "evt-logistics",
                    "platform.logistics.updated",
                    None,
                    Some(LogisticsFact {
                        order_id: "order-1001".to_string(),
                        company: "Example Express".to_string(),
                        status: "in_transit".to_string(),
                        mail_no: "TRACK-123".to_string(),
                        nodes: vec![LogisticsNode {
                            time: "2026-11-27T08:30:00Z".to_string(),
                            description: "Arrived at sorting center".to_string(),
                        }],
                    }),
                ),
            ],
        };

        uplink.enqueue_events(&request);
        let (_, serialized) = queued_item(&outbox);

        assert_eq!(
            serialized.pointer("/events/0/payload/order/order_id"),
            Some(&json!("order-1001"))
        );
        assert_eq!(
            serialized.pointer("/events/0/payload/order/product_ids"),
            Some(&json!(["sku-7", "sku-8"]))
        );
        assert_eq!(
            serialized.pointer("/events/0/payload/order/amount"),
            Some(&json!(42.5))
        );
        assert_eq!(
            serialized.pointer("/events/1/payload/logistics/mail_no"),
            Some(&json!("TRACK-123"))
        );
        assert_eq!(
            serialized.pointer("/events/1/payload/logistics/nodes/0/time"),
            Some(&json!("2026-11-27T08:30:00Z"))
        );
        assert_eq!(
            serialized.pointer("/events/1/payload/logistics/nodes/0/description"),
            Some(&json!("Arrived at sorting center"))
        );
        let _ = std::fs::remove_dir_all(&root);
    }
}
