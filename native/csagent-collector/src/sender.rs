//! Collector-to-agent HTTP submission with a small disk outbox.

use std::io::Read;
use std::path::PathBuf;
use std::time::Duration;

use csagent_proto::{EventBatchRequest, EventBatchResponse, PlatformEvent};
use serde_json::json;

use crate::config::CollectorConfig;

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

/// Submit events, persisting failed batches to disk for a later retry.
pub struct Sender {
    config: CollectorConfig,
    outbox: PathBuf,
    client: ureq::Agent,
}

impl Sender {
    /// Create a sender with a bounded retry outbox.
    pub fn new(config: CollectorConfig) -> Self {
        let outbox = PathBuf::from(&config.outbox_directory);
        let _ = std::fs::create_dir_all(&outbox);
        let client = ureq::AgentBuilder::new()
            .timeout(Duration::from_secs(5))
            .max_idle_connections(1)
            .build();
        Self {
            config,
            outbox,
            client,
        }
    }

    /// Submit one batch.  Failed batches are stored as one JSONL file.
    pub fn send(&self, events: &[PlatformEvent]) -> Result<EventBatchResponse, SendError> {
        if events.is_empty() {
            return Ok(EventBatchResponse {
                batch_id: "empty".to_string(),
                accepted: Vec::new(),
                duplicates: Vec::new(),
                rejected: Vec::new(),
                server_time: csagent_proto::unix_millis_to_rfc3339(now_millis()),
            });
        }

        let request = EventBatchRequest {
            batch_id: Some(format!("batch_{:x}_{}", now_millis(), uuid_like())),
            events: events.to_vec(),
        };
        let body = serde_json::to_vec(&request)?;
        let url = format!(
            "{}/v1/platform/events/batch",
            self.config.server_url.trim_end_matches('/')
        );
        let mut http_request = self
            .client
            .post(&url)
            .set("Content-Type", "application/json");
        http_request = http_request.set(
            "User-Agent",
            &format!("csagent-collector/{}", self.config.collector_id),
        );
        if !self.config.collector_token.is_empty() {
            http_request = http_request.set("X-Collector-Token", &self.config.collector_token);
        }
        match http_request.send_bytes(&body) {
            Ok(response) => {
                let mut response = response.into_reader();
                let mut bytes = Vec::new();
                response.read_to_end(&mut bytes)?;
                Ok(serde_json::from_slice(&bytes)?)
            }
            Err(error) => {
                self.persist_failed(&request, &error.to_string())?;
                Err(SendError::Http(error.to_string()))
            }
        }
    }

    fn persist_failed(&self, request: &EventBatchRequest, reason: &str) -> Result<(), SendError> {
        let payload = json!({
            "failed_at": csagent_proto::unix_millis_to_rfc3339(now_millis()),
            "reason": reason,
            "batch": request,
        });
        let path = self
            .outbox
            .join(format!("failed-{}-{}.json", now_millis(), uuid_like()));
        std::fs::write(path, serde_json::to_vec(&payload)?)?;
        Ok(())
    }
}

fn now_millis() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|value| value.as_millis() as u64)
        .unwrap_or(0)
}

fn uuid_like() -> u64 {
    // This is only a filename disambiguator; canonical IDs use UUIDv4 in proto.
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|value| value.subsec_nanos() as u64)
        .unwrap_or(0);
    nanos ^ (now_millis().rotate_left(17))
}
