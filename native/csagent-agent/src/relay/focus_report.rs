//! T7 focus-history reporting: batch-upload focus transitions to the server.
//!
//! Entries come from the in-memory [`AuditTrail`].  A failed upload re-queues
//! the entries at the front of the trail so they are retried with the next
//! tick; the trail is bounded, so diagnostics degrade gracefully instead of
//! growing without limit.

use std::sync::Arc;
use std::time::Duration;

use crate::audit::AuditTrail;

use super::{post_relay_json, RelayAuth};

const MAX_BATCH_ENTRIES: usize = 200;

/// Spawn the periodic focus-history reporter.
pub(crate) fn spawn(
    base_url: String,
    collector_id: String,
    shop_id: String,
    token: String,
    audit: Arc<AuditTrail>,
    interval_ms: u64,
) {
    std::thread::Builder::new()
        .name("csagent-relay-focus-report".to_string())
        .spawn(move || {
            run(
                base_url,
                collector_id,
                shop_id,
                token,
                audit,
                Duration::from_millis(interval_ms),
            )
        })
        .ok();
}

fn run(
    base_url: String,
    collector_id: String,
    shop_id: String,
    token: String,
    audit: Arc<AuditTrail>,
    interval: Duration,
) {
    let auth = RelayAuth {
        collector_id: collector_id.clone(),
        shop_id,
        token,
    };
    let client = ureq::AgentBuilder::new()
        .timeout(Duration::from_secs(10))
        .build();
    let mut failure_backoff = false;
    loop {
        std::thread::sleep(if failure_backoff {
            interval.mul_f64(2.0)
        } else {
            interval
        });
        let entries = audit.drain(MAX_BATCH_ENTRIES);
        if entries.is_empty() {
            failure_backoff = false;
            continue;
        }
        let batch_id = format!(
            "fhbatch_{:x}",
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|value| value.as_millis() as u64)
                .unwrap_or_default()
        );
        let payload = serde_json::json!({
            "batch_id": batch_id,
            "entries": entries
                .iter()
                .map(|entry| {
                    let mut value = serde_json::to_value(entry)
                        .unwrap_or_else(|_| serde_json::json!({}));
                    value["agent_id"] = serde_json::Value::String(collector_id.clone());
                    value
                })
                .collect::<Vec<_>>(),
        });
        let body = match serde_json::to_vec(&payload) {
            Ok(body) => body,
            Err(_) => {
                audit.extend_front(entries);
                failure_backoff = true;
                continue;
            }
        };
        match post_relay_json(&client, &base_url, &auth, "/v1/agent/focus-history", &body) {
            Ok((status, _)) if (200..300).contains(&status) => {
                failure_backoff = false;
            }
            Ok((status, _)) => {
                eprintln!(
                    "csagent-agent: focus-history upload rejected status={status} entries={}",
                    entries.len()
                );
                // Server-side validation failures are not retryable; drop the
                // batch rather than looping on it.
                failure_backoff = false;
            }
            Err(error) => {
                eprintln!("csagent-agent: focus-history upload failed error={error}");
                audit.extend_front(entries);
                failure_backoff = true;
            }
        }
    }
}
