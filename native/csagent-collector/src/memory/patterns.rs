//! Pure buffer scanning logic shared by the Windows memory collector and tests.

use std::sync::atomic::{AtomicU64, Ordering};

use csagent_proto::{Actor, MessageContent, PlatformEvent, PlatformEventPayload};

use crate::config::CollectorConfig;
use crate::metrics;
use crate::normalize::dedup::SeenCache;
use crate::normalize::fact_events::parse_fact_events;
use crate::normalize::identity;
use crate::normalize::json_events::parse_json_like;
use crate::normalize::msgpack_events::parse_message_pack;

/// Counters for diagnosing memory signatures without dumping customer data.
#[derive(Debug, Clone, Copy, Default)]
pub struct ScanStats {
    pub msgpack_candidates: u64,
    pub msgpack_events: u64,
    pub json_candidates: u64,
    pub json_events: u64,
    pub signature_candidates: u64,
    pub signature_events: u64,
}

static MSGPACK_CANDIDATES: AtomicU64 = AtomicU64::new(0);
static MSGPACK_EVENTS: AtomicU64 = AtomicU64::new(0);
static JSON_CANDIDATES: AtomicU64 = AtomicU64::new(0);
static JSON_EVENTS: AtomicU64 = AtomicU64::new(0);
static SIGNATURE_CANDIDATES: AtomicU64 = AtomicU64::new(0);
static SIGNATURE_EVENTS: AtomicU64 = AtomicU64::new(0);

/// Reset per-scan diagnostic counters.
pub fn reset_stats() {
    MSGPACK_CANDIDATES.store(0, Ordering::Relaxed);
    MSGPACK_EVENTS.store(0, Ordering::Relaxed);
    JSON_CANDIDATES.store(0, Ordering::Relaxed);
    JSON_EVENTS.store(0, Ordering::Relaxed);
    SIGNATURE_CANDIDATES.store(0, Ordering::Relaxed);
    SIGNATURE_EVENTS.store(0, Ordering::Relaxed);
}

/// Read the current diagnostic counters.
pub fn stats() -> ScanStats {
    ScanStats {
        msgpack_candidates: MSGPACK_CANDIDATES.load(Ordering::Relaxed),
        msgpack_events: MSGPACK_EVENTS.load(Ordering::Relaxed),
        json_candidates: JSON_CANDIDATES.load(Ordering::Relaxed),
        json_events: JSON_EVENTS.load(Ordering::Relaxed),
        signature_candidates: SIGNATURE_CANDIDATES.load(Ordering::Relaxed),
        signature_events: SIGNATURE_EVENTS.load(Ordering::Relaxed),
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
/// Candidate markers for order and logistics response objects.
///
/// The trailing quote is intentionally omitted so both quoted string ids and
/// Qianniu's numeric `bizOrderId`/`logisticsStatus` fields are detected.
pub const ORDER_FACT_SIGNATURES: [&[u8]; 5] = [
    b"\"bizOrderId\":",
    b"\"tradeSimpleList\":",
    b"\"logisticsStatus\":",
    b"\"orderId\":",
    b"\"mailNo\":",
];
/// Same candidate markers in UTF-16LE memory.
pub const ORDER_FACT_UTF16_SIGNATURES: [&[u8]; 3] = [
    b"\"\0o\0r\0d\0e\0r\0I\0d\0\"\0:\0",
    b"\"\0b\0i\0z\0O\0r\0d\0e\0r\0I\0d\0\"\0:\0",
    b"\"\0l\0o\0g\0i\0s\0t\0i\0c\0s\0S\0t\0a\0t\0u\0s\0\"\0:\0",
];
/// Fixed lab-record marker used by the synthetic Qianniu fixture.
pub const LAB_RECORD_SIGNATURE: &[u8] = b"QNLKMSG";
const LAB_RECORD_SIZE: usize = 256;

/// Scan one buffer for identity hints, chat messages and the lab fixture.
pub fn scan_buffer(
    config: &mut CollectorConfig,
    seen: &SeenCache,
    buffer: &[u8],
    base_address: u64,
    events: &mut Vec<PlatformEvent>,
) {
    identity::scan_buffer(config, buffer);
    if events.len() >= config.max_events_per_scan {
        return;
    }

    if !config.signature_text.trim().is_empty() {
        let signature = config.signature_text.trim().as_bytes();
        let positions = find_all(buffer, signature);
        SIGNATURE_CANDIDATES.fetch_add(positions.len() as u64, Ordering::Relaxed);
        for index in positions {
            let Some(event) = parse_lab_record(config, buffer, index, base_address + index as u64)
            else {
                continue;
            };
            if event.validate().is_ok() {
                SIGNATURE_EVENTS.fetch_add(1, Ordering::Relaxed);
                metrics::global().record_parse_hit("memory_signature");
                accept_event(seen, event, events);
                if events.len() >= config.max_events_per_scan {
                    return;
                }
            }
        }
    }

    if !config.json_parser_enabled {
        return;
    }

    let mut fact_attempts = 0usize;
    for pattern in ORDER_FACT_SIGNATURES {
        let positions = find_all(buffer, pattern);
        JSON_CANDIDATES.fetch_add(positions.len() as u64, Ordering::Relaxed);
        for index in positions {
            if fact_attempts >= 128 {
                break;
            }
            fact_attempts += 1;
            for event in parse_fact_events(
                config,
                buffer,
                index,
                buffer.len(),
                false,
                base_address + index as u64,
            ) {
                if event.validate().is_ok() {
                    JSON_EVENTS.fetch_add(1, Ordering::Relaxed);
                    metrics::global().record_parse_hit("memory_order_fact");
                    accept_event(seen, event, events);
                    if events.len() >= config.max_events_per_scan {
                        return;
                    }
                }
            }
        }
    }

    for pattern in ORDER_FACT_UTF16_SIGNATURES {
        let positions = find_all(buffer, pattern);
        JSON_CANDIDATES.fetch_add(positions.len() as u64, Ordering::Relaxed);
        for index in positions {
            if fact_attempts >= 128 {
                break;
            }
            fact_attempts += 1;
            for event in parse_fact_events(
                config,
                buffer,
                index,
                buffer.len(),
                true,
                base_address + index as u64,
            ) {
                if event.validate().is_ok() {
                    JSON_EVENTS.fetch_add(1, Ordering::Relaxed);
                    metrics::global().record_parse_hit("memory_order_fact");
                    accept_event(seen, event, events);
                    if events.len() >= config.max_events_per_scan {
                        return;
                    }
                }
            }
        }
    }

    let msgpack_positions = find_all(buffer, &MESSAGE_PACK_SIGNATURE);
    MSGPACK_CANDIDATES.fetch_add(msgpack_positions.len() as u64, Ordering::Relaxed);
    for index in msgpack_positions.into_iter().take(128) {
        if let Some(event) = parse_message_pack(
            config,
            buffer,
            index,
            buffer.len(),
            base_address + index as u64,
        ) {
            if event.validate().is_ok() {
                MSGPACK_EVENTS.fetch_add(1, Ordering::Relaxed);
                metrics::global().record_parse_hit("memory_msgpack");
                accept_event(seen, event, events);
                if events.len() >= config.max_events_per_scan {
                    return;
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
        for index in json_positions.into_iter().take(512) {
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
                    metrics::global().record_parse_hit("memory_json");
                    accept_event(seen, event, events);
                    if events.len() >= config.max_events_per_scan {
                        break;
                    }
                }
            }
        }
        if events.len() >= config.max_events_per_scan {
            break;
        }
    }
}

fn accept_event(seen: &SeenCache, event: PlatformEvent, events: &mut Vec<PlatformEvent>) {
    metrics::global().record_event_discovered();
    if seen.try_add(&event.event_id) {
        events.push(event);
    } else {
        metrics::global().record_event_deduplicated();
    }
}

/// Parse the fixed 256-byte lab fixture used by the compatibility harness.
pub fn parse_lab_record(
    config: &CollectorConfig,
    buffer: &[u8],
    offset: usize,
    address: u64,
) -> Option<PlatformEvent> {
    if offset + LAB_RECORD_SIZE > buffer.len() {
        return None;
    }
    let sequence = u64::from_le_bytes(buffer[offset + 8..offset + 16].try_into().ok()?);
    let ticks = i64::from_le_bytes(buffer[offset + 16..offset + 24].try_into().ok()?);
    let text_length = i32::from_le_bytes(buffer[offset + 32..offset + 36].try_into().ok()?);
    if sequence == 0 || !(0..=200).contains(&text_length) {
        return None;
    }
    if !(630_000_000_000_000_000..=690_000_000_000_000_000).contains(&ticks) {
        return None;
    }
    let text_start = offset + 36;
    let text_end = text_start + text_length as usize;
    if text_end > buffer.len() {
        return None;
    }
    let text = String::from_utf8_lossy(&buffer[text_start..text_end]).into_owned();
    let occurred_at = dotnet_ticks_to_rfc3339(ticks)?;
    let sequence_string = sequence.to_string();

    Some(PlatformEvent {
        schema_version: csagent_proto::PROTOCOL_VERSION.to_string(),
        event_id: format!("qn-lab-{sequence}"),
        message_type: "platform.message.created".to_string(),
        producer: "csagent-native-collector".to_string(),
        producer_instance: config.producer_instance.clone(),
        trace_id: None,
        causation_id: None,
        occurred_at: occurred_at.clone(),
        sent_at: occurred_at,
        sequence,
        idempotency_key: format!("qn-lab-{sequence}"),
        payload: PlatformEventPayload {
            platform: config.platform.clone(),
            shop_id: config.shop_id.clone(),
            account_id: Some(if config.operator_account.is_empty() {
                "lab-operator".to_string()
            } else {
                config.operator_account.clone()
            }),
            buyer_id: Some("lab-buyer".to_string()),
            customer_profile: None,
            conversation_id: Some("lab-conversation".to_string()),
            actor: Some(Actor {
                actor_type: "customer".to_string(),
                id: "lab-buyer".to_string(),
            }),
            message: Some(MessageContent {
                source_message_id: sequence_string.clone(),
                message_type: "text".to_string(),
                text,
                attachments: None,
            }),
            order: None,
            logistics: None,
            source: Some(serde_json::json!({
                "detection_source": "memory_signature",
                "memory_address": format!("{address:016x}"),
                "buyer_id": "lab-buyer",
                "direction": "in",
            })),
        },
    })
}

fn dotnet_ticks_to_rfc3339(ticks: i64) -> Option<String> {
    const DOTNET_UNIX_EPOCH_TICKS: i64 = 621_355_968_000_000_000;
    let milliseconds = ticks
        .checked_sub(DOTNET_UNIX_EPOCH_TICKS)?
        .checked_div(10_000)?;
    if milliseconds < 0 {
        return None;
    }
    Some(csagent_proto::unix_millis_to_rfc3339(milliseconds as u64))
}

fn find_all(haystack: &[u8], needle: &[u8]) -> Vec<usize> {
    if needle.is_empty() || haystack.len() < needle.len() {
        return Vec::new();
    }
    memchr::memmem::find_iter(haystack, needle).collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::CollectorConfig;
    use crate::normalize::dedup::SeenCache;

    #[test]
    fn deduplicates_events_across_overlapping_chunks() {
        let mut config = CollectorConfig::from_env();
        let seen = SeenCache::new(1000);
        let mut events = Vec::new();
        let buffer = [MESSAGE_PACK_SIGNATURE.as_slice(), b"no-message"].concat();
        scan_buffer(&mut config, &seen, &buffer, 0x1000, &mut events);
        scan_buffer(&mut config, &seen, &buffer, 0x1000, &mut events);

        assert!(events.is_empty());
        assert!(seen.is_empty());
    }

    #[test]
    fn parses_lab_record_and_respects_deduplication() {
        let mut config = CollectorConfig::from_env();
        config.signature_text = "QNLKMSG".to_string();
        let mut record = vec![0u8; 256];
        record[0..7].copy_from_slice(b"QNLKMSG");
        record[8..16].copy_from_slice(&42u64.to_le_bytes());
        let ticks = 637_000_000_000_000_000i64;
        record[16..24].copy_from_slice(&ticks.to_le_bytes());
        let text = b"lab hello";
        record[32..36].copy_from_slice(&(text.len() as i32).to_le_bytes());
        record[36..36 + text.len()].copy_from_slice(text);

        let seen = SeenCache::new(1000);
        let mut events = Vec::new();
        scan_buffer(&mut config, &seen, &record, 0x2000, &mut events);
        scan_buffer(&mut config, &seen, &record, 0x2000, &mut events);

        assert_eq!(events.len(), 1);
        assert_eq!(events[0].event_id, "qn-lab-42");
        assert_eq!(
            events[0].payload.message.as_ref().unwrap().text,
            "lab hello"
        );
        assert_eq!(events[0].occurred_at, "2019-07-29T12:26:40.000Z");
        assert_eq!(seen.len(), 1);
    }

    #[test]
    fn json_parser_can_be_disabled() {
        let mut config = CollectorConfig::from_env();
        config.json_parser_enabled = false;
        let seen = SeenCache::new(1000);
        let mut events = Vec::new();
        let buffer = [JSON_MID_SIGNATURE, b"x"].concat();
        scan_buffer(&mut config, &seen, &buffer, 0, &mut events);

        assert!(events.is_empty());
    }
}
