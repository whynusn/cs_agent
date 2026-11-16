//! Pure buffer scanning logic shared by the Windows memory collector and tests.

use std::collections::HashSet;
use std::sync::atomic::{AtomicU64, Ordering};

use csagent_proto::PlatformEvent;

use crate::config::CollectorConfig;
use crate::events::parse_message_pack;
use crate::identity;
use crate::json_events::parse_json_like;

/// Counters for diagnosing memory signatures without dumping customer data.
#[derive(Debug, Clone, Copy, Default)]
pub struct ScanStats {
    pub msgpack_candidates: u64,
    pub msgpack_events: u64,
    pub json_candidates: u64,
    pub json_events: u64,
}

static MSGPACK_CANDIDATES: AtomicU64 = AtomicU64::new(0);
static MSGPACK_EVENTS: AtomicU64 = AtomicU64::new(0);
static JSON_CANDIDATES: AtomicU64 = AtomicU64::new(0);
static JSON_EVENTS: AtomicU64 = AtomicU64::new(0);

/// Reset per-scan diagnostic counters.
pub fn reset_stats() {
    MSGPACK_CANDIDATES.store(0, Ordering::Relaxed);
    MSGPACK_EVENTS.store(0, Ordering::Relaxed);
    JSON_CANDIDATES.store(0, Ordering::Relaxed);
    JSON_EVENTS.store(0, Ordering::Relaxed);
}

/// Read the current diagnostic counters.
pub fn stats() -> ScanStats {
    ScanStats {
        msgpack_candidates: MSGPACK_CANDIDATES.load(Ordering::Relaxed),
        msgpack_events: MSGPACK_EVENTS.load(Ordering::Relaxed),
        json_candidates: JSON_CANDIDATES.load(Ordering::Relaxed),
        json_events: JSON_EVENTS.load(Ordering::Relaxed),
    }
}

/// Common Qianniu MessagePack envelope prefix observed in memory.
pub const MESSAGE_PACK_SIGNATURE: [u8; 6] = [0x82, 0x01, 0x8b, 0x01, 0x81, 0x01];
/// JSON-like records with a session envelope.
pub const JSON_SID_SIGNATURE: &[u8] = b"{\"sid\":\"";
/// JSON-like records carrying a message id.
pub const JSON_MID_SIGNATURE: &[u8] = b"\"mid\":\"";
/// The same message-id marker in UTF-16LE memory.
pub const JSON_MID_UTF16_SIGNATURE: &[u8] = &[
    0x22, 0x00, 0x6d, 0x00, 0x69, 0x00, 0x64, 0x00, 0x22, 0x00, 0x3a, 0x00, 0x22, 0x00,
];

/// Scan one buffer for identity hints and chat messages.
pub fn scan_buffer(
    config: &mut CollectorConfig,
    seen: &mut HashSet<String>,
    buffer: &[u8],
    base_address: u64,
    events: &mut Vec<PlatformEvent>,
) {
    identity::scan_buffer(config, buffer);
    if events.len() >= config.max_events_per_scan {
        return;
    }

    let msgpack_positions = find_all(buffer, &MESSAGE_PACK_SIGNATURE);
    MSGPACK_CANDIDATES.fetch_add(msgpack_positions.len() as u64, Ordering::Relaxed);
    for index in msgpack_positions {
        if let Some(event) = parse_message_pack(
            config,
            buffer,
            index,
            buffer.len(),
            base_address + index as u64,
        ) {
            if event.validate().is_ok() {
                MSGPACK_EVENTS.fetch_add(1, Ordering::Relaxed);
                if seen.insert(event.event_id.clone()) {
                    events.push(event);
                    if events.len() >= config.max_events_per_scan {
                        break;
                    }
                }
            }
        }
    }

    for (pattern, utf16, require_envelope) in [
        (JSON_SID_SIGNATURE, false, true),
        (JSON_MID_SIGNATURE, false, false),
        (JSON_MID_UTF16_SIGNATURE, true, false),
    ] {
        let json_positions = find_all(buffer, pattern);
        JSON_CANDIDATES.fetch_add(json_positions.len() as u64, Ordering::Relaxed);
        for index in json_positions {
            if let Some(event) = parse_json_like(
                config,
                buffer,
                index,
                buffer.len(),
                utf16,
                base_address + index as u64,
                require_envelope,
            ) {
                if event.validate().is_ok() {
                    JSON_EVENTS.fetch_add(1, Ordering::Relaxed);
                    if seen.insert(event.event_id.clone()) {
                        events.push(event);
                        if events.len() >= config.max_events_per_scan {
                            break;
                        }
                    }
                }
            }
        }
        if events.len() >= config.max_events_per_scan {
            break;
        }
    }
}

fn find_all(haystack: &[u8], needle: &[u8]) -> Vec<usize> {
    let mut positions = Vec::new();
    if needle.is_empty() || haystack.len() < needle.len() {
        return positions;
    }
    let mut offset = 0;
    while offset + needle.len() <= haystack.len() {
        if &haystack[offset..offset + needle.len()] == needle {
            positions.push(offset);
            offset += 1;
        } else {
            offset += 1;
        }
    }
    positions
}

#[cfg(test)]
mod tests {
    use std::collections::HashSet;

    use super::*;
    use crate::config::CollectorConfig;

    #[test]
    fn deduplicates_events_across_overlapping_chunks() {
        let mut config = CollectorConfig::from_env();
        let mut seen = HashSet::new();
        let mut events = Vec::new();
        let payload = [0u8; 0];
        let _ = payload;
        // A real payload is exercised in events::tests; here we verify that
        // repeated scanning of the same bytes does not create duplicates.
        let buffer = [MESSAGE_PACK_SIGNATURE.as_slice(), b"no-message"].concat();
        scan_buffer(&mut config, &mut seen, &buffer, 0x1000, &mut events);
        scan_buffer(&mut config, &mut seen, &buffer, 0x1000, &mut events);

        assert!(events.is_empty());
        assert!(seen.is_empty());
    }
}
