//! Normalize structured order and logistics facts found in process memory.
//!
//! This parser deliberately accepts only a small, typed projection. It never
//! forwards the surrounding response, request headers, or arbitrary JSON.

use csagent_proto::{
    CustomerProfile, LogisticsFact, LogisticsNode, OrderFact, PlatformEvent, PlatformEventPayload,
};
use serde_json::Value;

use crate::config::CollectorConfig;

const MAX_WINDOW_CHARS: usize = 16 * 1024;
const CONVERSATION_SUFFIX: &str = ".1-";

/// Parse the first order/logistics fact containing `marker` near `offset`.
///
/// Kept as a compatibility helper for callers that only expect one event.
pub fn parse_fact_json(
    config: &CollectorConfig,
    buffer: &[u8],
    offset: usize,
    end: usize,
    utf16: bool,
    address: u64,
) -> Option<PlatformEvent> {
    parse_fact_events(config, buffer, offset, end, utf16, address)
        .into_iter()
        .next()
}

/// Parse all order/logistics facts containing `marker` near `offset`.
///
/// Supports both the legacy nested order object (with an explicit
/// `conversationId`) and Qianniu's real
/// `mtop.taobao.qianniu.airisland.reception.detail.get` response, where
/// `tradeSimpleList` is attached to each buyer entry and the conversation id is
/// derived from `buyerId` plus the configured/learned seller id.
pub fn parse_fact_events(
    config: &CollectorConfig,
    buffer: &[u8],
    offset: usize,
    end: usize,
    utf16: bool,
    address: u64,
) -> Vec<PlatformEvent> {
    let end = end.min(buffer.len());
    if offset >= end {
        return Vec::new();
    }
    if !utf16 {
        let start = offset.saturating_sub(8_192);
        let stop = end.min(offset.saturating_add(16_384));
        let raw = &buffer[start..stop];
        let relevant = [
            b"tradeSimpleList".as_slice(),
            b"conversationId",
            b"conversation_id",
            b"buyerId",
            b"buyer_id",
        ]
        .iter()
        .any(|needle| memchr::memmem::find(raw, needle).is_some());
        if !relevant {
            return Vec::new();
        }
    }
    let Some((text, marker_offset)) = decode_window(buffer, offset, end, utf16) else {
        return Vec::new();
    };
    let seller_id = resolve_seller_id(config, &text);
    let bytes = text.as_bytes();
    let marker_offset = marker_offset.min(bytes.len());
    let lower = marker_offset.saturating_sub(MAX_WINDOW_CHARS.min(8_192));
    let mut attempts = 0usize;
    for start in (lower..=marker_offset).rev() {
        if bytes.get(start) != Some(&b'{') {
            continue;
        }
        attempts += 1;
        if attempts > 64 {
            break;
        }
        let Some(end) = balanced_end(&text, start) else {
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
        if !object.is_object() {
            continue;
        }
        let events = parse_reception_detail(config, &object, seller_id.as_deref(), address);
        if !events.is_empty() {
            return events;
        }
        if let Some(event) = parse_legacy_fact(config, &object, address) {
            return vec![event];
        }
    }
    Vec::new()
}

/// Parse Qianniu's reception-detail response or one of its buyer entries.
fn parse_reception_detail(
    config: &CollectorConfig,
    object: &Value,
    seller_id: Option<&str>,
    address: u64,
) -> Vec<PlatformEvent> {
    if let Some(trades) = object.get("tradeSimpleList").and_then(Value::as_array) {
        return parse_buyer_trades(config, object, trades, seller_id, address);
    }
    let mut events = Vec::new();
    if let Some(buyers) = object
        .get("data")
        .and_then(|value| value.get("data"))
        .and_then(Value::as_array)
    {
        for buyer in buyers {
            if let Some(trades) = buyer.get("tradeSimpleList").and_then(Value::as_array) {
                events.extend(parse_buyer_trades(
                    config, buyer, trades, seller_id, address,
                ));
            }
        }
    }
    events
}

#[derive(Debug, Clone)]
struct BuyerContext {
    account_id: String,
    buyer_id: Option<String>,
    conversation_id: String,
}

fn resolve_buyer_context(
    config: &CollectorConfig,
    buyer: &Value,
    seller_id: Option<&str>,
) -> Option<BuyerContext> {
    let account_id = non_empty(Some(config.operator_account.clone()))
        .or_else(|| string_at(buyer, &["sellerNick", "seller_nick", "accountId"]))?;
    let seller_id = seller_id.filter(|value| looks_like_numeric_id(value))?;
    let buyer_number_id = code_at(buyer, &["buyerId", "buyer_id", "buyerNumberId"])?;
    if !looks_like_numeric_id(&buyer_number_id) {
        return None;
    }
    let conversation_id = format!("{buyer_number_id}.1-{seller_id}.1#11001@cntaobao");
    if !looks_like_conversation(&conversation_id) {
        return None;
    }
    let buyer_id = string_at(buyer, &["snsNick", "buyerNick", "buyer_nick"])
        .or_else(|| Some(buyer_number_id.clone()));
    Some(BuyerContext {
        account_id,
        buyer_id,
        conversation_id,
    })
}

fn buyer_updated_at(buyer: &Value) -> Option<u64> {
    number_at(
        buyer,
        &[
            "modifiedTime",
            "updateTime",
            "updatedAt",
            "timestamp",
            "createTime",
        ],
    )
}

/// Extract only the bounded profile fields accepted by the Python projection.
fn customer_profile_from_buyer(buyer: &Value) -> Option<CustomerProfile> {
    let map = buyer.as_object()?;
    let text = |keys: &[&str]| -> String {
        keys.iter()
            .find_map(|key| map.get(*key).and_then(Value::as_str))
            .map(str::trim)
            .filter(|value| !value.is_empty())
            .map(|value| value.chars().take(100).collect())
            .unwrap_or_default()
    };
    let number = |keys: &[&str]| -> Option<u64> {
        keys.iter()
            .find_map(|key| match map.get(*key) {
                Some(Value::Number(value)) => value.as_u64(),
                Some(Value::String(value)) => value.trim().parse::<u64>().ok(),
                _ => None,
            })
            .filter(|value| *value <= 1_000_000)
    };
    let tags = map
        .get("tags")
        .or_else(|| map.get("buyerTags"))
        .or_else(|| map.get("buyer_tags"))
        .and_then(Value::as_array)
        .map(|items| {
            let mut cleaned: Vec<String> = Vec::new();
            for item in items {
                let Some(text) = item.as_str() else {
                    continue;
                };
                let text = text.trim();
                if text.is_empty() {
                    continue;
                }
                let text: String = text.chars().take(50).collect();
                if !cleaned.contains(&text) {
                    cleaned.push(text);
                }
                if cleaned.len() >= 10 {
                    break;
                }
            }
            cleaned
        })
        .unwrap_or_default();
    let profile = CustomerProfile {
        buyer_nick: text(&["buyerNick", "buyer_nick"]),
        nickname: text(&["nickname", "nickName"]),
        sns_nick: text(&["snsNick", "sns_nick"]),
        display_name: text(&["displayName", "display_name"]),
        member_level: text(&["memberLevel", "member_level", "buyerLevel", "buyer_level"]),
        level: text(&["level"]),
        order_count: number(&["orderCount", "order_count"]),
        total_orders: number(&["totalOrders", "total_orders"]),
        tags,
    };
    if profile.is_empty() {
        None
    } else {
        Some(profile)
    }
}

fn build_customer_event(
    config: &CollectorConfig,
    context: &BuyerContext,
    profile: CustomerProfile,
    occurred_at: Option<u64>,
    address: u64,
) -> Option<PlatformEvent> {
    if profile.is_empty() {
        return None;
    }
    let stable = serde_json::to_vec(&(
        "customer",
        &config.platform,
        &config.shop_id,
        &context.account_id,
        &context.conversation_id,
        &context.buyer_id,
        &profile,
    ))
    .ok()?;
    let hash = fnv1a(&stable);
    let timestamp = normalize_timestamp(occurred_at.unwrap_or_else(now_millis));
    Some(PlatformEvent {
        schema_version: csagent_proto::PROTOCOL_VERSION.to_string(),
        event_id: format!("qn-customer-{hash:016x}"),
        message_type: "platform.customer.updated".to_string(),
        producer: "csagent-native-collector".to_string(),
        producer_instance: config.producer_instance.clone(),
        trace_id: None,
        causation_id: None,
        occurred_at: csagent_proto::unix_millis_to_rfc3339(timestamp),
        sent_at: csagent_proto::unix_millis_to_rfc3339(timestamp),
        sequence: timestamp,
        idempotency_key: format!("qn-customer-{hash:016x}"),
        payload: PlatformEventPayload {
            platform: config.platform.clone(),
            shop_id: config.shop_id.clone(),
            account_id: Some(context.account_id.clone()),
            buyer_id: context.buyer_id.clone(),
            customer_profile: Some(profile),
            conversation_id: Some(context.conversation_id.clone()),
            actor: None,
            message: None,
            order: None,
            logistics: None,
            source: Some(serde_json::json!({
                "detection_source": "memory_customer_profile",
                "memory_address": format!("{address:016x}"),
                "fact_kind": "customer",
            })),
        },
    })
}

fn parse_buyer_trades(
    config: &CollectorConfig,
    buyer: &Value,
    trades: &[Value],
    seller_id: Option<&str>,
    address: u64,
) -> Vec<PlatformEvent> {
    let Some(context) = resolve_buyer_context(config, buyer, seller_id) else {
        return Vec::new();
    };
    let profile = customer_profile_from_buyer(buyer);
    let mut order_events = Vec::new();
    for trade in trades {
        let Some(order_id) = order_id_at(
            trade,
            &["bizOrderId", "orderId", "order_id", "tradeId", "trade_id"],
        ) else {
            continue;
        };
        if !looks_like_order_id(&order_id) {
            continue;
        }
        let updated_at = number_at(
            trade,
            &[
                "modifiedTime",
                "updateTime",
                "updatedAt",
                "timestamp",
                "createTime",
            ],
        );
        let logistics_status = code_at(trade, &["logisticsStatus", "deliveryStatus"]);
        let pay_status = code_at(trade, &["payStatus"]);
        let status =
            string_at(trade, &["tradeStatus", "orderStatus", "status"]).unwrap_or_else(|| {
                map_trade_status(logistics_status.as_deref(), pay_status.as_deref())
            });
        let order = OrderFact {
            order_id: order_id.clone(),
            status: status.clone(),
            product_ids: string_list_at(trade, &["productIds", "product_ids", "itemIds"]),
            amount: decimal_at(trade, &["amount", "totalPrice", "actualFee", "buyAmount"]),
            ..Default::default()
        };
        if let Some(event) = build_fact_event(
            config,
            &context.account_id,
            context.buyer_id.clone(),
            &context.conversation_id,
            updated_at,
            "order",
            "platform.order.updated",
            Some(order),
            None,
            address,
            profile.clone(),
        ) {
            order_events.push(event);
        }
    }
    let mut events = Vec::new();
    if !order_events.is_empty() || trades.is_empty() {
        if let Some(profile) = profile.as_ref() {
            if let Some(event) = build_customer_event(
                config,
                &context,
                profile.clone(),
                buyer_updated_at(buyer),
                address,
            ) {
                events.push(event);
            }
        }
    }
    events.extend(order_events);
    events
}

/// Parse the pre-existing nested fact object that carries its own conversation id.
fn parse_legacy_fact(
    config: &CollectorConfig,
    object: &Value,
    address: u64,
) -> Option<PlatformEvent> {
    let conversation_id = string_at(
        object,
        &["conversationId", "conversation_id", "conversation", "cid"],
    )?;
    if !looks_like_conversation(&conversation_id) {
        return None;
    }
    if config.operator_account.trim().is_empty()
        && string_at(object, &["sellerNick", "seller_nick", "accountId"]).is_none()
    {
        return None;
    }
    let account_id = non_empty(Some(config.operator_account.clone()))
        .or_else(|| string_at(object, &["sellerNick", "seller_nick", "accountId"]))?;
    let buyer_id = string_at(object, &["buyerId", "buyer_id", "buyer", "userId"]);
    let updated_at = number_at(
        object,
        &[
            "updatedAt",
            "updated_at",
            "updateTime",
            "timestamp",
            "createTime",
        ],
    );
    let order_id = order_id_at(
        object,
        &["bizOrderId", "orderId", "order_id", "tradeId", "trade_id"],
    )?;
    if !looks_like_order_id(&order_id) {
        return None;
    }

    let logistics = has_any_key(
        object,
        &[
            "logisticsStatus",
            "deliveryStatus",
            "mailNo",
            "cpName",
            "logisticsDetailList",
        ],
    );
    let (message_type, order, logistics_fact) = if logistics {
        (
            "platform.logistics.updated",
            None,
            Some(LogisticsFact {
                order_id: order_id.clone(),
                company: string_at(object, &["company", "cpName", "物流公司"]).unwrap_or_default(),
                status: string_at(object, &["logisticsStatus", "deliveryStatus", "status"])
                    .unwrap_or_default(),
                mail_no: string_at(object, &["mailNo", "mail_no", "waybillNo"]).unwrap_or_default(),
                nodes: logistics_nodes(object),
            }),
        )
    } else {
        (
            "platform.order.updated",
            Some(OrderFact {
                order_id: order_id.clone(),
                status: string_at(object, &["orderStatus", "tradeStatus", "status"])
                    .unwrap_or_default(),
                product_ids: string_list_at(object, &["productIds", "product_ids", "itemIds"]),
                amount: decimal_at(object, &["amount", "totalPrice", "actualFee", "buyAmount"]),
                ..Default::default()
            }),
            None,
        )
    };
    let kind = if logistics { "logistics" } else { "order" };
    build_fact_event(
        config,
        &account_id,
        buyer_id,
        &conversation_id,
        updated_at,
        kind,
        message_type,
        order,
        logistics_fact,
        address,
        customer_profile_from_buyer(object),
    )
}

#[allow(clippy::too_many_arguments)]
fn build_fact_event(
    config: &CollectorConfig,
    account_id: &str,
    buyer_id: Option<String>,
    conversation_id: &str,
    updated_at: Option<u64>,
    kind: &str,
    message_type: &str,
    order: Option<OrderFact>,
    logistics: Option<LogisticsFact>,
    address: u64,
    customer_profile: Option<CustomerProfile>,
) -> Option<PlatformEvent> {
    build_fact_event_with_profile(
        config,
        account_id,
        buyer_id,
        conversation_id,
        updated_at,
        kind,
        message_type,
        order,
        logistics,
        address,
        "memory_order_fact",
        None,
        customer_profile,
    )
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn build_fact_event_with_meta(
    config: &CollectorConfig,
    account_id: &str,
    buyer_id: Option<String>,
    conversation_id: &str,
    updated_at: Option<u64>,
    kind: &str,
    message_type: &str,
    order: Option<OrderFact>,
    logistics: Option<LogisticsFact>,
    address: u64,
    detection_source: &str,
    process_pid: Option<u32>,
) -> Option<PlatformEvent> {
    build_fact_event_with_profile(
        config,
        account_id,
        buyer_id,
        conversation_id,
        updated_at,
        kind,
        message_type,
        order,
        logistics,
        address,
        detection_source,
        process_pid,
        None,
    )
}

#[allow(clippy::too_many_arguments)]
fn build_fact_event_with_profile(
    config: &CollectorConfig,
    account_id: &str,
    buyer_id: Option<String>,
    conversation_id: &str,
    updated_at: Option<u64>,
    kind: &str,
    message_type: &str,
    order: Option<OrderFact>,
    logistics: Option<LogisticsFact>,
    address: u64,
    detection_source: &str,
    process_pid: Option<u32>,
    customer_profile: Option<CustomerProfile>,
) -> Option<PlatformEvent> {
    let order_id = order
        .as_ref()
        .map(|value| value.order_id.clone())
        .or_else(|| logistics.as_ref().map(|value| value.order_id.clone()))?;
    let state = order
        .as_ref()
        .map(|value| value.status.clone())
        .or_else(|| logistics.as_ref().map(|value| value.status.clone()))
        .unwrap_or_default();
    let stable = serde_json::to_vec(&(
        kind,
        &config.platform,
        &config.shop_id,
        account_id,
        conversation_id,
        &order_id,
        &state,
        updated_at.unwrap_or_default(),
        &order,
        &logistics,
        &customer_profile,
    ))
    .ok()?;
    let hash = fnv1a(&stable);
    let timestamp = normalize_timestamp(updated_at.unwrap_or_else(now_millis));
    let mut source = serde_json::json!({
        "detection_source": detection_source,
        "memory_address": format!("{address:016x}"),
        "fact_kind": kind,
    });
    if let Some(process_id) = process_pid {
        if let Some(map) = source.as_object_mut() {
            map.insert(
                "process_pid".to_string(),
                serde_json::Value::from(process_id),
            );
        }
    }

    Some(PlatformEvent {
        schema_version: csagent_proto::PROTOCOL_VERSION.to_string(),
        event_id: format!("qn-fact-{kind}-{hash:016x}"),
        message_type: message_type.to_string(),
        producer: "csagent-native-collector".to_string(),
        producer_instance: config.producer_instance.clone(),
        trace_id: None,
        causation_id: None,
        occurred_at: csagent_proto::unix_millis_to_rfc3339(timestamp),
        sent_at: csagent_proto::unix_millis_to_rfc3339(timestamp),
        sequence: timestamp,
        idempotency_key: format!("qn-fact-{kind}-{hash:016x}"),
        payload: PlatformEventPayload {
            platform: config.platform.clone(),
            shop_id: config.shop_id.clone(),
            account_id: Some(account_id.to_string()),
            buyer_id,
            customer_profile,
            conversation_id: Some(conversation_id.to_string()),
            actor: None,
            message: None,
            order,
            logistics,
            source: Some(source),
        },
    })
}

fn resolve_seller_id(config: &CollectorConfig, text: &str) -> Option<String> {
    let configured = config.seller_id.trim();
    if looks_like_numeric_id(configured) {
        return Some(configured.to_string());
    }
    for marker in [
        "seller_id=",
        "\"seller_id\":\"",
        "\"sellerId\":\"",
        "\"seller_id\": \"",
    ] {
        let mut search = 0;
        while let Some(relative) = text[search..].find(marker) {
            let position = search + relative + marker.len();
            if let Some(value) = digits_after(text, position) {
                return Some(value);
            }
            search = position;
        }
    }
    let mut search = 0;
    while let Some(relative) = text[search..].find(CONVERSATION_SUFFIX) {
        let position = search + relative + CONVERSATION_SUFFIX.len();
        if let Some(value) = digits_after(text, position) {
            return Some(value);
        }
        search = position;
    }
    None
}

fn digits_after(text: &str, start: usize) -> Option<String> {
    let bytes = text.as_bytes();
    let mut index = start;
    while index < bytes.len() && matches!(bytes[index], b'"' | b' ' | b'\t' | b'\\') {
        index += 1;
    }
    let begin = index;
    while index < bytes.len() && bytes[index].is_ascii_digit() {
        index += 1;
    }
    let candidate = text.get(begin..index)?;
    looks_like_numeric_id(candidate).then(|| candidate.to_string())
}

fn map_trade_status(logistics_status: Option<&str>, pay_status: Option<&str>) -> String {
    match (logistics_status, pay_status) {
        (Some("8"), _) => "WAIT_SELLER_SEND_GOODS".to_string(),
        (_, Some("2")) => "PAID".to_string(),
        (Some(code), _) => format!("LOGISTICS_STATUS_{code}"),
        (None, Some(code)) => format!("PAY_STATUS_{code}"),
        _ => String::new(),
    }
}

fn decode_window(buffer: &[u8], offset: usize, end: usize, utf16: bool) -> Option<(String, usize)> {
    let start = offset.saturating_sub(8_192);
    let stop = end.min(offset.saturating_add(16_384));
    if !utf16 {
        let bytes = &buffer[start..stop];
        let text = String::from_utf8_lossy(bytes).into_owned();
        let marker_offset = String::from_utf8_lossy(&buffer[start..offset]).len();
        return Some((text, marker_offset));
    }

    let aligned_start = start - start % 2;
    let aligned_stop = stop - (stop - aligned_start) % 2;
    let bytes = &buffer[aligned_start..aligned_stop];
    let mut units = Vec::with_capacity(bytes.len() / 2);
    for pair in bytes.chunks_exact(2) {
        units.push(u16::from_le_bytes([pair[0], pair[1]]));
    }
    let text = String::from_utf16_lossy(&units);
    let marker_units = buffer[aligned_start..offset]
        .chunks_exact(2)
        .map(|pair| u16::from_le_bytes([pair[0], pair[1]]))
        .collect::<Vec<_>>();
    let marker_offset = String::from_utf16_lossy(&marker_units).len();
    Some((text, marker_offset))
}

fn balanced_end(text: &str, start: usize) -> Option<usize> {
    let bytes = text.as_bytes();
    let mut depth = 0usize;
    let mut quoted = false;
    let mut escaped = false;
    for (index, byte) in bytes
        .iter()
        .enumerate()
        .take(start.saturating_add(MAX_WINDOW_CHARS).min(bytes.len()))
        .skip(start)
    {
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

fn string_at(value: &Value, keys: &[&str]) -> Option<String> {
    if let Value::Object(map) = value {
        for key in keys {
            if let Some(Value::String(text)) = map.get(*key) {
                if !text.trim().is_empty() {
                    return Some(text.trim().to_string());
                }
            }
        }
        for child in map.values() {
            if let Some(found) = string_at(child, keys) {
                return Some(found);
            }
        }
    } else if let Value::Array(items) = value {
        for item in items {
            if let Some(found) = string_at(item, keys) {
                return Some(found);
            }
        }
    }
    None
}

fn code_at(value: &Value, keys: &[&str]) -> Option<String> {
    let map = value.as_object()?;
    for key in keys {
        match map.get(*key) {
            Some(Value::String(text)) if !text.trim().is_empty() => {
                return Some(text.trim().to_string());
            }
            Some(Value::Number(number)) => {
                if let Some(number) = number.as_u64() {
                    return Some(number.to_string());
                }
                if let Some(number) = number.as_i64() {
                    return Some(number.to_string());
                }
            }
            _ => {}
        }
    }
    None
}

fn order_id_at(value: &Value, keys: &[&str]) -> Option<String> {
    if let Value::Object(map) = value {
        for key in keys {
            match map.get(*key) {
                Some(Value::String(text)) if !text.trim().is_empty() => {
                    return Some(text.trim().to_string());
                }
                Some(Value::Number(number)) => {
                    if let Some(number) = number.as_u64() {
                        return Some(number.to_string());
                    }
                }
                _ => {}
            }
        }
        for child in map.values() {
            if let Some(found) = order_id_at(child, keys) {
                return Some(found);
            }
        }
    } else if let Value::Array(items) = value {
        for item in items {
            if let Some(found) = order_id_at(item, keys) {
                return Some(found);
            }
        }
    }
    None
}

fn number_at(value: &Value, keys: &[&str]) -> Option<u64> {
    if let Value::Object(map) = value {
        for key in keys {
            if let Some(number) = map.get(*key).and_then(Value::as_u64) {
                return Some(number);
            }
            if let Some(Value::String(text)) = map.get(*key) {
                if let Ok(number) = text.trim().parse::<u64>() {
                    return Some(number);
                }
            }
        }
        for child in map.values() {
            if let Some(found) = number_at(child, keys) {
                return Some(found);
            }
        }
    } else if let Value::Array(items) = value {
        for item in items {
            if let Some(found) = number_at(item, keys) {
                return Some(found);
            }
        }
    }
    None
}

fn decimal_at(value: &Value, keys: &[&str]) -> Option<f64> {
    if let Value::Object(map) = value {
        for key in keys {
            if let Some(number) = map.get(*key).and_then(Value::as_f64) {
                if number.is_finite() {
                    return Some(number);
                }
            }
            if let Some(Value::String(text)) = map.get(*key) {
                if let Ok(number) = text.trim().parse::<f64>() {
                    if number.is_finite() {
                        return Some(number);
                    }
                }
            }
        }
        for child in map.values() {
            if let Some(found) = decimal_at(child, keys) {
                return Some(found);
            }
        }
    } else if let Value::Array(items) = value {
        for item in items {
            if let Some(found) = decimal_at(item, keys) {
                return Some(found);
            }
        }
    }
    None
}

fn string_list_at(value: &Value, keys: &[&str]) -> Vec<String> {
    if let Value::Object(map) = value {
        for key in keys {
            if let Some(Value::Array(items)) = map.get(*key) {
                return items
                    .iter()
                    .filter_map(|item| item.as_str().map(str::trim).filter(|s| !s.is_empty()))
                    .map(str::to_string)
                    .collect();
            }
        }
        for child in map.values() {
            let found = string_list_at(child, keys);
            if !found.is_empty() {
                return found;
            }
        }
    }
    Vec::new()
}

fn logistics_nodes(value: &Value) -> Vec<LogisticsNode> {
    let Some(items) = find_array(value, &["nodes", "logisticsDetailList", "details"]) else {
        return Vec::new();
    };
    items
        .iter()
        .filter_map(|item| {
            let Value::Object(map) = item else {
                return None;
            };
            Some(LogisticsNode {
                time: string_from_map(map, &["time", "occurredAt", "date"]),
                description: string_from_map(map, &["description", "desc", "title"]),
            })
        })
        .collect()
}

fn find_array<'a>(value: &'a Value, keys: &[&str]) -> Option<&'a Vec<Value>> {
    if let Value::Object(map) = value {
        for key in keys {
            if let Some(Value::Array(items)) = map.get(*key) {
                return Some(items);
            }
        }
        for child in map.values() {
            if let Some(found) = find_array(child, keys) {
                return Some(found);
            }
        }
    }
    None
}

fn string_from_map(map: &serde_json::Map<String, Value>, keys: &[&str]) -> String {
    keys.iter()
        .find_map(|key| map.get(*key).and_then(Value::as_str))
        .unwrap_or_default()
        .trim()
        .to_string()
}

fn has_any_key(value: &Value, keys: &[&str]) -> bool {
    if let Value::Object(map) = value {
        if keys.iter().any(|key| map.contains_key(*key)) {
            return true;
        }
        return map.values().any(|child| has_any_key(child, keys));
    }
    if let Value::Array(items) = value {
        return items.iter().any(|item| has_any_key(item, keys));
    }
    false
}

fn non_empty(value: Option<String>) -> Option<String> {
    value.filter(|text| !text.trim().is_empty())
}

fn looks_like_conversation(value: &str) -> bool {
    value.contains('.') && (value.contains('#') || value.contains('@'))
}

pub(crate) fn looks_like_numeric_id(value: &str) -> bool {
    let trimmed = value.trim();
    (6..=24).contains(&trimmed.len())
        && trimmed.bytes().all(|byte| byte.is_ascii_digit())
        && trimmed.bytes().any(|byte| byte != b'0')
}

fn looks_like_order_id(value: &str) -> bool {
    looks_like_numeric_id(value)
}

fn normalize_timestamp(value: u64) -> u64 {
    if value > 100_000_000_000_000 {
        value / 1_000
    } else if value > 100_000_000_000 {
        value
    } else if value > 1_000_000_000 {
        value * 1_000
    } else {
        now_millis()
    }
}

pub(crate) fn now_millis() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|value| value.as_millis() as u64)
        .unwrap_or(0)
}

fn fnv1a(bytes: &[u8]) -> u64 {
    let mut hash = 0xcbf2_9ce4_8422_2325u64;
    for byte in bytes {
        hash ^= u64::from(*byte);
        hash = hash.wrapping_mul(0x0000_0100_0000_01b3);
    }
    hash
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::CollectorConfig;

    fn config() -> CollectorConfig {
        let mut config = CollectorConfig::from_env();
        config.shop_id = "shop-1".to_string();
        config.operator_account = "tb940472610424".to_string();
        config.producer_instance = "vm-1".to_string();
        config
    }

    #[test]
    fn parses_order_instance_and_rejects_template_value() {
        let text = br#"{"orderId":"202611250001","orderStatus":"WAIT_SELLER_SEND_GOODS","conversationId":"shop.1-buyer.1#11001@cntaobao","buyerId":"buyer-1","productIds":["sku-1"],"totalPrice":1299.0,"updateTime":1795600000000}"#;
        let event = parse_fact_json(&config(), text, 2, text.len(), false, 0x1000).expect("fact");
        assert_eq!(event.message_type, "platform.order.updated");
        let order = event.payload.order.as_ref().unwrap();
        assert_eq!(order.order_id, "202611250001");
        assert_eq!(order.amount, Some(1299.0));
        assert!(
            parse_fact_json(&config(), br#"{"orderId":"${orderId}"}"#, 2, 25, false, 0).is_none()
        );
    }

    #[test]
    fn parses_logistics_instance_without_raw_response() {
        let text = br#"{"bizOrderId":"202611250002","conversationId":"shop.1-buyer.2#11001@cntaobao","logisticsStatus":"IN_TRANSIT","cpName":"TEST","mailNo":"masked","logisticsDetailList":[{"time":"2026-11-25","desc":"in transit"}]}"#;
        let event = parse_fact_json(&config(), text, 2, text.len(), false, 0x2000).expect("fact");
        assert_eq!(event.message_type, "platform.logistics.updated");
        assert_eq!(
            event.payload.logistics.as_ref().unwrap().status,
            "IN_TRANSIT"
        );
        assert!(event
            .payload
            .source
            .as_ref()
            .unwrap()
            .get("memory_address")
            .is_some());
    }

    #[test]
    fn handles_nested_numeric_order_ids_and_stable_ids_without_timestamps() {
        let text = br#"{"conversationId":"shop.1-buyer.3#11001@cntaobao","data":{"order":{"orderId":202611250003,"status":"PAID","amount":"29.50"}}}"#;
        let first = parse_fact_json(&config(), text, 64, text.len(), false, 0x3000).expect("fact");
        let replay =
            parse_fact_json(&config(), text, 64, text.len(), false, 0x3000).expect("replay");
        assert_eq!(first.message_type, "platform.order.updated");
        assert_eq!(
            first.payload.order.as_ref().unwrap().order_id,
            "202611250003"
        );
        assert_eq!(first.payload.order.as_ref().unwrap().amount, Some(29.5));
        assert_eq!(first.event_id, replay.event_id);

        let changed = text
            .windows(5)
            .position(|window| window == b"29.50")
            .map(|index| {
                let mut updated = text.to_vec();
                updated[index + 1] = b'0';
                updated
            })
            .expect("amount marker");
        let updated = parse_fact_json(&config(), &changed, 64, changed.len(), false, 0x3000)
            .expect("updated fact");
        assert_ne!(first.event_id, updated.event_id);
    }

    #[test]
    fn utf16_offsets_remain_aligned_after_non_ascii_prefixes() {
        let text = r#"{"note":"订单","orderId":"202611250004","conversationId":"shop.1-buyer.4#11001@cntaobao"}"#;
        let bytes = text
            .encode_utf16()
            .flat_map(u16::to_le_bytes)
            .collect::<Vec<_>>();
        let marker = "\"orderId\":\""
            .encode_utf16()
            .flat_map(u16::to_le_bytes)
            .collect::<Vec<_>>();
        let offset = bytes
            .windows(marker.len())
            .position(|window| window == marker)
            .expect("order marker");

        let event = parse_fact_json(&config(), &bytes, offset, bytes.len(), true, 0x4000)
            .expect("UTF-16 fact");

        assert_eq!(event.message_type, "platform.order.updated");
        assert_eq!(
            event.payload.order.as_ref().unwrap().order_id,
            "202611250004"
        );
    }

    #[test]
    fn parses_reception_detail_trade_simple_list_for_the_order_buyer() {
        let text = br#"{"api":"mtop.taobao.qianniu.airisland.reception.detail.get","data":{"data":[{"bizDomain":"taobao","buyerId":"2210000000001","buyerNick":"cntaobaotb000000001","snsNick":"tb000000001"},{"bizDomain":"taobao","buyerId":"2220000000002","buyerNick":"cntaobaotb000000002","snsNick":"tb000000002","nickname":"ming","memberLevel":"vip","orderCount":3,"tags":["loyal","vip"],"tradeSimpleList":[{"bizOrderId":20261224000002,"logisticsStatus":8,"modifiedTime":1798106063000,"payStatus":2}]}],"errorCode":"","errorMessage":""},"ret":["SUCCESS"],"v":"2.0"}"#;
        let mut cfg = config();
        cfg.seller_id = "2230000000003".to_string();
        let marker = text
            .windows(b"\"bizOrderId\":".len())
            .position(|window| window == b"\"bizOrderId\":")
            .expect("order marker");

        let events = parse_fact_events(&cfg, text, marker, text.len(), false, 0x5000);

        assert_eq!(events.len(), 2);
        let event = events
            .iter()
            .find(|event| event.message_type == "platform.order.updated")
            .expect("order event");
        let order = event.payload.order.as_ref().expect("order fact");
        assert_eq!(order.order_id, "20261224000002");
        assert_eq!(order.status, "WAIT_SELLER_SEND_GOODS");
        assert_eq!(
            event.payload.conversation_id.as_deref(),
            Some("2220000000002.1-2230000000003.1#11001@cntaobao")
        );
        assert_eq!(event.payload.buyer_id.as_deref(), Some("tb000000002"));
        assert_eq!(event.payload.account_id.as_deref(), Some("tb940472610424"));
        let profile = event
            .payload
            .customer_profile
            .as_ref()
            .expect("order event carries profile");
        assert_eq!(profile.buyer_nick, "cntaobaotb000000002");
        assert_eq!(profile.sns_nick, "tb000000002");
        assert_eq!(profile.nickname, "ming");
        assert_eq!(profile.member_level, "vip");
        assert_eq!(profile.order_count, Some(3));
        assert_eq!(profile.tags, vec!["loyal".to_string(), "vip".to_string()]);
        assert!(event.validate().is_ok());

        let customer_event = events
            .iter()
            .find(|event| event.message_type == "platform.customer.updated")
            .expect("customer event");
        assert_eq!(
            customer_event
                .payload
                .customer_profile
                .as_ref()
                .map(|value| value.nickname.as_str()),
            Some("ming")
        );
        assert!(customer_event.validate().is_ok());
    }

    #[test]
    fn learns_seller_id_from_nearby_request_url_when_not_configured() {
        let text = br#"seller_id=2230000000003&slot=qianniu {"api":"mtop.taobao.qianniu.airisland.reception.detail.get","data":{"data":[{"buyerId":"2220000000002","snsNick":"tb000000002","tradeSimpleList":[{"bizOrderId":20261224000002,"logisticsStatus":8,"modifiedTime":1798106063000,"payStatus":2}]}]}}"#;
        let cfg = config();
        let marker = text
            .windows(b"\"bizOrderId\":".len())
            .position(|window| window == b"\"bizOrderId\":")
            .expect("order marker");

        let events = parse_fact_events(&cfg, text, marker, text.len(), false, 0x6000);

        assert!(events
            .iter()
            .any(|event| event.message_type == "platform.customer.updated"));
        let order_event = events
            .iter()
            .find(|event| event.message_type == "platform.order.updated")
            .expect("order event");
        assert_eq!(
            order_event.payload.conversation_id.as_deref(),
            Some("2220000000002.1-2230000000003.1#11001@cntaobao")
        );
    }

    #[test]
    fn rejects_reception_detail_without_seller_identity_or_valid_order() {
        let text = br#"{"data":{"data":[{"buyerId":"2220000000002","snsNick":"tb000000002","tradeSimpleList":[{"bizOrderId":20261224000002,"logisticsStatus":8,"modifiedTime":1798106063000,"payStatus":2}]}]}}"#;
        let marker = text
            .windows(b"\"bizOrderId\":".len())
            .position(|window| window == b"\"bizOrderId\":")
            .expect("order marker");
        assert!(parse_fact_events(&config(), text, marker, text.len(), false, 0x7000).is_empty());

        let mut cfg = config();
        cfg.seller_id = "2230000000003".to_string();
        let template = br#"{"data":{"data":[{"buyerId":"2220000000002","snsNick":"tb000000002","tradeSimpleList":[{"bizOrderId":"${orderId}","logisticsStatus":8}]}]}}"#;
        let template_marker = template
            .windows(b"\"bizOrderId\":".len())
            .position(|window| window == b"\"bizOrderId\":")
            .expect("template marker");
        assert!(parse_fact_events(
            &cfg,
            template,
            template_marker,
            template.len(),
            false,
            0x8000
        )
        .is_empty());
    }

    #[test]
    fn maps_pay_status_when_logistics_status_is_absent() {
        assert_eq!(map_trade_status(None, Some("2")), "PAID");
        assert_eq!(
            map_trade_status(Some("8"), Some("2")),
            "WAIT_SELLER_SEND_GOODS"
        );
        assert_eq!(map_trade_status(Some("3"), None), "LOGISTICS_STATUS_3");
    }
}
