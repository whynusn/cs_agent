//! Extract AliRender order cards from MTOP `trade.query` JSONP traffic.
//!
//! The request URL binds a JSONP callback to a conversation id (`_message_cid`)
//! and the buyer's encrypted token; the response carries the card fields and
//! the same encrypted token inside an operator action. Only a typed allowlist
//! of order fields leaves this module: receiver PII, cookies, signatures and
//! raw operator payloads are never copied into events.

use csagent_proto::{OrderFact, OrderItem, PlatformEvent};
use serde_json::Value;

use crate::config::CollectorConfig;
use crate::metrics;
use crate::normalize::dedup::SeenCache;
use crate::normalize::fact_events::{build_fact_event_with_meta, looks_like_numeric_id};

pub const TRADE_QUERY_API: &str = "mtop.taobao.qianniu.cs.trade.query";

const MAX_CARD_WINDOW_CHARS: usize = 64 * 1024;
const MAX_URL_WINDOW_BYTES: usize = 4 * 1024;
const MAX_BINDINGS: usize = 256;
const MAX_PENDING: usize = 256;
const MAX_ITEMS: usize = 50;

#[derive(Debug, Clone, PartialEq, Eq)]
struct RequestBinding {
    callback: String,
    security_buyer_uid: Option<String>,
    conversation_id: String,
    request_time_ms: u64,
    observed_seq: u64,
}

#[derive(Debug, Clone, PartialEq)]
struct PendingOrder {
    callback: String,
    encrypt_id: Option<String>,
    order: OrderFact,
    updated_at: Option<u64>,
    address: u64,
    process_id: u32,
    observed_seq: u64,
}

#[derive(Debug, Clone, PartialEq)]
struct ParsedCard {
    order: OrderFact,
    encrypt_id: Option<String>,
    updated_at: Option<u64>,
}

/// Stateful callback/token association cache shared across renderer processes.
#[derive(Debug, Default)]
pub struct OrderCardScanner {
    bindings: Vec<RequestBinding>,
    pending: Vec<PendingOrder>,
    next_seq: u64,
}

impl OrderCardScanner {
    /// Create an empty scanner.
    pub fn new() -> Self {
        Self::default()
    }

    /// Number of cached request bindings (diagnostics only).
    pub fn binding_count(&self) -> usize {
        self.bindings.len()
    }

    /// Number of orders waiting for a matching request binding (diagnostics only).
    pub fn pending_count(&self) -> usize {
        self.pending.len()
    }

    fn next_sequence(&mut self) -> u64 {
        self.next_seq = self.next_seq.wrapping_add(1);
        self.next_seq
    }

    #[allow(clippy::too_many_arguments)]
    fn record_binding(
        &mut self,
        callback: String,
        security_buyer_uid: Option<String>,
        conversation_id: String,
        request_time_ms: u64,
        config: &CollectorConfig,
        seen: &SeenCache,
        events: &mut Vec<PlatformEvent>,
    ) {
        let sequence = self.next_sequence();
        if let Some(existing) = self.bindings.iter_mut().find(|binding| {
            binding.callback == callback && binding.security_buyer_uid == security_buyer_uid
        }) {
            if request_time_ms == 0 || request_time_ms >= existing.request_time_ms {
                existing.conversation_id = conversation_id;
                existing.request_time_ms = request_time_ms;
                existing.observed_seq = sequence;
            }
        } else {
            self.bindings.push(RequestBinding {
                callback,
                security_buyer_uid,
                conversation_id,
                request_time_ms,
                observed_seq: sequence,
            });
            if self.bindings.len() > MAX_BINDINGS {
                if let Some(index) = self
                    .bindings
                    .iter()
                    .enumerate()
                    .min_by_key(|(_, binding)| (binding.request_time_ms, binding.observed_seq))
                    .map(|(index, _)| index)
                {
                    self.bindings.remove(index);
                }
            }
        }

        let pending = std::mem::take(&mut self.pending);
        let mut remaining = Vec::with_capacity(pending.len());
        for order in pending {
            match self.resolve(&order.callback, order.encrypt_id.as_deref()) {
                Some(conversation_id) => {
                    emit_order_card(config, seen, events, &conversation_id, &order);
                }
                None => remaining.push(order),
            }
        }
        self.pending = remaining;
    }

    #[allow(clippy::too_many_arguments)]
    fn record_response_order(
        &mut self,
        callback: String,
        encrypt_id: Option<String>,
        order: OrderFact,
        updated_at: Option<u64>,
        address: u64,
        process_id: u32,
        config: &CollectorConfig,
        seen: &SeenCache,
        events: &mut Vec<PlatformEvent>,
    ) {
        if let Some(conversation_id) = self.resolve(&callback, encrypt_id.as_deref()) {
            let pending = PendingOrder {
                callback,
                encrypt_id,
                order,
                updated_at,
                address,
                process_id,
                observed_seq: 0,
            };
            emit_order_card(config, seen, events, &conversation_id, &pending);
            return;
        }

        let sequence = self.next_sequence();
        if let Some(existing) = self.pending.iter_mut().find(|pending| {
            pending.callback == callback
                && pending.encrypt_id == encrypt_id
                && pending.order.order_id == order.order_id
        }) {
            existing.order = order;
            existing.updated_at = updated_at;
            existing.address = address;
            existing.process_id = process_id;
            existing.observed_seq = sequence;
            return;
        }
        self.pending.push(PendingOrder {
            callback,
            encrypt_id,
            order,
            updated_at,
            address,
            process_id,
            observed_seq: sequence,
        });
        if self.pending.len() > MAX_PENDING {
            if let Some(index) = self
                .pending
                .iter()
                .enumerate()
                .min_by_key(|(_, pending)| pending.observed_seq)
                .map(|(index, _)| index)
            {
                self.pending.remove(index);
            }
        }
    }

    fn resolve(&self, callback: &str, encrypt_id: Option<&str>) -> Option<String> {
        if let Some(encrypt_id) = encrypt_id {
            return self
                .bindings
                .iter()
                .filter(|binding| {
                    binding.callback == callback
                        && binding.security_buyer_uid.as_deref() == Some(encrypt_id)
                })
                .max_by_key(|binding| (binding.request_time_ms, binding.observed_seq))
                .map(|binding| binding.conversation_id.clone());
        }
        let matches: Vec<&RequestBinding> = self
            .bindings
            .iter()
            .filter(|binding| binding.callback == callback)
            .collect();
        let first = matches.first()?;
        if matches
            .iter()
            .all(|binding| binding.conversation_id == first.conversation_id)
        {
            matches
                .iter()
                .max_by_key(|binding| (binding.request_time_ms, binding.observed_seq))
                .map(|binding| binding.conversation_id.clone())
        } else {
            None
        }
    }
}

/// Scan one renderer memory buffer for trade.query requests and JSONP responses.
pub fn scan_order_cards(
    config: &CollectorConfig,
    seen: &SeenCache,
    buffer: &[u8],
    base_address: u64,
    process_id: u32,
    scanner: &mut OrderCardScanner,
    events: &mut Vec<PlatformEvent>,
) {
    if !config.json_parser_enabled {
        return;
    }
    for position in memchr::memmem::find_iter(buffer, TRADE_QUERY_API.as_bytes()) {
        if events.len() >= config.max_events_per_scan {
            return;
        }
        parse_card_marker(
            config,
            seen,
            buffer,
            position,
            false,
            base_address,
            process_id,
            scanner,
            events,
        );
    }

    let utf16_marker: Vec<u8> = TRADE_QUERY_API.bytes().flat_map(|byte| [byte, 0]).collect();
    for position in memchr::memmem::find_iter(buffer, &utf16_marker) {
        if events.len() >= config.max_events_per_scan {
            return;
        }
        parse_card_marker(
            config,
            seen,
            buffer,
            position,
            true,
            base_address,
            process_id,
            scanner,
            events,
        );
    }
}

#[allow(clippy::too_many_arguments)]
fn parse_card_marker(
    config: &CollectorConfig,
    seen: &SeenCache,
    buffer: &[u8],
    offset: usize,
    utf16: bool,
    base_address: u64,
    process_id: u32,
    scanner: &mut OrderCardScanner,
    events: &mut Vec<PlatformEvent>,
) {
    let Some((text, marker_offset)) = decode_card_window(buffer, offset, buffer.len(), utf16)
    else {
        return;
    };
    if let Some((callback, security_buyer_uid, conversation_id, request_time_ms)) =
        parse_request_binding(&text, marker_offset)
    {
        scanner.record_binding(
            callback,
            security_buyer_uid,
            conversation_id,
            request_time_ms,
            config,
            seen,
            events,
        );
    }
    if let Some((callback, cards)) = parse_response_cards(&text, marker_offset) {
        let address = base_address.saturating_add(offset as u64);
        for card in cards {
            scanner.record_response_order(
                callback.clone(),
                card.encrypt_id,
                card.order,
                card.updated_at,
                address,
                process_id,
                config,
                seen,
                events,
            );
            if events.len() >= config.max_events_per_scan {
                break;
            }
        }
    }
}

fn decode_card_window(
    buffer: &[u8],
    offset: usize,
    end: usize,
    utf16: bool,
) -> Option<(String, usize)> {
    let end = end.min(buffer.len());
    if offset >= end {
        return None;
    }
    let start = offset.saturating_sub(MAX_URL_WINDOW_BYTES);
    let stop = end.min(offset.saturating_add(MAX_CARD_WINDOW_CHARS));
    if !utf16 {
        let bytes = &buffer[start..stop];
        let text = String::from_utf8_lossy(bytes).into_owned();
        let marker_offset = String::from_utf8_lossy(&buffer[start..offset]).len();
        return Some((text, marker_offset));
    }

    let aligned_start = start - start % 2;
    let aligned_stop = stop - (stop - aligned_start) % 2;
    if aligned_stop <= aligned_start || offset < aligned_start {
        return None;
    }
    let bytes = &buffer[aligned_start..aligned_stop];
    let mut units = Vec::with_capacity(bytes.len() / 2);
    for pair in bytes.chunks_exact(2) {
        units.push(u16::from_le_bytes([pair[0], pair[1]]));
    }
    let text = String::from_utf16_lossy(&units);
    let marker_stop = offset.min(aligned_stop);
    let prefix_units: Vec<u16> = buffer[aligned_start..marker_stop]
        .chunks_exact(2)
        .map(|pair| u16::from_le_bytes([pair[0], pair[1]]))
        .collect();
    let marker_offset = String::from_utf16_lossy(&prefix_units).len();
    Some((text, marker_offset))
}

fn parse_request_binding(
    text: &str,
    marker_offset: usize,
) -> Option<(String, Option<String>, String, u64)> {
    let bytes = text.as_bytes();
    if marker_offset >= bytes.len() {
        return None;
    }
    let mut url_start = marker_offset;
    let min_start = marker_offset.saturating_sub(MAX_URL_WINDOW_BYTES);
    while url_start > min_start && !is_url_boundary(bytes[url_start - 1]) {
        url_start -= 1;
    }
    let mut url_end = marker_offset;
    let max_end = (marker_offset + MAX_URL_WINDOW_BYTES).min(bytes.len());
    while url_end < max_end && !is_url_boundary(bytes[url_end]) {
        url_end += 1;
    }
    let url = String::from_utf8_lossy(&bytes[url_start..url_end]);

    let mut callback = None;
    let mut data_value = None;
    let mut request_time_ms = 0u64;
    for part in url.split('&') {
        let part = part.trim_start_matches(['?', '#']);
        let Some((key, value)) = part.split_once('=') else {
            continue;
        };
        match key {
            "callback" => {
                if let Some(digits) = value.strip_prefix("mtopjsonp") {
                    let digits_len = digits
                        .bytes()
                        .take_while(|byte| byte.is_ascii_digit())
                        .count();
                    if digits_len == 0 || digits_len != digits.len() || digits_len > 6 {
                        return None;
                    }
                    callback = Some(format!("mtopjsonp{}", &digits[..digits_len]));
                }
            }
            "data" => data_value = Some(value),
            "t" if value.len() <= 20 && value.bytes().all(|byte| byte.is_ascii_digit()) => {
                request_time_ms = value.parse::<u64>().unwrap_or(0);
            }
            _ => {}
        }
    }
    let callback = callback?;
    let data_value = data_value?;
    if data_value.is_empty() || data_value.len() > 4096 {
        return None;
    }
    let decoded = percent_decode(data_value)?;
    let decoded = String::from_utf8(decoded).ok()?;
    let data: Value = serde_json::from_str(&decoded).ok()?;
    let map = data.as_object()?;
    let conversation_id = map.get("_message_cid")?.as_str()?.trim();
    if !valid_card_conversation(conversation_id) {
        return None;
    }
    let security_buyer_uid = map
        .get("securityBuyerUid")
        .and_then(Value::as_str)
        .and_then(valid_encrypt_token);
    Some((
        callback,
        security_buyer_uid,
        conversation_id.to_string(),
        request_time_ms,
    ))
}

fn is_url_boundary(byte: u8) -> bool {
    byte <= 0x20 || matches!(byte, b'"' | b'\'' | b'<' | b'>' | b'{' | b'}' | b'\\')
}

fn percent_decode(input: &str) -> Option<Vec<u8>> {
    let bytes = input.as_bytes();
    let mut output = Vec::with_capacity(bytes.len());
    let mut index = 0usize;
    while index < bytes.len() {
        match bytes[index] {
            b'%' => {
                if index + 2 >= bytes.len() {
                    return None;
                }
                let high = hex_value(bytes[index + 1])?;
                let low = hex_value(bytes[index + 2])?;
                output.push((high << 4) | low);
                index += 3;
            }
            b'+' => {
                output.push(b' ');
                index += 1;
            }
            byte => {
                output.push(byte);
                index += 1;
            }
        }
    }
    Some(output)
}

fn hex_value(byte: u8) -> Option<u8> {
    match byte {
        b'0'..=b'9' => Some(byte - b'0'),
        b'a'..=b'f' => Some(byte - b'a' + 10),
        b'A'..=b'F' => Some(byte - b'A' + 10),
        _ => None,
    }
}

fn parse_response_cards(text: &str, marker_offset: usize) -> Option<(String, Vec<ParsedCard>)> {
    let bytes = text.as_bytes();
    let lower = marker_offset.saturating_sub(MAX_URL_WINDOW_BYTES);
    for start in (lower..=marker_offset).rev() {
        if bytes.get(start) != Some(&b'{') {
            continue;
        }
        let Some(end) = balanced_end(text, start, MAX_CARD_WINDOW_CHARS) else {
            continue;
        };
        if end < marker_offset {
            continue;
        }
        let Some(candidate) = text.get(start..end) else {
            continue;
        };
        let Ok(object) = serde_json::from_str::<Value>(candidate) else {
            continue;
        };
        if object.get("api").and_then(Value::as_str) != Some(TRADE_QUERY_API) {
            continue;
        }
        let callback = find_jsonp_callback(text, start)?;
        let cards = parse_orders_object(&object);
        if cards.is_empty() {
            return None;
        }
        return Some((callback, cards));
    }
    None
}

fn find_jsonp_callback(text: &str, json_start: usize) -> Option<String> {
    let lower = json_start.saturating_sub(80);
    let prefix = text.get(lower..json_start)?;
    let marker = "mtopjsonp";
    let relative = prefix.rfind(marker)?;
    let after = &prefix[relative + marker.len()..];
    let digits_len = after
        .bytes()
        .take_while(|byte| byte.is_ascii_digit())
        .count();
    if digits_len == 0 || digits_len > 6 {
        return None;
    }
    let callback = format!("mtopjsonp{}", &after[..digits_len]);
    let rest = after[digits_len..].trim_start();
    if !rest.starts_with('(') {
        return None;
    }
    Some(callback)
}

fn parse_orders_object(object: &Value) -> Vec<ParsedCard> {
    let Some(orders) = object
        .get("data")
        .and_then(|data| data.get("orders"))
        .and_then(Value::as_array)
    else {
        return Vec::new();
    };
    orders
        .iter()
        .take(20)
        .filter_map(parse_order_card)
        .collect()
}

fn parse_order_card(value: &Value) -> Option<ParsedCard> {
    let map = value.as_object()?;
    let order_id = scalar_id(map.get("bizOrderId"))?;
    if !looks_like_numeric_id(&order_id) {
        return None;
    }
    let status = map_card_status(map);
    let amount = decimal_value(map.get("orderPrice")).or_else(|| decimal_value(map.get("price")));
    let created_at = normalize_datetime(map.get("createTime"));
    let pay_time = normalize_datetime(map.get("payTime"));

    let mut product_ids = Vec::new();
    let mut items = Vec::new();
    if let Some(item_list) = map.get("itemList").and_then(Value::as_array) {
        for item in item_list.iter().take(MAX_ITEMS) {
            let Some(item_map) = item.as_object() else {
                continue;
            };
            let Some(product_id) =
                scalar_id(item_map.get("auctionId")).or_else(|| scalar_id(item_map.get("itemId")))
            else {
                continue;
            };
            if !looks_like_numeric_id(&product_id) {
                continue;
            }
            let title = clean_optional_text(item_map.get("auctionTitle"))
                .or_else(|| clean_optional_text(item_map.get("itemTitle")))
                .unwrap_or_default();
            let price = decimal_value(item_map.get("auctionPrice"))
                .or_else(|| decimal_value(item_map.get("price")));
            let quantity = quantity_value(item_map.get("buyAmount"))
                .or_else(|| quantity_value(item_map.get("quantity")));
            if !product_ids.contains(&product_id) {
                product_ids.push(product_id.clone());
            }
            items.push(OrderItem {
                product_id,
                title: truncate_chars(&title, 200),
                price,
                quantity,
            });
        }
    }

    let encrypt_id = extract_encrypt_id(map);
    let updated_at =
        parse_china_datetime_millis(&created_at).or_else(|| parse_china_datetime_millis(&pay_time));
    Some(ParsedCard {
        order: OrderFact {
            order_id,
            status,
            product_ids,
            amount,
            pay_time,
            created_at,
            items,
        },
        encrypt_id,
        updated_at,
    })
}

fn map_card_status(map: &serde_json::Map<String, Value>) -> String {
    for key in ["cardTypeText", "category", "cardType"] {
        let Some(raw) = map.get(key).and_then(Value::as_str) else {
            continue;
        };
        let trimmed = raw.trim();
        if trimmed.is_empty() {
            continue;
        }
        let mapped = match trimmed {
            "待付款" | "WAIT_BUYER_PAY" | "WAIT_BUYER_PAY_ENUM" => "WAIT_BUYER_PAY",
            "待发货" | "UNDELIVERED_TRADE_ENUM" | "WAIT_SELLER_SEND_GOODS" => {
                "WAIT_SELLER_SEND_GOODS"
            }
            "待收货" | "WAIT_BUYER_RECEIVE" | "WAIT_BUYER_RECEIVE_ENUM" => "WAIT_BUYER_RECEIVE",
            "交易成功" | "已完成" | "TRADE_SUCCESS" | "TRADE_FINISHED" | "COMPLETED" => {
                "COMPLETED"
            }
            "交易关闭" | "已关闭" | "TRADE_CLOSED" | "CLOSED" => "CLOSED",
            other => other,
        };
        let safe = sanitize_status(mapped);
        if !safe.is_empty() {
            return safe;
        }
    }
    String::new()
}

fn sanitize_status(value: &str) -> String {
    let cleaned: String = value
        .chars()
        .filter(|character| !character.is_control())
        .collect();
    let cleaned = cleaned.trim();
    if cleaned.is_empty() || cleaned.chars().count() > 40 {
        return String::new();
    }
    cleaned.to_string()
}

fn extract_encrypt_id(map: &serde_json::Map<String, Value>) -> Option<String> {
    if let Some(value) = map
        .get("encryptId")
        .and_then(Value::as_str)
        .and_then(valid_encrypt_token)
    {
        return Some(value);
    }
    let operators = map.get("operators")?.as_array()?;
    for operator in operators.iter().take(32) {
        let Some(operator_map) = operator.as_object() else {
            continue;
        };
        if let Some(action) = operator_map.get("action") {
            if let Some(value) = encrypt_from_value(action, 0) {
                return Some(value);
            }
        }
        if let Some(param) = operator_map.get("param") {
            if let Some(value) = encrypt_from_value(param, 0) {
                return Some(value);
            }
        }
    }
    None
}

fn encrypt_from_value(value: &Value, depth: usize) -> Option<String> {
    if depth > 3 {
        return None;
    }
    match value {
        Value::Object(map) => {
            if let Some(value) = map
                .get("encryptId")
                .and_then(Value::as_str)
                .and_then(valid_encrypt_token)
            {
                return Some(value);
            }
            map.get("param")
                .and_then(|param| encrypt_from_value(param, depth + 1))
        }
        Value::String(text) if text.len() <= 8192 => {
            let parsed = serde_json::from_str::<Value>(text).ok()?;
            encrypt_from_value(&parsed, depth + 1)
        }
        _ => None,
    }
}

fn valid_encrypt_token(value: &str) -> Option<String> {
    let trimmed = value.trim();
    if !(8..=128).contains(&trimmed.len()) {
        return None;
    }
    if !trimmed
        .bytes()
        .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_'))
    {
        return None;
    }
    Some(trimmed.to_string())
}

fn valid_card_conversation(value: &str) -> bool {
    if value.is_empty()
        || value.len() > 128
        || value
            .chars()
            .any(|character| character.is_control() || character.is_whitespace())
    {
        return false;
    }
    let Some((buyer_id, rest)) = value.split_once(".1-") else {
        return false;
    };
    let Some((seller_id, tail)) = rest.split_once(".1#") else {
        return false;
    };
    looks_like_numeric_id(buyer_id)
        && looks_like_numeric_id(seller_id)
        && !tail.is_empty()
        && tail.len() <= 64
}

fn scalar_id(value: Option<&Value>) -> Option<String> {
    match value? {
        Value::String(text) => {
            let trimmed = text.trim();
            (!trimmed.is_empty()).then(|| trimmed.to_string())
        }
        Value::Number(number) => number.as_u64().map(|value| value.to_string()),
        _ => None,
    }
}

fn clean_optional_text(value: Option<&Value>) -> Option<String> {
    let text = value?.as_str()?;
    let cleaned: String = text
        .chars()
        .filter(|character| !character.is_control())
        .collect();
    let trimmed = cleaned.trim();
    (!trimmed.is_empty()).then(|| trimmed.to_string())
}

fn truncate_chars(value: &str, limit: usize) -> String {
    value.chars().take(limit).collect()
}

fn decimal_value(value: Option<&Value>) -> Option<f64> {
    let number = match value? {
        Value::Number(number) => number.as_f64()?,
        Value::String(text) => text.trim().parse::<f64>().ok()?,
        _ => return None,
    };
    (number.is_finite() && (0.0..=1_000_000_000.0).contains(&number)).then_some(number)
}

fn quantity_value(value: Option<&Value>) -> Option<u64> {
    let quantity = match value? {
        Value::Number(number) => number.as_u64()?,
        Value::String(text) => text.trim().parse::<u64>().ok()?,
        _ => return None,
    };
    (quantity <= 1_000_000).then_some(quantity)
}

fn normalize_datetime(value: Option<&Value>) -> String {
    let Some(raw) = value.and_then(Value::as_str) else {
        return String::new();
    };
    let raw = raw.trim();
    if raw.len() != 19 {
        return String::new();
    }
    let bytes = raw.as_bytes();
    if bytes[4] != b'-'
        || bytes[7] != b'-'
        || bytes[10] != b' '
        || bytes[13] != b':'
        || bytes[16] != b':'
    {
        return String::new();
    }
    for index in [0, 1, 2, 3, 5, 6, 8, 9, 11, 12, 14, 15, 17, 18] {
        if !bytes[index].is_ascii_digit() {
            return String::new();
        }
    }
    let parse_part =
        |range: std::ops::Range<usize>| raw.get(range).and_then(|part| part.parse::<u32>().ok());
    let Some(year) = parse_part(0..4) else {
        return String::new();
    };
    let Some(month) = parse_part(5..7) else {
        return String::new();
    };
    let Some(day) = parse_part(8..10) else {
        return String::new();
    };
    let Some(hour) = parse_part(11..13) else {
        return String::new();
    };
    let Some(minute) = parse_part(14..16) else {
        return String::new();
    };
    let Some(second) = parse_part(17..19) else {
        return String::new();
    };
    if !(1..=12).contains(&month)
        || day == 0
        || day > days_in_month(year, month)
        || hour > 23
        || minute > 59
        || second > 59
    {
        return String::new();
    }
    raw.to_string()
}

fn days_in_month(year: u32, month: u32) -> u32 {
    match month {
        1 | 3 | 5 | 7 | 8 | 10 | 12 => 31,
        4 | 6 | 9 | 11 => 30,
        2 if year % 4 == 0 && (year % 100 != 0 || year % 400 == 0) => 29,
        2 => 28,
        _ => 0,
    }
}

fn parse_china_datetime_millis(value: &str) -> Option<u64> {
    let normalized = normalize_datetime(Some(&Value::String(value.to_string())));
    if normalized.is_empty() {
        return None;
    }
    let year = normalized[0..4].parse::<i64>().ok()?;
    let month = normalized[5..7].parse::<i64>().ok()?;
    let day = normalized[8..10].parse::<i64>().ok()?;
    let hour = normalized[11..13].parse::<i64>().ok()?;
    let minute = normalized[14..16].parse::<i64>().ok()?;
    let second = normalized[17..19].parse::<i64>().ok()?;
    let seconds = days_from_civil(year, month, day)
        .checked_mul(86_400)?
        .checked_add(hour * 3600 + minute * 60 + second)?
        .checked_sub(8 * 3600)?;
    if seconds < 0 {
        return None;
    }
    (seconds as u64).checked_mul(1000)
}

fn days_from_civil(year: i64, month: i64, day: i64) -> i64 {
    let year = year - if month <= 2 { 1 } else { 0 };
    let era = if year >= 0 { year } else { year - 399 } / 400;
    let year_of_era = year - era * 400;
    let month_prime = month + if month > 2 { -3 } else { 9 };
    let day_of_year = (153 * month_prime + 2) / 5 + day - 1;
    let day_of_era = year_of_era * 365 + year_of_era / 4 - year_of_era / 100 + day_of_year;
    era * 146_097 + day_of_era - 719_468
}

fn balanced_end(text: &str, start: usize, limit: usize) -> Option<usize> {
    let bytes = text.as_bytes();
    let mut depth = 0usize;
    let mut quoted = false;
    let mut escaped = false;
    let max = start.saturating_add(limit).min(bytes.len());
    for (index, byte) in bytes.iter().enumerate().take(max).skip(start) {
        let byte = *byte;
        if quoted {
            if escaped {
                escaped = false;
            } else if byte == b'\\' {
                escaped = true;
            } else if byte == b'"' {
                quoted = false;
            }
            continue;
        }
        match byte {
            b'"' => quoted = true,
            b'{' => depth += 1,
            b'}' => {
                depth = depth.checked_sub(1)?;
                if depth == 0 {
                    return Some(index + 1);
                }
            }
            _ => {}
        }
    }
    None
}

fn emit_order_card(
    config: &CollectorConfig,
    seen: &SeenCache,
    events: &mut Vec<PlatformEvent>,
    conversation_id: &str,
    pending: &PendingOrder,
) {
    let account_id = config.operator_account.trim();
    if account_id.is_empty() {
        return;
    }
    let Some(event) = build_fact_event_with_meta(
        config,
        account_id,
        None,
        conversation_id,
        pending.updated_at,
        "order",
        "platform.order.updated",
        Some(pending.order.clone()),
        None,
        pending.address,
        "memory_order_card",
        Some(pending.process_id),
    ) else {
        return;
    };
    if event.validate().is_ok() {
        metrics::global().record_parse_hit("memory_order_card");
        accept_event(seen, event, events);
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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::CollectorConfig;
    use serde_json::json;

    const CONVERSATION_A: &str = "2220000000001.1-2230000000003.1#11001@cntaobao";
    const CONVERSATION_B: &str = "2220000000002.1-2230000000003.1#11001@cntaobao";
    const UID_A: &str = "SyntheticBuyerTokenA1234567890";
    const UID_B: &str = "SyntheticBuyerTokenB1234567890";

    fn config() -> CollectorConfig {
        let mut config = CollectorConfig::from_env();
        config.shop_id = "shop-test".to_string();
        config.operator_account = "operator-test".to_string();
        config.producer_instance = "vm-test".to_string();
        config
    }

    fn percent_encode_for_test(input: &str) -> String {
        let mut output = String::new();
        for byte in input.as_bytes() {
            if byte.is_ascii_alphanumeric() || matches!(*byte, b'_' | b'-' | b'.' | b'~') {
                output.push(*byte as char);
            } else {
                output.push_str(&format!("%{byte:02X}"));
            }
        }
        output
    }

    fn request_url(callback: &str, conversation_id: &str, uid: &str) -> String {
        request_url_at(callback, conversation_id, uid, 1_798_119_956_242)
    }

    fn request_url_at(callback: &str, conversation_id: &str, uid: &str, t: u64) -> String {
        let data = json!({
            "securityBuyerUid": uid,
            "_message_cid": conversation_id,
        })
        .to_string();
        format!(
            "https://h5api.m.taobao.com/h5/{TRADE_QUERY_API}/1.0/?jsv=2.6.1&t={t}&sign=ignored-secret&api={TRADE_QUERY_API}&callback={callback}&data={}",
            percent_encode_for_test(&data)
        )
    }

    fn response_jsonp(callback: &str, order_id: &str, uid: &str) -> String {
        let response = json!({
            "api": TRADE_QUERY_API,
            "data": {
                "orders": [{
                    "bizOrderId": order_id,
                    "cardTypeText": "待发货",
                    "orderPrice": "10.00",
                    "price": 10.0,
                    "createTime": "2026-12-24 21:35:14",
                    "payTime": "2026-12-24 21:35:18",
                    "itemList": [{
                        "auctionId": "1078791908510",
                        "auctionTitle": "测试商品",
                        "auctionPrice": "10.00",
                        "buyAmount": 1,
                        "picUrl": "https://example.invalid/private.png"
                    }],
                    "operators": [{
                        "action": json!({
                            "param": json!({
                                "bizOrderId": order_id,
                                "encryptId": uid,
                            }).to_string(),
                            "type": "mtop",
                            "target": "mtop.taobao.bcpush.order.check.card.send?v=2.0"
                        }).to_string(),
                        "type": "mtop"
                    }],
                    "receiverAddress": "private address",
                    "receiverName": "private name",
                    "receiverMobilePhone": "13800000000"
                }]
            },
            "ret": ["SUCCESS"],
            "v": "2.0"
        });
        format!("{callback}({response})")
    }

    fn scan(
        scanner: &mut OrderCardScanner,
        seen: &SeenCache,
        config: &CollectorConfig,
        bytes: &[u8],
    ) -> Vec<PlatformEvent> {
        let mut events = Vec::new();
        scan_order_cards(config, seen, bytes, 0x1000, 4242, scanner, &mut events);
        events
    }

    #[test]
    fn associates_trade_query_card_with_request_conversation() {
        let config = config();
        let seen = SeenCache::new(100);
        let mut scanner = OrderCardScanner::new();
        let buffer = format!(
            "{}\0\0{}",
            request_url("mtopjsonp7", CONVERSATION_A, UID_A),
            response_jsonp("mtopjsonp7", "20261224000001", UID_A)
        );

        let events = scan(&mut scanner, &seen, &config, buffer.as_bytes());

        assert_eq!(events.len(), 1);
        let event = &events[0];
        assert!(event.validate().is_ok());
        assert_eq!(
            event.payload.conversation_id.as_deref(),
            Some(CONVERSATION_A)
        );
        assert_eq!(event.payload.account_id.as_deref(), Some("operator-test"));
        assert_eq!(event.occurred_at, "2026-12-24T13:35:14.000Z");
        let order = event.payload.order.as_ref().expect("order");
        assert_eq!(order.order_id, "20261224000001");
        assert_eq!(order.status, "WAIT_SELLER_SEND_GOODS");
        assert_eq!(order.amount, Some(10.0));
        assert_eq!(order.product_ids, vec!["1078791908510"]);
        assert_eq!(order.pay_time, "2026-12-24 21:35:18");
        assert_eq!(order.created_at, "2026-12-24 21:35:14");
        assert_eq!(order.items.len(), 1);
        assert_eq!(order.items[0].product_id, "1078791908510");
        assert_eq!(order.items[0].title, "测试商品");
        assert_eq!(order.items[0].price, Some(10.0));
        assert_eq!(order.items[0].quantity, Some(1));
        let source = event.payload.source.as_ref().expect("source");
        assert_eq!(source["detection_source"], "memory_order_card");
        assert_eq!(source["process_pid"], 4242);
        let serialized = serde_json::to_string(event).expect("serialize event");
        for forbidden in [
            "private address",
            "private name",
            "13800000000",
            "private.png",
            "ignored-secret",
            UID_A,
        ] {
            assert!(!serialized.contains(forbidden), "leaked {forbidden}");
        }
        assert!(
            !serialized.contains("encryptId"),
            "join token must not be copied"
        );

        assert!(scan(&mut scanner, &seen, &config, buffer.as_bytes()).is_empty());
    }

    #[test]
    fn utf16_request_and_response_are_extracted() {
        let config = config();
        let seen = SeenCache::new(100);
        let mut scanner = OrderCardScanner::new();
        let text = format!(
            "{}\0{}",
            request_url("mtopjsonp12", CONVERSATION_A, UID_A),
            response_jsonp("mtopjsonp12", "20261224000001", UID_A)
        );
        let bytes: Vec<u8> = text.encode_utf16().flat_map(u16::to_le_bytes).collect();

        let events = scan(&mut scanner, &seen, &config, &bytes);

        assert_eq!(events.len(), 1);
        let order = events[0].payload.order.as_ref().expect("order");
        assert_eq!(order.order_id, "20261224000001");
        assert_eq!(order.amount, Some(10.0));
        assert_eq!(
            events[0].payload.conversation_id.as_deref(),
            Some(CONVERSATION_A)
        );
    }

    #[test]
    fn pending_response_resolves_when_request_arrives_later() {
        let config = config();
        let seen = SeenCache::new(100);
        let mut scanner = OrderCardScanner::new();
        let response = response_jsonp("mtopjsonp21", "20261224000002", UID_A);

        let first = scan(&mut scanner, &seen, &config, response.as_bytes());
        assert!(first.is_empty());
        assert_eq!(scanner.pending_count(), 1);

        let request = request_url("mtopjsonp21", CONVERSATION_A, UID_A);
        let second = scan(&mut scanner, &seen, &config, request.as_bytes());
        assert_eq!(second.len(), 1);
        assert_eq!(
            second[0].payload.conversation_id.as_deref(),
            Some(CONVERSATION_A)
        );
        assert_eq!(scanner.pending_count(), 0);
    }

    #[test]
    fn callback_reuse_requires_matching_encrypt_token() {
        let config = config();
        let seen = SeenCache::new(100);
        let mut scanner = OrderCardScanner::new();
        let requests = format!(
            "{}\0{}\0",
            request_url("mtopjsonp5", CONVERSATION_A, UID_A),
            request_url("mtopjsonp5", CONVERSATION_B, UID_B)
        );
        assert!(scan(&mut scanner, &seen, &config, requests.as_bytes()).is_empty());

        let response_b = response_jsonp("mtopjsonp5", "20261224000003", UID_B);
        let events = scan(&mut scanner, &seen, &config, response_b.as_bytes());
        assert_eq!(events.len(), 1);
        assert_eq!(
            events[0].payload.conversation_id.as_deref(),
            Some(CONVERSATION_B)
        );

        let response_a = response_jsonp("mtopjsonp5", "20261224000004", UID_A);
        let events = scan(&mut scanner, &seen, &config, response_a.as_bytes());
        assert_eq!(events.len(), 1);
        assert_eq!(
            events[0].payload.conversation_id.as_deref(),
            Some(CONVERSATION_A)
        );

        let unknown = response_jsonp(
            "mtopjsonp5",
            "20261224000005",
            "SyntheticBuyerTokenC1234567890",
        );
        assert!(scan(&mut scanner, &seen, &config, unknown.as_bytes()).is_empty());
        assert_eq!(scanner.pending_count(), 1);
    }

    #[test]
    fn newer_request_timestamp_wins_over_later_stale_memory_copy() {
        let config = config();
        let seen = SeenCache::new(100);
        let mut scanner = OrderCardScanner::new();
        let newer = request_url_at("mtopjsonp8", CONVERSATION_B, UID_A, 200);
        let stale = request_url_at("mtopjsonp8", CONVERSATION_A, UID_A, 100);
        let requests = format!("{newer}\0{stale}\0");
        assert!(scan(&mut scanner, &seen, &config, requests.as_bytes()).is_empty());

        let response = response_jsonp("mtopjsonp8", "20261224000007", UID_A);
        let events = scan(&mut scanner, &seen, &config, response.as_bytes());
        assert_eq!(events.len(), 1);
        assert_eq!(
            events[0].payload.conversation_id.as_deref(),
            Some(CONVERSATION_B)
        );
    }

    #[test]
    fn rejects_template_order_and_invalid_identity() {
        let config = config();
        let seen = SeenCache::new(100);
        let mut scanner = OrderCardScanner::new();
        let buffer = format!(
            "{}\0\0{}",
            request_url("mtopjsonp9", CONVERSATION_A, UID_A),
            response_jsonp("mtopjsonp9", "${orderId}", UID_A)
        );
        assert!(scan(&mut scanner, &seen, &config, buffer.as_bytes()).is_empty());

        let bad_request = request_url("mtopjsonp10", "not-a-conversation", UID_A);
        let response = response_jsonp("mtopjsonp10", "20261224000006", UID_A);
        let combined = format!("{bad_request}\0{response}");
        assert!(scan(&mut scanner, &seen, &config, combined.as_bytes()).is_empty());
    }

    #[test]
    fn maps_card_status_and_datetime_utilities() {
        assert_eq!(
            map_card_status(
                &json!({"cardTypeText": "待付款"})
                    .as_object()
                    .unwrap()
                    .clone()
            ),
            "WAIT_BUYER_PAY"
        );
        assert_eq!(
            map_card_status(&json!({"category": "待收货"}).as_object().unwrap().clone()),
            "WAIT_BUYER_RECEIVE"
        );
        assert_eq!(
            map_card_status(
                &json!({"cardType": "UNDELIVERED_TRADE_ENUM"})
                    .as_object()
                    .unwrap()
                    .clone()
            ),
            "WAIT_SELLER_SEND_GOODS"
        );
        assert_eq!(
            normalize_datetime(Some(&json!("2026-12-24 21:35:14"))),
            "2026-12-24 21:35:14"
        );
        assert_eq!(normalize_datetime(Some(&json!("not a date"))), "");
        assert_eq!(
            parse_china_datetime_millis("2026-12-24 21:35:14"),
            Some(1_798_119_314_000)
        );
        assert_eq!(parse_china_datetime_millis("2026-02-31 00:00:00"), None);
    }
}
