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

    /// Submit one batch. Failed batches are stored as one JSON file.
    pub fn send(&self, events: &[PlatformEvent]) -> Result<EventBatchResponse, SendError> {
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
        let response = self.post_json("/v1/platform/events/batch", &body, events)?;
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

    fn post_json(
        &self,
        path: &str,
        body: &[u8],
        events: &[PlatformEvent],
    ) -> Result<EventBatchResponse, SendError> {
        metrics::global().record_post_attempt();
        match self.post_json_raw(path, body) {
            Ok(bytes) => match serde_json::from_slice::<EventBatchResponse>(&bytes) {
                Ok(response) => {
                    metrics::global().record_post_success();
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
            .set("X-Collector-Id", &self.config.collector_id)
            .set("X-Shop-Id", &self.config.shop_id);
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
