//! Collector counters reported through heartbeats, without message contents.

use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::OnceLock;

/// Process-wide collector metrics.
#[derive(Debug, Default)]
pub struct Metrics {
    scan_cycles: AtomicU64,
    full_scans: AtomicU64,
    hot_scans: AtomicU64,
    throttled_scan_cycles: AtomicU64,
    parse_hits: AtomicU64,
    msgpack_candidates: AtomicU64,
    json_candidates: AtomicU64,
    msgpack_parse_hits: AtomicU64,
    json_parse_hits: AtomicU64,
    signature_parse_hits: AtomicU64,
    other_parse_hits: AtomicU64,
    events_discovered: AtomicU64,
    events_deduplicated: AtomicU64,
    events_enqueued: AtomicU64,
    operator_events: AtomicU64,
    post_attempts: AtomicU64,
    post_successes: AtomicU64,
    post_failures: AtomicU64,
    post_retries: AtomicU64,
    queue_high_watermark: AtomicU64,
    scan_duration_ms: AtomicU64,
    full_scan_duration_ms: AtomicU64,
    hot_scan_duration_ms: AtomicU64,
    identity_scan_ms: AtomicU64,
    fact_scan_ms: AtomicU64,
    msgpack_scan_ms: AtomicU64,
    json_scan_ms: AtomicU64,
}

static METRICS: OnceLock<Metrics> = OnceLock::new();

/// Return the process-wide metrics singleton.
pub fn global() -> &'static Metrics {
    METRICS.get_or_init(Metrics::default)
}

impl Metrics {
    /// Record one memory-scan cycle.
    pub fn record_scan(&self, full_scan: bool) {
        self.scan_cycles.fetch_add(1, Ordering::Relaxed);
        if full_scan {
            self.full_scans.fetch_add(1, Ordering::Relaxed);
        } else {
            self.hot_scans.fetch_add(1, Ordering::Relaxed);
        }
    }

    /// Record the duration of the most recent memory scan cycle.
    pub fn record_scan_duration(&self, full_scan: bool, duration_ms: u64) {
        self.scan_duration_ms.store(duration_ms, Ordering::Relaxed);
        if full_scan {
            self.full_scan_duration_ms
                .store(duration_ms, Ordering::Relaxed);
        } else {
            self.hot_scan_duration_ms
                .store(duration_ms, Ordering::Relaxed);
        }
    }

    /// Reset per-scan phase timing accumulators.
    pub fn reset_scan_phases(&self) {
        self.identity_scan_ms.store(0, Ordering::Relaxed);
        self.fact_scan_ms.store(0, Ordering::Relaxed);
        self.msgpack_scan_ms.store(0, Ordering::Relaxed);
        self.json_scan_ms.store(0, Ordering::Relaxed);
    }

    /// Add elapsed time to one scan phase.
    pub fn add_scan_phase_ms(&self, phase: &str, duration_ms: u64) {
        let counter = match phase {
            "identity" => &self.identity_scan_ms,
            "fact" => &self.fact_scan_ms,
            "msgpack" => &self.msgpack_scan_ms,
            "json" => &self.json_scan_ms,
            _ => return,
        };
        counter.fetch_add(duration_ms, Ordering::Relaxed);
    }

    /// Record a scan skipped because the delivery queue is full.
    pub fn record_throttled_scan(&self) {
        self.throttled_scan_cycles.fetch_add(1, Ordering::Relaxed);
    }

    /// Record a successfully parsed memory record by its source.
    pub fn record_parse_hit(&self, source: &str) {
        self.parse_hits.fetch_add(1, Ordering::Relaxed);
        match source {
            "memory_msgpack" => self.msgpack_parse_hits.fetch_add(1, Ordering::Relaxed),
            "memory_json" => self.json_parse_hits.fetch_add(1, Ordering::Relaxed),
            "memory_signature" => self.signature_parse_hits.fetch_add(1, Ordering::Relaxed),
            _ => self.other_parse_hits.fetch_add(1, Ordering::Relaxed),
        };
    }

    /// Record candidate parse attempts for one scan pass.
    pub fn record_msgpack_candidates(&self, count: u64) {
        self.msgpack_candidates.fetch_add(count, Ordering::Relaxed);
    }

    /// Record JSON candidate parse attempts for one scan pass.
    pub fn record_json_candidates(&self, count: u64) {
        self.json_candidates.fetch_add(count, Ordering::Relaxed);
    }

    /// Record a newly discovered event before deduplication.
    pub fn record_event_discovered(&self) {
        self.events_discovered.fetch_add(1, Ordering::Relaxed);
    }

    /// Record a duplicate memory record.
    pub fn record_event_deduplicated(&self) {
        self.events_deduplicated.fetch_add(1, Ordering::Relaxed);
    }

    /// Record a discovered operator/outbound chat message.
    pub fn record_operator_event(&self) {
        self.operator_events.fetch_add(1, Ordering::Relaxed);
    }

    /// Record an event placed into the delivery queue.
    pub fn record_event_enqueued(&self) {
        self.events_enqueued.fetch_add(1, Ordering::Relaxed);
    }

    /// Record one HTTP delivery attempt.
    pub fn record_post_attempt(&self) {
        self.post_attempts.fetch_add(1, Ordering::Relaxed);
    }

    /// Record one successful HTTP delivery.
    pub fn record_post_success(&self) {
        self.post_successes.fetch_add(1, Ordering::Relaxed);
    }

    /// Record one failed HTTP delivery.
    pub fn record_post_failure(&self) {
        self.post_failures.fetch_add(1, Ordering::Relaxed);
    }

    /// Record an event queued again after failure.
    pub fn record_post_retry(&self) {
        self.post_retries.fetch_add(1, Ordering::Relaxed);
    }

    /// Track the high-water mark of the in-memory delivery queue.
    pub fn record_queue_length(&self, length: usize) {
        self.queue_high_watermark
            .fetch_max(length as u64, Ordering::Relaxed);
    }

    /// Snapshot counters as the heartbeat `metrics` object.
    pub fn snapshot(&self) -> serde_json::Value {
        serde_json::json!({
            "scan_cycles": self.scan_cycles.load(Ordering::Relaxed),
            "full_scans": self.full_scans.load(Ordering::Relaxed),
            "hot_scans": self.hot_scans.load(Ordering::Relaxed),
            "throttled_scan_cycles": self.throttled_scan_cycles.load(Ordering::Relaxed),
            "parse_hits": self.parse_hits.load(Ordering::Relaxed),
            "msgpack_candidates": self.msgpack_candidates.load(Ordering::Relaxed),
            "json_candidates": self.json_candidates.load(Ordering::Relaxed),
            "parse_hit_sources": {
                "memory_msgpack": self.msgpack_parse_hits.load(Ordering::Relaxed),
                "memory_json": self.json_parse_hits.load(Ordering::Relaxed),
                "memory_signature": self.signature_parse_hits.load(Ordering::Relaxed),
                "other": self.other_parse_hits.load(Ordering::Relaxed),
            },
            "events_discovered": self.events_discovered.load(Ordering::Relaxed),
            "events_deduplicated": self.events_deduplicated.load(Ordering::Relaxed),
            "events_enqueued": self.events_enqueued.load(Ordering::Relaxed),
            "operator_events": self.operator_events.load(Ordering::Relaxed),
            "post_attempts": self.post_attempts.load(Ordering::Relaxed),
            "post_successes": self.post_successes.load(Ordering::Relaxed),
            "post_failures": self.post_failures.load(Ordering::Relaxed),
            "post_retries": self.post_retries.load(Ordering::Relaxed),
            "queue_high_watermark": self.queue_high_watermark.load(Ordering::Relaxed),
            "last_scan_duration_ms": self.scan_duration_ms.load(Ordering::Relaxed),
            "last_full_scan_duration_ms": self.full_scan_duration_ms.load(Ordering::Relaxed),
            "last_hot_scan_duration_ms": self.hot_scan_duration_ms.load(Ordering::Relaxed),
            "scan_phase_ms": {
                "identity": self.identity_scan_ms.load(Ordering::Relaxed),
                "fact": self.fact_scan_ms.load(Ordering::Relaxed),
                "msgpack": self.msgpack_scan_ms.load(Ordering::Relaxed),
                "json": self.json_scan_ms.load(Ordering::Relaxed),
            },
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn records_parse_sources_and_snapshot() {
        let metrics = Metrics::default();
        metrics.record_parse_hit("memory_msgpack");
        metrics.record_parse_hit("memory_json");
        metrics.record_parse_hit("memory_signature");
        metrics.record_parse_hit("custom");
        metrics.record_msgpack_candidates(2);
        metrics.record_json_candidates(5);
        metrics.record_queue_length(3);
        metrics.record_queue_length(1);

        let snapshot = metrics.snapshot();
        assert_eq!(snapshot["parse_hits"], 4);
        assert_eq!(snapshot["parse_hit_sources"]["memory_msgpack"], 1);
        assert_eq!(snapshot["parse_hit_sources"]["memory_json"], 1);
        assert_eq!(snapshot["parse_hit_sources"]["memory_signature"], 1);
        assert_eq!(snapshot["parse_hit_sources"]["other"], 1);
        assert_eq!(snapshot["msgpack_candidates"], 2);
        assert_eq!(snapshot["json_candidates"], 5);
        assert_eq!(snapshot["queue_high_watermark"], 3);
    }
}
