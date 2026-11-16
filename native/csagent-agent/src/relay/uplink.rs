//! T4 event uplink: forward accepted collector batches to the decision server.
//!
//! Batches are persisted to the relay outbox first, so a crash between
//! ingestion and delivery never loses events.  Delivery follows the collector
//! convention: 2xx deletes the item, 4xx dead-letters it, 5xx/network errors
//! keep it queued with an escalating backoff.

use std::sync::{Arc, Condvar, Mutex};
use std::time::Duration;

use csagent_proto::EventBatchRequest;

use super::outbox::RelayOutbox;
use super::{post_relay_json, RelayAuth};

const MAX_BACKOFF_MS: u64 = 30_000;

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
                Ok((status, _)) if (200..300).contains(&status) => {
                    self.outbox.delete(&path);
                    backoff_ms = 1_000;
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
