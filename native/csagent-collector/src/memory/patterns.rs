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
    metrics::global().reset_scan_phases();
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
pub const JSON_MESSAGE_ID_SIGNATURE: &[u8] = b"\"messageId\":\"";
pub const JSON_MSG_ID_SIGNATURE: &[u8] = b"\"msgId\":\"";
/// The same message-id marker in UTF-16LE memory.
pub const JSON_MID_UTF16_SIGNATURE: &[u8] = &[
    0x22, 0x00, 0x6d, 0x00, 0x69, 0x00, 0x64, 0x00, 0x22, 0x00, 0x3a, 0x00, 0x22, 0x00,
];
pub const JSON_MESSAGE_ID_UTF16_SIGNATURE: &[u8] = &[
    0x22, 0x00, 0x6d, 0x00, 0x65, 0x00, 0x73, 0x00, 0x73, 0x00, 0x61, 0x00, 0x67, 0x00, 0x65, 0x00,
    0x49, 0x00, 0x64, 0x00, 0x22, 0x00, 0x3a, 0x00, 0x22, 0x00,
];
pub const JSON_MSG_ID_UTF16_SIGNATURE: &[u8] = &[
    0x22, 0x00, 0x6d, 0x00, 0x73, 0x00, 0x67, 0x00, 0x49, 0x00, 0x64, 0x00, 0x22, 0x00, 0x3a, 0x00,
    0x22, 0x00,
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
    let identity_started = std::time::Instant::now();
    identity::scan_buffer(config, buffer);
    metrics::global().add_scan_phase_ms("identity", identity_started.elapsed().as_millis() as u64);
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

    let fact_started = std::time::Instant::now();
    let mut fact_attempts = 0usize;
    for pattern in ORDER_FACT_SIGNATURES {
        let positions = find_all_limited(buffer, pattern, 32);
        JSON_CANDIDATES.fetch_add(positions.len() as u64, Ordering::Relaxed);
        for index in positions {
            if fact_attempts >= 32 {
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
        let positions = find_all_limited(buffer, pattern, 32);
        JSON_CANDIDATES.fetch_add(positions.len() as u64, Ordering::Relaxed);
        for index in positions {
            if fact_attempts >= 32 {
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

    metrics::global().add_scan_phase_ms("fact", fact_started.elapsed().as_millis() as u64);
    scan_message_records(config, seen, buffer, base_address, events);
}

/// Scan a renderer/UI buffer for chat messages only (skip lab/order fact anchors).
pub fn scan_chat_buffer(
    config: &mut CollectorConfig,
    seen: &SeenCache,
    buffer: &[u8],
    base_address: u64,
    events: &mut Vec<PlatformEvent>,
) {
    if events.len() >= config.max_events_per_scan || !config.json_parser_enabled {
        return;
    }
    identity::scan_buffer(config, buffer);
    if events.len() >= config.max_events_per_scan {
        return;
    }
    scan_message_records(config, seen, buffer, base_address, events);
}

fn scan_message_records(
    config: &mut CollectorConfig,
    seen: &SeenCache,
    buffer: &[u8],
    base_address: u64,
    events: &mut Vec<PlatformEvent>,
) {
    let msgpack_started = std::time::Instant::now();
    let msgpack_positions = find_msgpack_candidates(buffer);
    MSGPACK_CANDIDATES.fetch_add(msgpack_positions.len() as u64, Ordering::Relaxed);
    metrics::global().record_msgpack_candidates(msgpack_positions.len() as u64);
    for (index, limit) in msgpack_positions {
        let Some(message_id) = quick_message_id(buffer, index, limit) else {
            continue;
        };
        if seen.contains(&format!("qn-{message_id}")) {
            continue;
        }
        if let Some(event) =
            parse_message_pack(config, buffer, index, limit, base_address + index as u64)
        {
            if event.validate().is_ok() {
                MSGPACK_EVENTS.fetch_add(1, Ordering::Relaxed);
                metrics::global().record_parse_hit("memory_msgpack");
                if event.is_operator_message() {
                    metrics::global().record_operator_event();
                }
                accept_event(seen, event, events);
                if events.len() >= config.max_events_per_scan {
                    return;
                }
            }
        }
    }

    metrics::global().add_scan_phase_ms("msgpack", msgpack_started.elapsed().as_millis() as u64);
    let json_started = std::time::Instant::now();
    let mut json_candidates: Vec<(usize, bool, bool)> = Vec::new();
    for (pattern, utf16, require_envelope) in [
        (JSON_SID_SIGNATURE, false, true),
        (JSON_MID_SIGNATURE, false, false),
        (JSON_MESSAGE_ID_SIGNATURE, false, false),
        (JSON_MSG_ID_SIGNATURE, false, false),
        (JSON_MID_UTF16_SIGNATURE, true, false),
        (JSON_MESSAGE_ID_UTF16_SIGNATURE, true, false),
        (JSON_MSG_ID_UTF16_SIGNATURE, true, false),
    ] {
        for index in find_all_limited(buffer, pattern, 1024) {
            json_candidates.push((index, utf16, require_envelope));
        }
    }
    json_candidates.sort_by_key(|(index, utf16, _)| (*utf16, *index));
    json_candidates.dedup_by_key(|(index, utf16, _)| (*utf16, *index));
    json_candidates.truncate(1024);
    JSON_CANDIDATES.fetch_add(json_candidates.len() as u64, Ordering::Relaxed);
    metrics::global().record_json_candidates(json_candidates.len() as u64);
    for (index, utf16, require_envelope) in json_candidates {
        if events.len() >= config.max_events_per_scan {
            break;
        }
        if !json_candidate_prefilter(buffer, index, buffer.len(), utf16, require_envelope) {
            continue;
        }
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
                if event.is_operator_message() {
                    metrics::global().record_operator_event();
                }
                accept_event(seen, event, events);
            }
        }
    }

    if events.len() < config.max_events_per_scan {
        let mut anchors = 0usize;
        for anchor in find_all_limited(buffer, b".PNM", 128) {
            if anchors >= 128 {
                break;
            }
            let start = anchor.saturating_sub(512);
            let stop = buffer.len().min(anchor + 512);
            let window = &buffer[start..stop];
            if !window.contains(&b'{')
                || !window.contains(&b'"')
                || !window_has_json_mid_marker(window, false)
            {
                continue;
            }
            if let Some(message_id) = quick_message_id(
                buffer,
                anchor.saturating_sub(96),
                (anchor + 4).min(buffer.len()),
            ) {
                if seen.contains(&format!("qn-{message_id}")) {
                    continue;
                }
            }
            anchors += 1;
            JSON_CANDIDATES.fetch_add(1, Ordering::Relaxed);
            if let Some(event) = parse_json_like(
                config,
                buffer,
                anchor,
                buffer.len(),
                false,
                base_address + anchor as u64,
                false,
            ) {
                if event.validate().is_ok() {
                    JSON_EVENTS.fetch_add(1, Ordering::Relaxed);
                    metrics::global().record_parse_hit("memory_json");
                    if event.is_operator_message() {
                        metrics::global().record_operator_event();
                    }
                    accept_event(seen, event, events);
                    if events.len() >= config.max_events_per_scan {
                        break;
                    }
                }
            }
        }
    }

    if events.len() < config.max_events_per_scan {
        let mut anchors = 0usize;
        for anchor in find_all_limited(buffer, b".\0P\0N\0M\0", 64) {
            if anchors >= 64 {
                break;
            }
            let start = anchor.saturating_sub(1024);
            let stop = buffer.len().min(anchor + 1024);
            let window = &buffer[start..stop];
            if !window.contains(&b'{')
                || !window.contains(&b'"')
                || !window_has_json_mid_marker(window, true)
            {
                continue;
            }
            anchors += 1;
            JSON_CANDIDATES.fetch_add(1, Ordering::Relaxed);
            if let Some(event) = parse_json_like(
                config,
                buffer,
                anchor,
                buffer.len(),
                true,
                base_address + anchor as u64,
                false,
            ) {
                if event.validate().is_ok() {
                    JSON_EVENTS.fetch_add(1, Ordering::Relaxed);
                    metrics::global().record_parse_hit("memory_json");
                    if event.is_operator_message() {
                        metrics::global().record_operator_event();
                    }
                    accept_event(seen, event, events);
                    if events.len() >= config.max_events_per_scan {
                        break;
                    }
                }
            }
        }
    }
    metrics::global().add_scan_phase_ms("json", json_started.elapsed().as_millis() as u64);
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

fn quick_message_id(buffer: &[u8], start: usize, end: usize) -> Option<String> {
    let end = end.min(buffer.len());
    if start >= end {
        return None;
    }
    let window = &buffer[start..end];
    let position = memchr::memmem::find(window, b".PNM")?;
    let id_end = position + 4;
    let mut id_start = position;
    while id_start > 0 {
        let byte = window[id_start - 1];
        if byte.is_ascii_alphanumeric() || matches!(byte, b'_' | b'-') {
            id_start -= 1;
        } else {
            break;
        }
    }
    let length = id_end - id_start;
    if length <= 4 || length > 96 {
        return None;
    }
    String::from_utf8(window[id_start..id_end].to_vec()).ok()
}

fn is_msgpack_map_header(byte: u8) -> bool {
    (0x80..=0x8f).contains(&byte) || byte == 0xde || byte == 0xdf
}

fn find_msgpack_candidates(buffer: &[u8]) -> Vec<(usize, usize)> {
    let mut positions: Vec<(usize, usize)> = Vec::new();
    let mut seen = std::collections::HashSet::new();
    for index in find_all_limited(buffer, &MESSAGE_PACK_SIGNATURE, 512) {
        if seen.insert(index) {
            positions.push((index, buffer.len().min(index + 32 * 1024)));
        }
    }
    for index in memchr::memchr_iter(0x82, buffer) {
        if positions.len() >= 1024 {
            break;
        }
        if index + 6 <= buffer.len()
            && buffer[index + 1] == 0x01
            && is_msgpack_map_header(buffer[index + 2])
            && buffer[index + 3] == 0x01
            && is_msgpack_map_header(buffer[index + 4])
            && buffer[index + 5] == 0x01
            && seen.insert(index)
        {
            positions.push((index, buffer.len().min(index + 32 * 1024)));
        }
    }
    for pattern in [&b".PNM"[..], &b"@cntaobao"[..]] {
        for (anchors, anchor) in memchr::memmem::find_iter(buffer, pattern).enumerate() {
            if anchors >= 1024 || positions.len() >= 4096 {
                break;
            }
            let lower = anchor.saturating_sub(1024);
            let mut starts = Vec::new();
            for index in (lower..anchor).rev() {
                if buffer.get(index) == Some(&0x01)
                    && index > 0
                    && is_msgpack_map_header(buffer[index - 1])
                {
                    starts.push(index - 1);
                    if starts.len() >= 3 {
                        break;
                    }
                }
            }
            for start in starts {
                if positions.len() >= 4096 {
                    break;
                }
                if seen.insert(start) {
                    positions.push((start, buffer.len().min(anchor + 16 * 1024)));
                }
            }
        }
    }
    positions
}

fn find_all(haystack: &[u8], needle: &[u8]) -> Vec<usize> {
    find_all_limited(haystack, needle, usize::MAX)
}

fn find_all_limited(haystack: &[u8], needle: &[u8], limit: usize) -> Vec<usize> {
    if needle.is_empty() || haystack.len() < needle.len() || limit == 0 {
        return Vec::new();
    }
    memchr::memmem::find_iter(haystack, needle)
        .take(limit)
        .collect()
}

fn window_has_json_mid_marker(window: &[u8], utf16: bool) -> bool {
    if utf16 {
        return memchr::memmem::find(window, b"m\0i\0d\0").is_some()
            || memchr::memmem::find(window, b"m\0e\0s\0s\0a\0g\0e\0I\0d\0").is_some()
            || memchr::memmem::find(window, b"m\0s\0g\0I\0d\0").is_some();
    }
    memchr::memmem::find(window, b"\"mid\"").is_some()
        || memchr::memmem::find(window, b"\"messageId\"").is_some()
        || memchr::memmem::find(window, b"\"msgId\"").is_some()
}

fn json_candidate_prefilter(
    buffer: &[u8],
    offset: usize,
    end: usize,
    utf16: bool,
    require_envelope: bool,
) -> bool {
    let back = if utf16 { 8192 } else { 4096 };
    let forward = if utf16 { 16384 } else { 8192 };
    let start = offset.saturating_sub(back);
    let stop = end.min(offset.saturating_add(forward));
    let raw = &buffer[start..stop];
    let has_marker = |marker: &[u8]| memchr::memmem::find(raw, marker).is_some();
    if utf16 {
        let has_mid = has_marker(b"m\0i\0d\0")
            || has_marker(b"m\0e\0s\0s\0a\0g\0e\0I\0d\0")
            || has_marker(b"m\0s\0g\0I\0d\0");
        if !has_mid {
            return false;
        }
        let has_envelope = has_marker(b"s\0i\0d\0")
            || has_marker(b"s\0e\0n\0d\0e\0r\0")
            || has_marker(b"r\0e\0c\0e\0i\0v\0e\0r\0");
        return has_envelope
            || (!require_envelope
                && (has_marker(b"c\0o\0n\0t\0e\0n\0t\0")
                    || has_marker(b"t\0e\0x\0t\0")
                    || has_marker(b"m\0e\0s\0s\0a\0g\0e\0")));
    }
    let has_mid =
        has_marker(b"\"mid\"") || has_marker(b"\"messageId\"") || has_marker(b"\"msgId\"");
    if !has_mid {
        return false;
    }
    has_marker(b"\"sid\"")
        || has_marker(b"\"sender\"")
        || has_marker(b"\"receiver\"")
        || (!require_envelope
            && (has_marker(b"\"content\"")
                || has_marker(b"\"text\"")
                || has_marker(b"\"message\"")))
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
    fn json_candidate_prefilter_keeps_valid_records_and_drops_noise() {
        let mut config = CollectorConfig::from_env();
        config.operator_account = "tb940472610424".into();
        config.operator_user_id = "2223362706600".into();
        config.collector_id = "collector-1".into();
        config.signature_text = String::new();

        let seen = SeenCache::new(1000);
        let mut events = Vec::new();
        let valid = r#"xx{"mid":"m-1","content":"你好","sid":"conv-1","sender":"buyer-1","receiver":"tb940472610424","timestamp":1794704327469}yy"#;
        scan_buffer(&mut config, &seen, valid.as_bytes(), 0x1000, &mut events);
        assert_eq!(events.len(), 1);
        assert_eq!(events[0].payload.message.as_ref().unwrap().text, "你好");

        let noise_seen = SeenCache::new(1000);
        let mut noise_events = Vec::new();
        let noise = r#"xx{"mid":"m-2","other":"noise"}yy"#;
        scan_buffer(
            &mut config,
            &noise_seen,
            noise.as_bytes(),
            0x2000,
            &mut noise_events,
        );
        assert!(noise_events.is_empty());
    }

    #[test]
    fn large_noisy_buffer_scans_without_pathological_decode() {
        let mut config = CollectorConfig::from_env();
        config.signature_text = String::new();
        let seen = SeenCache::new(100_000);
        let mut events = Vec::new();
        let mut buffer = vec![0u8; 4 * 1024 * 1024];
        let mut state = 0x1234_5678u64;
        for byte in buffer.iter_mut() {
            state ^= state << 13;
            state ^= state >> 7;
            state ^= state << 17;
            *byte = (state & 0xff) as u8;
        }
        for index in 0..512 {
            let offset = index * 8192 + 100;
            buffer[offset..offset + 9].copy_from_slice(b"@cntaobao");
            buffer[offset + 40..offset + 46].copy_from_slice(&MESSAGE_PACK_SIGNATURE);
            buffer[offset + 60..offset + 64].copy_from_slice(b".PNM");
        }
        let started = std::time::Instant::now();
        scan_buffer(&mut config, &seen, &buffer, 0x1000, &mut events);
        assert!(
            started.elapsed().as_secs() < 5,
            "scan took {:?}",
            started.elapsed()
        );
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
