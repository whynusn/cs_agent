//! Focus audit trail feeding the T7 focus-history uplink.
//!
//! The trail is a bounded in-memory ring: the relay drains it periodically and
//! re-queues entries at the front when the server is unreachable, so a failed
//! batch is retried without unbounded growth.

use std::collections::VecDeque;
use std::sync::Mutex;

use serde::Serialize;

use csagent_proto::now_rfc3339;

/// One focus-state transition recorded for diagnostics.
#[derive(Debug, Clone, Serialize)]
pub struct AuditEntry {
    /// RFC 3339 timestamp of the transition.
    pub occurred_at: String,
    /// Resolved session key after the transition, when known.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub session_key: Option<String>,
    /// Transition kind, e.g. `focus_gained` or `session_switch`.
    pub state: String,
    /// Free-form detail (source, trigger).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub detail: Option<String>,
}

/// Bounded ring buffer of focus transitions.
#[derive(Debug, Default)]
pub struct AuditTrail {
    entries: Mutex<VecDeque<AuditEntry>>,
}

const AUDIT_CAPACITY: usize = 500;

impl AuditTrail {
    /// Create an empty trail.
    pub fn new() -> Self {
        Self::default()
    }

    /// Record one focus transition (oldest entries are dropped beyond capacity).
    pub fn record(&self, state: &str, session_key: Option<String>, detail: Option<String>) {
        let mut entries = match self.entries.lock() {
            Ok(entries) => entries,
            Err(_) => return,
        };
        if entries.len() >= AUDIT_CAPACITY {
            entries.pop_front();
        }
        entries.push_back(AuditEntry {
            occurred_at: now_rfc3339(),
            session_key,
            state: state.to_string(),
            detail,
        });
    }

    /// Drain up to `max` oldest entries.
    pub fn drain(&self, max: usize) -> Vec<AuditEntry> {
        let mut entries = match self.entries.lock() {
            Ok(entries) => entries,
            Err(_) => return Vec::new(),
        };
        let take = max.min(entries.len());
        entries.drain(..take).collect()
    }

    /// Re-queue entries at the front after a failed upload (oldest first).
    pub fn extend_front(&self, entries: Vec<AuditEntry>) {
        let mut trail = match self.entries.lock() {
            Ok(trail) => trail,
            Err(_) => return,
        };
        for entry in entries.into_iter().rev() {
            if trail.len() >= AUDIT_CAPACITY {
                trail.pop_back();
            }
            trail.push_front(entry);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn drain_returns_oldest_first_and_extend_front_restores() {
        let trail = AuditTrail::new();
        trail.record("focus_gained", Some("s1".to_string()), None);
        trail.record(
            "session_switch",
            Some("s2".to_string()),
            Some("d".to_string()),
        );

        let drained = trail.drain(10);
        assert_eq!(drained.len(), 2);
        assert_eq!(drained[0].state, "focus_gained");
        assert_eq!(drained[1].session_key.as_deref(), Some("s2"));

        trail.extend_front(drained);
        let again = trail.drain(usize::MAX);
        assert_eq!(again.len(), 2);
        assert_eq!(again[0].state, "focus_gained");
    }

    #[test]
    fn capacity_is_bounded() {
        let trail = AuditTrail::new();
        for index in 0..(AUDIT_CAPACITY + 50) {
            trail.record("focus_refresh", Some(format!("s{index}")), None);
        }
        let drained = trail.drain(usize::MAX);
        assert_eq!(drained.len(), AUDIT_CAPACITY);
        assert_eq!(
            drained
                .first()
                .and_then(|entry| entry.session_key.as_deref()),
            Some("s50")
        );
    }
}
