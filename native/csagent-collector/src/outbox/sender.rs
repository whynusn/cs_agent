//! Collector-to-agent HTTP submission with authentication and persistent retry.

use std::io::Read;
use std::sync::Arc;
use std::time::Duration;

use csagent_proto::{EventBatchRequest, EventBatchResponse, PlatformEvent};

use crate::config::CollectorConfig;
use crate::logging;
use crate::metrics;
use crate::outbox::OutboxStore;

/// Submission failure.
#[derive(Debug, thiserror::Error)]
pub enum SendError {
    #[error("http error: {0}")]
    Http(String),
    #[error("io error: {0}")]
    Io(#[from] std::io::Error),
    #[error("serialization error: {0}")]
    Serialization(#[from] serde_json::Error),
    #[error("server rejected event {event_id} ({code})")]
    Rejected { event_id: String, code: String },
}

/// Submit events and persist failed batches for a later retry.
pub struct Sender {
    config: CollectorConfig,
    outbox: Arc<OutboxStore>,
    client: ureq::Agent,
}

impl Sender {
    /// Create a sender using the shared persistent outbox.
    pub fn new(config: CollectorConfig, outbox: Arc<OutboxStore>) -> Self {
        let client = ureq::AgentBuilder::new()
            .timeout(Duration::from_millis(config.http_timeout_ms))
            .max_idle_connections(1)
            .build();
        Self {
            config,
            outbox,
            client,
        }
    }

    /// Submit one batch, returning the server acknowledgement even when some
    /// events were rejected (rejected events stay persisted in the outbox).
    pub fn send_batch(&self, events: &[PlatformEvent]) -> Result<EventBatchResponse, SendError> {
        if events.is_empty() {
            return Ok(EventBatchResponse {
                batch_id: "empty".to_string(),
                accepted: Vec::new(),
                duplicates: Vec::new(),
                rejected: Vec::new(),
                server_time: csagent_proto::unix_millis_to_rfc3339(crate::logging::now_millis()),
            });
        }

        let request = EventBatchRequest {
            batch_id: Some(format!(
                "batch_{:x}_{}",
                crate::logging::now_millis(),
                uuid_like()
            )),
            events: events.to_vec(),
        };
        let body = serde_json::to_vec(&request)?;
        self.post_batch_json(&body, events)
    }

    /// Submit one batch, treating any rejected event as a delivery error.
    pub fn send(&self, events: &[PlatformEvent]) -> Result<EventBatchResponse, SendError> {
        let response = self.send_batch(events)?;
        if let Some(rejected) = response.rejected.first() {
            return Err(SendError::Rejected {
                event_id: rejected.event_id.clone(),
                code: rejected.code.clone(),
            });
        }
        Ok(response)
    }

    /// Submit a collector heartbeat. Heartbeat failures never stop collection.
    pub fn send_heartbeat(&self, body: &serde_json::Value) -> Result<(), SendError> {
        let payload = serde_json::to_vec(body)?;
        self.post_json_raw("/v1/platform/collectors/heartbeat", &payload)?;
        Ok(())
    }

    /// Configured delay before requeueing a failed event.
    pub fn retry_delay_ms(&self) -> u64 {
        self.config.retry_delay_ms
    }

    /// Maximum events coalesced into one local batch POST.
    pub fn batch_max_events(&self) -> usize {
        self.config.post_batch_max_events.max(1)
    }

    /// Short coalescing window used to gather bursts into one batch.
    pub fn batch_max_wait_ms(&self) -> u64 {
        self.config.post_batch_max_wait_ms
    }

    fn post_batch_json(
        &self,
        body: &[u8],
        events: &[PlatformEvent],
    ) -> Result<EventBatchResponse, SendError> {
        metrics::global().record_post_attempt();
        match self.post_json_raw("/v1/platform/events/batch", body) {
            Ok(bytes) => match serde_json::from_slice::<EventBatchResponse>(&bytes) {
                Ok(response) => {
                    if response.rejected.is_empty() {
                        metrics::global().record_post_success();
                    } else {
                        metrics::global().record_post_failure();
                        self.persist_rejected(events, &response);
                    }
                    Ok(response)
                }
                Err(error) => {
                    metrics::global().record_post_failure();
                    self.persist_failed(events, &error.to_string())?;
                    Err(error.into())
                }
            },
            Err(error) => {
                metrics::global().record_post_failure();
                self.persist_failed(events, &error.to_string())?;
                Err(error)
            }
        }
    }

    fn persist_rejected(&self, events: &[PlatformEvent], response: &EventBatchResponse) {
        let rejected_ids: std::collections::HashSet<&str> = response
            .rejected
            .iter()
            .map(|item| item.event_id.as_str())
            .collect();
        for event in events {
            if rejected_ids.contains(event.event_id.as_str()) {
                self.outbox.save(event);
            }
        }
    }

    #[cfg(test)]
    fn parse_response(
        &self,
        bytes: &[u8],
        events: &[PlatformEvent],
    ) -> Result<EventBatchResponse, SendError> {
        match serde_json::from_slice::<EventBatchResponse>(bytes) {
            Ok(response) if response.rejected.is_empty() => {
                metrics::global().record_post_success();
                Ok(response)
            }
            Ok(response) => {
                metrics::global().record_post_failure();
                let rejected = &response.rejected[0];
                let error = SendError::Rejected {
                    event_id: rejected.event_id.clone(),
                    code: rejected.code.clone(),
                };
                self.persist_rejected(events, &response);
                Err(error)
            }
            Err(error) => {
                metrics::global().record_post_failure();
                self.persist_failed(events, &error.to_string())?;
                Err(error.into())
            }
        }
    }

    fn post_json_raw(&self, path: &str, body: &[u8]) -> Result<Vec<u8>, SendError> {
        let url = format!("{}{path}", self.config.server_url.trim_end_matches('/'));
        let mut request = self
            .client
            .post(&url)
            .set("Content-Type", "application/json")
            .set(
                "User-Agent",
                &format!("csagent-collector/{}", self.config.collector_id),
            )
            .set("X-Collector-Id", &self.config.collector_id);
        if let Some(shop_id) = self.config.configured_shop_id() {
            request = request.set("X-Shop-Id", shop_id);
        }
        if !self.config.collector_token.is_empty() {
            request = request.set("X-Collector-Token", &self.config.collector_token);
        }
        let response = request
            .send_bytes(body)
            .map_err(|error| SendError::Http(error.to_string()))?;
        let mut reader = response.into_reader();
        let mut bytes = Vec::new();
        reader.read_to_end(&mut bytes)?;
        Ok(bytes)
    }

    fn persist_failed(&self, events: &[PlatformEvent], reason: &str) -> Result<(), SendError> {
        for event in events {
            self.outbox.save(event);
        }
        logging::warn(
            "event.delivery_deferred",
            &[("count", &events.len().to_string()), ("error", reason)],
        );
        Ok(())
    }
}

pub(crate) fn uuid_like() -> u64 {
    // This is only a filename disambiguator; canonical IDs use UUIDv4 in proto.
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|value| value.subsec_nanos() as u64)
        .unwrap_or(0);
    nanos ^ (crate::logging::now_millis().rotate_left(17))
}

#[cfg(test)]
mod tests {
    use super::*;
    use csagent_proto::{
        Actor, MessageContent, PlatformEventPayload, RejectedEvent, PROTOCOL_VERSION,
    };
    use std::path::{Path, PathBuf};

    fn temp_dir(name: &str) -> PathBuf {
        let path = std::env::temp_dir().join(format!(
            "csagent-sender-{name}-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap_or_default()
                .as_nanos()
        ));
        let _ = std::fs::remove_dir_all(&path);
        path
    }

    fn event(event_id: &str) -> PlatformEvent {
        PlatformEvent {
            schema_version: PROTOCOL_VERSION.to_string(),
            event_id: event_id.to_string(),
            message_type: "platform.message.created".to_string(),
            producer: "csagent-native-collector".to_string(),
            producer_instance: "test".to_string(),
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
                actor: Some(Actor {
                    actor_type: "customer".to_string(),
                    id: "buyer-1".to_string(),
                }),
                message: Some(MessageContent {
                    source_message_id: event_id.to_string(),
                    message_type: "text".to_string(),
                    text: "hello".to_string(),
                    attachments: None,
                }),
                order: None,
                logistics: None,
                source: None,
            },
        }
    }

    fn sender_and_outbox(root: &Path) -> (Sender, Arc<OutboxStore>) {
        let mut config = CollectorConfig::load(&[]);
        config.server_url = "http://127.0.0.1:1".to_string();
        let outbox = Arc::new(OutboxStore::new(root, 10, 1024 * 1024));
        (Sender::new(config, outbox.clone()), outbox)
    }

    #[test]
    fn mixed_batch_rejection_persists_only_rejected_events() {
        let root = temp_dir("mixed-reject");
        let (sender, outbox) = sender_and_outbox(&root);
        let good = event("evt-good");
        let bad = event("evt-bad");
        let body = serde_json::json!({
            "batch_id": "batch-mixed",
            "accepted": ["evt-good"],
            "duplicates": [],
            "rejected": [RejectedEvent {
                event_id: "evt-bad".to_string(),
                code: "VALIDATION_ERROR".to_string(),
                message: "payload is invalid".to_string(),
            }],
            "server_time": "2026-11-27T00:00:00.000Z",
        });

        let error = sender
            .parse_response(
                &serde_json::to_vec(&body).expect("ack serializes"),
                &[good.clone(), bad.clone()],
            )
            .expect_err("a rejected event is not successful delivery");

        assert!(matches!(
            error,
            SendError::Rejected { event_id, code }
                if event_id == "evt-bad" && code == "VALIDATION_ERROR"
        ));
        assert_eq!(outbox.load(), vec![bad]);
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn rejected_2xx_ack_keeps_single_event_persisted_for_retry() {
        let root = temp_dir("rejected-ack");
        let (sender, outbox) = sender_and_outbox(&root);
        let event = event("evt-rejected");
        let body = serde_json::json!({
            "batch_id": "batch-rejected",
            "accepted": [],
            "duplicates": [],
            "rejected": [RejectedEvent {
                event_id: event.event_id.clone(),
                code: "VALIDATION_ERROR".to_string(),
                message: "payload is invalid".to_string(),
            }],
            "server_time": "2026-11-27T00:00:00.000Z",
        });

        let error = sender
            .parse_response(
                &serde_json::to_vec(&body).expect("ack serializes"),
                std::slice::from_ref(&event),
            )
            .expect_err("a rejected event is not successful delivery");

        assert!(matches!(
            error,
            SendError::Rejected { event_id, code }
                if event_id == "evt-rejected" && code == "VALIDATION_ERROR"
        ));
        assert_eq!(outbox.load(), vec![event]);
        let _ = std::fs::remove_dir_all(&root);
    }
}
