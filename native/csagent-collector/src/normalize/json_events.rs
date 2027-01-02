//! JSON-like Qianniu record parser found directly in process memory.

use csagent_proto::{
    is_platform_notice, is_platform_service_conversation, is_platform_service_text,
    normalize_message_text, Actor, MessageContent, PlatformEvent, PlatformEventPayload,
};
use serde_json::{Map, Value};

use crate::config::CollectorConfig;
use crate::normalize::attachments::attachments_from_json_text;
use crate::normalize::msgpack_events::{
    clean_ali_id, is_operator_identity, learn_operator_alias_from_nick,
    learn_operator_seller_from_conversation,
};

const MAX_JSON_BACK_SCAN_BYTES: usize = 16 * 1024;
const MAX_JSON_FORWARD_SCAN_BYTES: usize = 32 * 1024;
const MAX_JSON_OBJECT_BYTES: usize = 128 * 1024;
const MAX_JSON_OBJECT_CANDIDATES: usize = 64;

const MID_KEYS: &[&str] = &[
    "mid",
    "messageId",
    "message_id",
    "msgId",
    "msgID",
    "msg_id",
    "clientMsgId",
    "client_msg_id",
    "sourceMessageId",
];
const SESSION_KEYS: &[&str] = &["sid", "sessionId", "session_id"];
const CONVERSATION_KEYS: &[&str] = &["cid", "conversationId", "conversation_id"];
const BUYER_KEYS: &[&str] = &["buyerId", "buyer_id", "buyer", "unb", "fromUserId"];
const SENDER_TARGET_KEYS: &[&str] = &[
    "senderTargetId",
    "sender_target_id",
    "senderId",
    "sender_id",
    "msg_sender_id",
    "selfTargetId",
];
const RECEIVER_TARGET_KEYS: &[&str] = &[
    "receiverTargetId",
    "receiver_target_id",
    "receiverId",
    "receiver_id",
    "msg_receiver_id",
];
const SENDER_NICK_KEYS: &[&str] = &["senderNick", "sender_nick"];
const RECEIVER_NICK_KEYS: &[&str] = &["receiverNick", "receiver_nick"];
const IDENTITY_NICK_KEYS: &[&str] = &[
    "nick",
    "nickName",
    "nickname",
    "displayName",
    "remark",
    "remarkName",
    "remark_name",
    "contactName",
    "contact_name",
    "alias",
    "name",
    "targetNick",
    "target_nick",
    "userNick",
];
const IDENTITY_TARGET_KEYS: &[&str] = &["targetId", "target_id", "userId", "user_id", "id"];
const TIME_KEYS: &[&str] = &[
    "occurredAt",
    "occurred_at",
    "time",
    "timestamp",
    "timeStamp",
    "createTime",
    "create_time",
    "sendTime",
    "send_time",
    "msgTime",
    "msg_time",
    "messageTime",
    "message_time",
    "gmtCreate",
    "gmt_create",
    "date",
];
const CONTENT_KEYS: &[&str] = &["content", "text", "message", "msg"];

struct JsonObject {
    value: Value,
    text: String,
}

/// Parse a complete JSON chat record located around `offset`.
///
/// Only fields from the single enclosing JSON object are used. This prevents
/// adjacent UI/API objects in memory from leaking sender, type or identity
/// fields into a message record.
pub fn parse_json_like(
    config: &mut CollectorConfig,
    buffer: &[u8],
    offset: usize,
    end: usize,
    utf16: bool,
    address: u64,
    require_envelope: bool,
) -> Option<PlatformEvent> {
    let object = find_enclosing_json_object(buffer, offset, end, utf16)?;
    let map = object.value.as_object()?;
    let mid = extract_message_id(map)?;

    let sid = object_string(map, SESSION_KEYS);
    let cid = object_string(map, CONVERSATION_KEYS);
    learn_operator_seller_from_conversation(config, sid.as_deref());
    learn_operator_seller_from_conversation(config, cid.as_deref());
    let seller_field = object_string(map, &["sellerId", "seller_id"]);
    if let Some(seller) = seller_field.as_deref() {
        if is_numeric_id(seller) {
            config.learn_operator_seller_id(seller);
        }
    }
    let raw_conversation = first_non_empty([sid.clone(), cid.clone()]);

    let buyer_field = object_string(map, BUYER_KEYS).and_then(|value| clean_identity(&value));
    let sender_identity = extract_identity(map, &["sender", "fromUser", "from"]);
    let receiver_identity = extract_identity(map, &["receiver", "toUser", "to"]);
    let sender_nick_raw = sender_identity
        .0
        .or_else(|| object_string(map, SENDER_NICK_KEYS));
    let receiver_nick_raw = receiver_identity
        .0
        .or_else(|| object_string(map, RECEIVER_NICK_KEYS));
    let sender_target_raw =
        first_non_empty([object_string(map, SENDER_TARGET_KEYS), sender_identity.1]);
    let receiver_target_raw = first_non_empty([
        object_string(map, RECEIVER_TARGET_KEYS),
        receiver_identity.1,
    ]);
    let sender_target = sender_target_raw.as_deref().and_then(clean_identity);
    let receiver_target = receiver_target_raw.as_deref().and_then(clean_identity);
    learn_operator_alias_from_nick(config, sender_nick_raw.as_deref());
    learn_operator_alias_from_nick(config, receiver_nick_raw.as_deref());

    let sender = sender_nick_raw
        .as_deref()
        .and_then(clean_identity)
        .or_else(|| sender_target.clone());
    let receiver = receiver_nick_raw
        .as_deref()
        .and_then(clean_identity)
        .or_else(|| receiver_target.clone());

    if require_envelope
        && raw_conversation.is_none()
        && sender.is_none()
        && receiver.is_none()
        && sender_nick_raw.is_none()
        && receiver_nick_raw.is_none()
    {
        return None;
    }

    let sender_is_operator = sender
        .as_deref()
        .is_some_and(|value| is_operator_identity(value, config))
        || sender_target
            .as_deref()
            .is_some_and(|value| is_operator_identity(value, config));
    let receiver_is_operator = receiver
        .as_deref()
        .is_some_and(|value| is_operator_identity(value, config))
        || receiver_target
            .as_deref()
            .is_some_and(|value| is_operator_identity(value, config));
    if sender_is_operator {
        if let Some(target) = sender_target.as_deref() {
            if is_numeric_id(target) {
                config.learn_operator_seller_id(target);
            }
        }
    }
    if receiver_is_operator {
        if let Some(target) = receiver_target.as_deref() {
            if is_numeric_id(target) {
                config.learn_operator_seller_id(target);
            }
        }
    }
    let direction_hint = extract_direction_hint(map);
    let sender_matches_buyer = buyer_field.is_some() && sender == buyer_field;
    let receiver_matches_buyer = buyer_field.is_some() && receiver == buyer_field;

    let outgoing = if (sender.is_none() && receiver.is_none())
        || (sender_is_operator && receiver_is_operator)
    {
        direction_hint?
    } else if sender_is_operator {
        true
    } else if receiver_is_operator {
        false
    } else if let Some(hint) = direction_hint {
        hint
    } else if sender_matches_buyer && !receiver_matches_buyer {
        false
    } else if receiver_matches_buyer && !sender_matches_buyer {
        true
    } else {
        return None;
    };
    if sender.is_some() && receiver.is_some() && sender == receiver {
        return None;
    }

    let explicit_buyer = buyer_field
        .clone()
        .filter(|value| !is_operator_identity(value, config));
    let buyer = explicit_buyer.clone().or_else(|| {
        if outgoing {
            receiver
                .clone()
                .filter(|value| !is_operator_identity(value, config))
        } else {
            sender
                .clone()
                .filter(|value| !is_operator_identity(value, config))
        }
    })?;
    if is_operator_identity(&buyer, config) {
        return None;
    }
    if outgoing {
        if explicit_buyer.is_some() {
            if let Some(target) = receiver_target.as_deref() {
                if target != buyer {
                    return None;
                }
            }
        }
        if let Some(target) = sender_target.as_deref() {
            if !is_operator_identity(target, config) {
                return None;
            }
        }
    } else {
        if explicit_buyer.is_some() {
            if let Some(target) = sender_target.as_deref() {
                if target != buyer {
                    return None;
                }
            }
        }
        if let Some(target) = receiver_target.as_deref() {
            if !is_operator_identity(target, config) {
                return None;
            }
        }
    }

    let seller = raw_conversation
        .as_deref()
        .and_then(crate::config::seller_id_from_conversation_id)
        .or_else(|| seller_field.clone().filter(|value| is_numeric_id(value)))
        .or_else(|| {
            if sender_is_operator {
                sender.clone().filter(|value| is_numeric_id(value))
            } else if receiver_is_operator {
                receiver.clone().filter(|value| is_numeric_id(value))
            } else {
                None
            }
        })
        .or_else(|| {
            let configured = config.seller_id.trim();
            is_numeric_id(configured).then(|| configured.to_string())
        })
        .or_else(|| {
            let configured = config.operator_user_id.trim();
            is_numeric_id(configured).then(|| configured.to_string())
        });
    let conversation = match raw_conversation.filter(|value| is_valid_conversation_id(value)) {
        Some(raw) => raw,
        None => {
            let seller = seller.clone().filter(|value| is_numeric_id(value))?;
            let buyer_number = buyer
                .chars()
                .all(|character| character.is_ascii_digit())
                .then(|| buyer.clone())?;
            format!("{buyer_number}.1-{seller}.1#11001@cntaobao")
        }
    };

    let content = object_message_content(map);
    let raw_type = object_string(
        map,
        &["msgType", "messageType", "message_type", "msg_type", "type"],
    )
    .unwrap_or_default();
    let normalized_type = normalize_json_message_type(&raw_type);
    let raw_type_lower = raw_type.to_ascii_lowercase();
    let image_like = normalized_type == "image"
        || raw_type_lower.contains("image")
        || raw_type_lower.contains("pic");
    let include_generic_attachment = image_like
        || normalized_type == "file"
        || raw_type_lower.contains("file")
        || raw_type_lower.contains("attach")
        || content.trim().is_empty();
    let attachments =
        attachments_from_json_text(&object.text, &mid, include_generic_attachment, image_like);
    let mut message_type = normalized_type.to_string();
    if !attachments.is_empty()
        && content.trim().is_empty()
        && !matches!(message_type.as_str(), "image" | "file")
    {
        if attachments.iter().all(|item| {
            item.get("content_type")
                .and_then(Value::as_str)
                .is_some_and(|value| value.starts_with("image/"))
        }) {
            message_type = "image".to_string();
        } else {
            message_type = "file".to_string();
        }
    }
    let mut content = content;
    if content.trim().is_empty() && attachments.is_empty() {
        if message_type == "text" || message_type.is_empty() {
            content = object_fallback_content(map);
        }
        if content.trim().is_empty() {
            return None;
        }
    }
    if message_type == "read"
        || (message_type == "text" && is_platform_notice(&content))
        || is_platform_notice(&content)
    {
        message_type = "internal".to_string();
    }
    let platform_conversation = is_platform_service_conversation(&conversation);
    let platform_text = is_platform_service_text(&content);
    let platform_service = !outgoing && (platform_conversation || platform_text);
    let platform_marker = platform_service.then_some({
        if platform_conversation {
            "conversation_domain:11005"
        } else {
            "text:official_customer_service"
        }
    });
    let push_msg_type = object_string(map, &["pushMsgType", "push_msg_type"]);

    let (timestamp_ms, timestamp_inferred) = match extract_object_timestamp(map) {
        Some(timestamp) => (timestamp, false),
        None => (now_millis(), true),
    };

    let operator_account = if !config.operator_account.is_empty() {
        config.operator_account.clone()
    } else if outgoing {
        sender.clone().or_else(|| receiver.clone())?
    } else {
        receiver.clone().or_else(|| sender.clone())?
    };
    let actor_id = if outgoing {
        sender_target
            .clone()
            .or_else(|| sender.clone())
            .or_else(|| {
                (!config.operator_account.trim().is_empty())
                    .then(|| config.operator_account.clone())
            })
            .or_else(|| seller.clone())?
    } else {
        sender_target
            .clone()
            .or_else(|| sender.clone())
            .unwrap_or_else(|| buyer.clone())
    };
    let actor_id = clean_identity(&actor_id)?;

    Some(PlatformEvent {
        schema_version: csagent_proto::PROTOCOL_VERSION.to_string(),
        event_id: format!("qn-{mid}"),
        message_type: "platform.message.created".to_string(),
        producer: "csagent-native-collector".to_string(),
        producer_instance: config.producer_instance.clone(),
        trace_id: None,
        causation_id: None,
        occurred_at: csagent_proto::unix_millis_to_rfc3339(timestamp_ms),
        sent_at: csagent_proto::unix_millis_to_rfc3339(timestamp_ms),
        sequence: timestamp_ms,
        idempotency_key: format!("qn-{mid}"),
        payload: PlatformEventPayload {
            platform: config.platform.clone(),
            shop_id: config.shop_id.clone(),
            account_id: Some(operator_account),
            buyer_id: Some(buyer.clone()),
            customer_profile: None,
            conversation_id: Some(conversation),
            actor: Some(Actor {
                actor_type: if outgoing {
                    "agent"
                } else if platform_service {
                    "platform"
                } else {
                    "customer"
                }
                .to_string(),
                id: actor_id,
            }),
            message: Some(MessageContent {
                source_message_id: mid,
                message_type,
                text: content,
                attachments: (!attachments.is_empty()).then_some(attachments),
            }),
            order: None,
            logistics: None,
            source: Some(serde_json::json!({
                "detection_source": "memory_json",
                "memory_address": format!("{address:016x}"),
                "sender_target_id": sender_target,
                "receiver_target_id": receiver_target,
                "sender_nick": sender_nick_raw,
                "receiver_nick": receiver_nick_raw,
                "buyer_id": buyer,
                "direction": if outgoing { "out" } else { "in" },
                "timestamp_inferred": timestamp_inferred,
                "push_msg_type": push_msg_type,
                "platform_service": platform_service,
                "platform_marker": platform_marker,
            })),
        },
    })
}

fn find_enclosing_json_object(
    buffer: &[u8],
    offset: usize,
    end: usize,
    utf16: bool,
) -> Option<JsonObject> {
    let end = end.min(buffer.len());
    if offset >= end {
        return None;
    }
    if utf16 {
        let start = offset.saturating_sub(MAX_JSON_BACK_SCAN_BYTES) & !1;
        let stop = end.min(offset.saturating_add(MAX_JSON_FORWARD_SCAN_BYTES));
        let decoded = decode_chunk(buffer, start, stop, true);
        let offset_byte = decode_chunk(buffer, start, offset, true).len();
        let prefix = &decoded[..decoded.len().min(offset_byte)];
        for (candidate, _) in prefix
            .match_indices('{')
            .rev()
            .take(MAX_JSON_OBJECT_CANDIDATES)
        {
            let slice = &decoded[candidate..];
            let Some((value, consumed)) = parse_leading_object_str(slice) else {
                continue;
            };
            if candidate + consumed > offset_byte && consumed <= MAX_JSON_OBJECT_BYTES {
                let text = serde_json::to_string(&value).ok()?;
                return Some(JsonObject { value, text });
            }
        }
        return None;
    }

    let start = offset.saturating_sub(MAX_JSON_BACK_SCAN_BYTES);
    let stop = end.min(offset.saturating_add(MAX_JSON_FORWARD_SCAN_BYTES));
    let mut cursor = offset;
    for _ in 0..MAX_JSON_OBJECT_CANDIDATES {
        if cursor <= start {
            break;
        }
        let Some(relative) = buffer[start..cursor].iter().rposition(|byte| *byte == b'{') else {
            break;
        };
        let candidate = start + relative;
        cursor = candidate;
        let Some((value, consumed)) = parse_leading_object(&buffer[candidate..stop]) else {
            continue;
        };
        if candidate + consumed > offset && consumed <= MAX_JSON_OBJECT_BYTES {
            let text =
                String::from_utf8_lossy(&buffer[candidate..candidate + consumed]).into_owned();
            return Some(JsonObject { value, text });
        }
    }
    None
}

fn parse_leading_object(slice: &[u8]) -> Option<(Value, usize)> {
    let mut stream = serde_json::Deserializer::from_slice(slice).into_iter::<Value>();
    let value = stream.next()?.ok()?;
    if !value.is_object() {
        return None;
    }
    let consumed = stream.byte_offset();
    (consumed > 0).then_some((value, consumed))
}

fn parse_leading_object_str(slice: &str) -> Option<(Value, usize)> {
    let mut stream = serde_json::Deserializer::from_str(slice).into_iter::<Value>();
    let value = stream.next()?.ok()?;
    if !value.is_object() {
        return None;
    }
    let consumed = stream.byte_offset();
    (consumed > 0).then_some((value, consumed))
}

fn decode_chunk(buffer: &[u8], start: usize, stop: usize, utf16: bool) -> String {
    if !utf16 {
        return String::from_utf8_lossy(&buffer[start..stop]).into_owned();
    }
    let mut units = Vec::with_capacity((stop - start) / 2);
    for pair in buffer[start..stop].chunks_exact(2) {
        units.push(u16::from_le_bytes([pair[0], pair[1]]));
    }
    String::from_utf16_lossy(&units)
}

fn object_string(map: &Map<String, Value>, names: &[&str]) -> Option<String> {
    for name in names {
        let Some(value) = map.get(*name) else {
            continue;
        };
        let text = match value {
            Value::String(text) => Some(text.trim().to_string()),
            Value::Number(number) => number
                .as_i64()
                .filter(|value| *value > 0)
                .map(|value| value.to_string()),
            _ => None,
        };
        if let Some(text) = text {
            if is_valid_raw_value(&text) {
                return Some(text);
            }
        }
    }
    None
}

fn extract_message_id(map: &Map<String, Value>) -> Option<String> {
    if let Some(mid) = object_string(map, MID_KEYS) {
        if is_valid_message_id(&mid) {
            return Some(mid);
        }
    }
    for (key, value) in map {
        if CONTENT_KEYS.contains(&key.as_str()) {
            continue;
        }
        let Some(text) = value.as_str() else {
            continue;
        };
        let text = text.trim();
        if text.ends_with(".PNM") && is_valid_message_id(text) && valid_pnm_prefix(text) {
            return Some(text.to_string());
        }
    }
    None
}

fn valid_pnm_prefix(value: &str) -> bool {
    let Some(prefix) = value.strip_suffix(".PNM") else {
        return false;
    };
    !prefix.is_empty()
        && prefix.len() <= 120
        && prefix
            .chars()
            .all(|character| character.is_ascii_alphanumeric() || matches!(character, '-' | '_'))
}

fn is_valid_message_id(value: &str) -> bool {
    let value = value.trim();
    !value.is_empty()
        && value.len() <= 128
        && !value.chars().any(|character| {
            character.is_control() || character == '\u{FFFD}' || character.is_whitespace()
        })
        && !value.contains(['"', '{', '}', '\\'])
}

fn is_valid_raw_value(value: &str) -> bool {
    let value = value.trim();
    !value.is_empty()
        && value.len() <= 200
        && !value
            .chars()
            .any(|character| character.is_control() || character == '\u{FFFD}')
}

fn clean_identity(raw: &str) -> Option<String> {
    let cleaned = clean_ali_id(Some(raw))?;
    let cleaned = cleaned.trim();
    if !is_valid_identity(cleaned) {
        return None;
    }
    Some(cleaned.to_string())
}

fn is_valid_identity(value: &str) -> bool {
    let value = value.trim();
    !value.is_empty()
        && value.len() <= 128
        && value != "unknown"
        && !value.eq_ignore_ascii_case("unknown-shop")
        && !value.chars().any(|character| {
            character.is_control() || character == '\u{FFFD}' || character.is_whitespace()
        })
        && !value.contains(['.', '/', '\\', '{', '}', '"', '\''])
}

fn is_numeric_id(value: &str) -> bool {
    let value = value.trim();
    value.len() >= 6 && value.chars().all(|character| character.is_ascii_digit())
}

fn is_valid_conversation_id(value: &str) -> bool {
    let value = value.trim();
    !value.is_empty()
        && value.len() <= 200
        && !value.eq_ignore_ascii_case("unknown-shop")
        && !value.to_ascii_lowercase().starts_with("unknown-shop.")
        && !value.chars().any(|character| {
            character.is_control() || character == '\u{FFFD}' || character.is_whitespace()
        })
        && !value.contains(['"', '{', '}', '\\'])
}

fn extract_identity(map: &Map<String, Value>, names: &[&str]) -> (Option<String>, Option<String>) {
    for name in names {
        let Some(value) = map.get(*name) else {
            continue;
        };
        match value {
            Value::String(text) => {
                let text = text.trim();
                if is_valid_raw_value(text) {
                    return (Some(text.to_string()), None);
                }
            }
            Value::Number(number) => {
                if let Some(number) = number.as_i64().filter(|value| *value > 0) {
                    let text = number.to_string();
                    return (Some(text.clone()), Some(text));
                }
            }
            Value::Object(object) => {
                let nick = object_string(object, IDENTITY_NICK_KEYS);
                let target = object_string(object, IDENTITY_TARGET_KEYS);
                if nick.is_some() || target.is_some() {
                    return (nick, target);
                }
            }
            _ => {}
        }
    }
    (None, None)
}

fn extract_direction_hint(map: &Map<String, Value>) -> Option<bool> {
    for key in ["direction", "dir", "messageDirection", "msgDirection"] {
        let Some(value) = map.get(key) else {
            continue;
        };
        if let Some(text) = value.as_str() {
            if let Some(direction) = parse_direction_text(text) {
                return Some(direction);
            }
        }
        if let Some(number) = value.as_i64() {
            if number == 1 {
                return Some(true);
            }
            if number == 0 {
                return Some(false);
            }
        }
    }
    for key in ["senderType", "fromType", "senderRole", "role"] {
        let Some(text) = map.get(key).and_then(Value::as_str) else {
            continue;
        };
        if let Some(direction) = parse_direction_text(text) {
            return Some(direction);
        }
    }
    for key in [
        "isSelf",
        "is_self",
        "fromSelf",
        "from_self",
        "isSend",
        "is_send",
        "self",
        "mine",
        "outgoing",
    ] {
        let Some(value) = map.get(key) else {
            continue;
        };
        match value {
            Value::Bool(value) => return Some(*value),
            Value::Number(number) => {
                if number.as_i64() == Some(1) {
                    return Some(true);
                }
                if number.as_i64() == Some(0) {
                    return Some(false);
                }
            }
            Value::String(text) => {
                let lower = text.trim().to_ascii_lowercase();
                if matches!(
                    lower.as_str(),
                    "1" | "true" | "yes" | "out" | "send" | "sent"
                ) {
                    return Some(true);
                }
                if matches!(
                    lower.as_str(),
                    "0" | "false" | "no" | "in" | "recv" | "receive"
                ) {
                    return Some(false);
                }
            }
            _ => {}
        }
    }
    None
}

fn parse_direction_text(raw: &str) -> Option<bool> {
    let lower = raw.trim().to_ascii_lowercase();
    if matches!(
        lower.as_str(),
        "out"
            | "outgoing"
            | "send"
            | "sent"
            | "self"
            | "agent"
            | "seller"
            | "operator"
            | "1"
            | "true"
    ) {
        return Some(true);
    }
    if matches!(
        lower.as_str(),
        "in" | "incoming" | "recv" | "receive" | "received" | "customer" | "buyer" | "0" | "false"
    ) {
        return Some(false);
    }
    None
}

fn object_message_content(map: &Map<String, Value>) -> String {
    for name in CONTENT_KEYS {
        let Some(value) = map.get(*name) else {
            continue;
        };
        let normalized = match value {
            Value::String(text) => normalize_message_text(text),
            Value::Array(_) | Value::Object(_) => {
                json_value_to_message_text(value).unwrap_or_default()
            }
            _ => String::new(),
        };
        if !normalized.is_empty() {
            return normalized;
        }
    }
    String::new()
}

fn json_value_to_message_text(value: &Value) -> Option<String> {
    match value {
        Value::String(text) => {
            let normalized = normalize_message_text(text);
            (!normalized.is_empty()).then_some(normalized)
        }
        Value::Array(items) => {
            let parts = items
                .iter()
                .filter_map(json_value_to_message_text)
                .collect::<Vec<_>>();
            (!parts.is_empty()).then(|| parts.join("\n"))
        }
        Value::Object(_) => {
            let serialized = serde_json::to_string(value).ok()?;
            let normalized = normalize_message_text(&serialized);
            (!normalized.is_empty()).then_some(normalized)
        }
        _ => None,
    }
}

fn object_fallback_content(map: &Map<String, Value>) -> String {
    let names = &["title", "summary", "description", "desc", "cnName"][..];
    if let Some(value) = object_string(map, names) {
        let normalized = normalize_message_text(&value);
        if !normalized.is_empty() {
            return normalized;
        }
    }
    String::new()
}

fn normalize_json_message_type(raw: &str) -> &'static str {
    let lower = raw.trim().to_ascii_lowercase();
    if lower.contains("image")
        || lower.contains("pic")
        || matches!(lower.as_str(), "photo" | "picture")
    {
        return "image";
    }
    if lower.contains("file") || lower.contains("attach") {
        return "file";
    }
    if matches!(
        lower.as_str(),
        "read" | "internal" | "system" | "notice" | "tip" | "prompt"
    ) {
        return "internal";
    }
    "text"
}

fn extract_object_timestamp(map: &Map<String, Value>) -> Option<u64> {
    for key in TIME_KEYS {
        let Some(value) = map.get(*key) else {
            continue;
        };
        if let Some(timestamp) = parse_time_value(value) {
            return Some(timestamp);
        }
    }
    None
}

fn parse_time_value(value: &Value) -> Option<u64> {
    match value {
        Value::Number(number) => {
            if let Some(parsed) = number.as_i64() {
                normalize_timestamp(parsed)
            } else {
                number.as_f64().and_then(parse_float_timestamp)
            }
        }
        Value::String(text) => {
            let trimmed = text.trim().trim_matches('"');
            if let Ok(parsed) = trimmed.parse::<i64>() {
                normalize_timestamp(parsed)
            } else {
                trimmed.parse::<f64>().ok().and_then(parse_float_timestamp)
            }
        }
        _ => None,
    }
}

fn parse_float_timestamp(parsed: f64) -> Option<u64> {
    if !parsed.is_finite() {
        return None;
    }
    let value = if parsed < 1.0e11 {
        (parsed * 1000.0) as i64
    } else {
        parsed as i64
    };
    normalize_timestamp(value)
}

fn normalize_timestamp(parsed: i64) -> Option<u64> {
    if (946_684_800_000..=4_102_444_800_000).contains(&parsed) {
        Some(parsed as u64)
    } else if (946_684_800..=4_102_444_800).contains(&parsed) {
        Some((parsed * 1_000) as u64)
    } else {
        None
    }
}

fn first_non_empty<const N: usize>(values: [Option<String>; N]) -> Option<String> {
    values
        .into_iter()
        .flatten()
        .map(|value| value.trim().to_string())
        .find(|value| !value.is_empty())
}

fn now_millis() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|value| value.as_millis() as u64)
        .unwrap_or(0)
}

/// Extract the first quoted string following any requested field name.
pub fn extract_string_field(text: &str, names: &[&str]) -> Option<String> {
    for name in names {
        let needle = format!("\"{name}\"");
        let mut search = 0usize;
        while let Some(relative) = text[search..].find(&needle) {
            let position = search + relative;
            let after_field = position + needle.len();
            search = after_field;
            let after = &text[after_field..];
            let trimmed = after.trim_start();
            if !trimmed.starts_with(':') {
                continue;
            }
            if let Some(value) = quoted_string(&trimmed[1..]) {
                return Some(value);
            }
        }
    }
    None
}

fn quoted_string(text: &str) -> Option<String> {
    let trimmed = text.trim_start();
    if !trimmed.starts_with('"') {
        return None;
    }
    let mut escaped = false;
    for (index, character) in trimmed.char_indices().skip(1) {
        if escaped {
            escaped = false;
            continue;
        }
        if character == '\\' {
            escaped = true;
            continue;
        }
        if character == '"' {
            let literal = &trimmed[..index + 1];
            return Some(
                serde_json::from_str::<String>(literal)
                    .unwrap_or_else(|_| trimmed[1..index].to_string()),
            );
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::CollectorConfig;

    #[test]
    fn extracts_fields_with_long_target_names() {
        let text = r#"{"senderTargetId":"2223362706600","content":"您好"}"#;

        assert_eq!(
            extract_string_field(text, &["senderTargetId"]),
            Some("2223362706600".to_string())
        );
        assert_eq!(
            extract_string_field(text, &["content"]),
            Some("您好".to_string())
        );
    }

    #[test]
    fn parses_ascii_json_record() {
        let mut config = CollectorConfig::from_env();
        config.operator_account = "tb940472610424".into();
        config.operator_user_id = "2223362706600".into();
        config.collector_id = "collector-1".into();
        let text = r#"x{"mid":"m-1","content":"付款失败了","sid":"conv-1","buyerId":"2218407736478","sender":"2218407736478","receiver":"tb940472610424","timestamp":1794704327469}"#;
        let offset = text.find(r#""mid""#).expect("signature");

        let event = parse_json_like(
            &mut config,
            text.as_bytes(),
            offset,
            text.len(),
            false,
            0x1000,
            false,
        )
        .expect("event");

        assert_eq!(event.event_id, "qn-m-1");
        assert_eq!(event.payload.account_id.as_deref(), Some("tb940472610424"));
        assert_eq!(event.payload.conversation_id.as_deref(), Some("conv-1"));
        assert_eq!(event.payload.message.as_ref().unwrap().text, "付款失败了");
        assert!(!event.is_operator_message());
    }

    #[test]
    fn parses_image_only_json_record_with_sanitized_attachment() {
        let mut config = CollectorConfig::from_env();
        config.operator_account = "tb940472610424".into();
        config.operator_user_id = "2223362706600".into();
        config.collector_id = "collector-1".into();
        let text = r#"x{"mid":"m-img","msgType":"image","content":"","sid":"conv-img","buyerId":"2218407736478","sender":"2218407736478","receiver":"tb940472610424","picUrl":"https:\/\/user:secret@cdn.example.invalid\/chat\/a.png?token=secret#frag","timestamp":1794704327469}"#;
        let offset = text.find(r#""mid""#).expect("signature");

        let event = parse_json_like(
            &mut config,
            text.as_bytes(),
            offset,
            text.len(),
            false,
            0x1000,
            false,
        )
        .expect("event");
        let message = event.payload.message.as_ref().expect("message");
        assert_eq!(message.message_type, "image");
        assert_eq!(message.text, "");
        let attachments = message.attachments.as_ref().expect("attachments");
        assert_eq!(attachments.len(), 1);
        assert_eq!(
            attachments[0]["uri"],
            "https://cdn.example.invalid/chat/a.png"
        );
        assert_eq!(attachments[0]["content_type"], "image/png");
    }

    #[test]
    fn outbound_without_configured_operator_uses_sender_not_buyer_receiver() {
        let mut config = CollectorConfig::from_env();
        config.operator_account = "tbshop".into();
        config.operator_user_id = "2223362706600".into();
        config.collector_id = "collector-1".into();
        let text = r#"x{"mid":"m-out","content":"好的亲亲","sid":"2223047093745.1-2223362706600.1#11001@cntaobao","sender":"tbshop","receiver":"2218407736478","timestamp":1794704327469}"#;
        let offset = text.find(r#""mid""#).expect("signature");
        // Now clear operator_account nickname but keep numeric operator user id.
        config.operator_account = String::new();
        config.operator_user_id = "tbshop".into();

        let event = parse_json_like(
            &mut config,
            text.as_bytes(),
            offset,
            text.len(),
            false,
            0x1000,
            false,
        )
        .expect("event");

        assert!(event.is_operator_message());
        assert_eq!(event.payload.account_id.as_deref(), Some("tbshop"));
        assert_ne!(
            event.payload.account_id.as_deref(),
            event.payload.buyer_id.as_deref()
        );
    }

    #[test]
    fn missing_sid_composes_standard_cid_when_numeric_buyer_and_seller_exist() {
        let mut config = CollectorConfig::from_env();
        config.operator_account = "tb940472610424".into();
        config.operator_user_id = "2223362706600".into();
        config.collector_id = "collector-1".into();
        let text = r#"x{"mid":"m-nocid","content":"催发货","buyerId":"2218407736478","sender":"2218407736478","receiver":"tb940472610424","timestamp":1794704327469}"#;
        let offset = text.find(r#""mid""#).expect("signature");

        let event = parse_json_like(
            &mut config,
            text.as_bytes(),
            offset,
            text.len(),
            false,
            0x1000,
            false,
        )
        .expect("event");

        assert_eq!(
            event.payload.conversation_id.as_deref(),
            Some("2218407736478.1-2223362706600.1#11001@cntaobao")
        );
    }

    #[test]
    fn extracts_numeric_timestamp_instead_of_scan_time() {
        let mut config = CollectorConfig::from_env();
        config.operator_account = "tb940472610424".into();
        config.operator_user_id = "2223362706600".into();
        config.collector_id = "collector-1".into();
        let text = r#"x{"mid":"m-time","content":"你好","sid":"conv-1","sender":"2218407736478","receiver":"tb940472610424","timestamp":1794704327469}"#;
        let offset = text.find(r#""mid""#).expect("signature");

        let event = parse_json_like(
            &mut config,
            text.as_bytes(),
            offset,
            text.len(),
            false,
            0x1000,
            false,
        )
        .expect("event");

        assert_eq!(event.occurred_at, "2026-11-15T00:58:47.469Z");
    }

    #[test]
    fn formats_escaped_card_content_in_json_record() {
        let mut config = CollectorConfig::from_env();
        config.operator_account = "tb940472610424".into();
        config.operator_user_id = "2223362706600".into();
        config.collector_id = "collector-1".into();
        let text = r#"x{"mid":"m-card","msgType":"text","content":"{\"cnName\":\"卖家已发货\",\"content\":[\"买家ID: nd33363\",\"金额: 509.00元\"]}","sid":"conv-card","sender":"2218407736478","receiver":"tb940472610424","timestamp":1794704327469}"#;
        let offset = text.find(r#""mid""#).expect("signature");

        let event = parse_json_like(
            &mut config,
            text.as_bytes(),
            offset,
            text.len(),
            false,
            0x1000,
            false,
        )
        .expect("event");
        let message = event.payload.message.as_ref().expect("message");

        assert_eq!(
            message.text,
            "[卖家已发货]\n买家ID: nd33363\n金额: 509.00元"
        );
        assert!(!message.text.contains("bizId"));
    }

    #[test]
    fn preserves_read_receipts_with_text_and_drops_only_empty_records() {
        let mut config = CollectorConfig::from_env();
        config.operator_account = "tb940472610424".into();
        config.operator_user_id = "2223362706600".into();
        config.collector_id = "collector-1".into();
        let read_with_text = r#"x{"mid":"m-read","msgType":"read","content":"产业带","sid":"conv-1","sender":"2218407736478","receiver":"tb940472610424","timestamp":1794704327469}"#;
        let offset = read_with_text.find(r#""mid""#).expect("signature");
        let event = parse_json_like(
            &mut config,
            read_with_text.as_bytes(),
            offset,
            read_with_text.len(),
            false,
            0x1000,
            false,
        )
        .expect("read note should be preserved");
        let message = event.payload.message.as_ref().expect("message");
        assert_eq!(message.message_type, "internal");
        assert_eq!(message.text, "产业带");

        let fallback_title = r#"x{"mid":"m-title","msgType":"text","content":"","title":"订单备注提醒","sid":"conv-1","sender":"2218407736478","receiver":"tb940472610424","timestamp":1794704327469}"#;
        let offset = fallback_title.find(r#""mid""#).expect("signature");
        let event = parse_json_like(
            &mut config,
            fallback_title.as_bytes(),
            offset,
            fallback_title.len(),
            false,
            0x1000,
            false,
        )
        .expect("title fallback should be parsed");
        assert_eq!(
            event.payload.message.as_ref().expect("message").text,
            "订单备注提醒"
        );

        for text in [
            r#"x{"mid":"m-read-empty","msgType":"read","content":"","sid":"conv-1","sender":"2218407736478","receiver":"tb940472610424","timestamp":1794704327469}"#,
            r#"x{"mid":"m-empty","msgType":"text","content":"","sid":"conv-1","sender":"2218407736478","receiver":"tb940472610424","timestamp":1794704327469}"#,
        ] {
            let offset = text.find(r#""mid""#).expect("signature");
            assert!(parse_json_like(
                &mut config,
                text.as_bytes(),
                offset,
                text.len(),
                false,
                0x1000,
                false,
            )
            .is_none());
        }
    }

    #[test]
    fn learns_staff_alias_for_json_direction() {
        let mut config = CollectorConfig::from_env();
        config.operator_account = "ZhangYue".into();
        config.operator_aliases.clear();
        config.collector_id = "collector-1".into();
        let text = r#"x{"mid":"m-op","content":"大部分市区县城里都是包送货安装的","sid":"conv-op","sender":"cntaobao谢罗123456789:七月","receiver":"cntaobaoqq扯淡青春","timestamp":1794704327469}"#;
        let offset = text.find(r#""mid""#).expect("signature");

        let event = parse_json_like(
            &mut config,
            text.as_bytes(),
            offset,
            text.len(),
            false,
            0x1000,
            false,
        )
        .expect("event");

        assert!(event.is_operator_message());
        assert_eq!(event.payload.buyer_id.as_deref(), Some("qq扯淡青春"));
    }

    #[test]
    fn marks_platform_prompt_as_internal_from_json_record() {
        let mut config = CollectorConfig::from_env();
        config.operator_account = "tb940472610424".into();
        config.operator_user_id = "2223362706600".into();
        config.collector_id = "collector-1".into();
        let text = r#"x{"mid":"m-notice","msgType":"text","content":"请做好用户接待，及时解决问题，2分钟后系统会发送买家评价卡片。","sid":"conv-notice","sender":"2218407736478","receiver":"tb940472610424","timestamp":1794704327469}"#;
        let offset = text.find(r#""mid""#).expect("signature");

        let event = parse_json_like(
            &mut config,
            text.as_bytes(),
            offset,
            text.len(),
            false,
            0x1000,
            false,
        )
        .expect("event");

        assert_eq!(
            event
                .payload
                .message
                .as_ref()
                .expect("message")
                .message_type,
            "internal"
        );
    }
    #[test]
    fn parses_outbound_json_with_identity_objects() {
        let mut config = CollectorConfig::from_env();
        config.operator_account = "ZhangYue".into();
        config.operator_aliases.clear();
        config.collector_id = "collector-1".into();
        let text = r#"x{"mid":"1794704327470003.PNM","content":"对象形式的客服回复","sid":"conv-obj","sender":{"targetId":"2223362706600","nick":"cntaobao谢罗123456789:七月"},"receiver":{"targetId":"2218407736478","nick":"cntaobao王恒tttttytttyyyhu"},"timestamp":1794704327469}"#;
        let offset = text.find(r#""mid""#).expect("signature");

        let event = parse_json_like(
            &mut config,
            text.as_bytes(),
            offset,
            text.len(),
            false,
            0x1000,
            false,
        )
        .expect("event");

        assert!(event.is_operator_message());
        assert_eq!(
            event.payload.buyer_id.as_deref(),
            Some("王恒tttttytttyyyhu")
        );
        assert_eq!(
            event.payload.message.as_ref().unwrap().text,
            "对象形式的客服回复"
        );
    }

    #[test]
    fn ignores_adjacent_json_objects_and_garbage_identities() {
        let mut config = CollectorConfig::from_env();
        config.operator_account = "ZhangYue".into();
        config.operator_aliases.clear();
        config.operator_user_id.clear();
        config.seller_id.clear();
        config.operator_seller_ids.clear();
        config.collector_id = "collector-1".into();
        let text = r#"x{"mid":"m-a","content":"真实消息","sid":"2223047093745.1-3074455331.1#11001@cntaobao","buyerId":"2223047093745","sender":"2223047093745","receiver":"3074455331","timestamp":1794704327469}{"type":"UnitComponent","buyerId":"msg.trade.TradeBuyerPay.0","senderTargetId":"7\r\u0005planContent","content":"相邻对象"}"#;
        let offset = text.find(r#""mid""#).expect("signature");

        let event = parse_json_like(
            &mut config,
            text.as_bytes(),
            offset,
            text.len(),
            false,
            0x1000,
            false,
        )
        .expect("event");

        let message = event.payload.message.as_ref().expect("message");
        assert_eq!(message.text, "真实消息");
        assert_eq!(message.message_type, "text");
        assert_eq!(event.payload.buyer_id.as_deref(), Some("2223047093745"));
        assert_eq!(
            event.payload.actor.as_ref().map(|actor| actor.id.as_str()),
            Some("2223047093745")
        );
        assert!(!event.is_operator_message());

        let garbage = r#"x{"mid":"m-bad","content":"乱码","buyerId":"msg.trade.TradeBuyerPay.0","sender":"7\r\u0005planContent","timestamp":1794704327469}"#;
        let offset = garbage.find(r#""mid""#).expect("signature");
        assert!(parse_json_like(
            &mut config,
            garbage.as_bytes(),
            offset,
            garbage.len(),
            false,
            0x1000,
            false,
        )
        .is_none());
    }

    #[test]
    fn recognizes_seller_id_from_conversation_as_operator() {
        let mut config = CollectorConfig::from_env();
        config.operator_account = "ZhangYue".into();
        config.operator_aliases.clear();
        config.operator_user_id.clear();
        config.seller_id.clear();
        config.operator_seller_ids.clear();
        config.collector_id = "collector-1".into();
        let text = r#"x{"mid":"m-welcome","msgType":"text","content":"亲爱的~这里是瑞阳实木家具16年的源头工厂!","cid":"57633953.1-2216061614290.1#11001@cntaobao","buyerId":"57633953","sender":"2216061614290","timestamp":1798884338228}"#;
        let offset = text.find(r#""mid""#).expect("signature");

        let event = parse_json_like(
            &mut config,
            text.as_bytes(),
            offset,
            text.len(),
            false,
            0x1000,
            false,
        )
        .expect("event");

        assert!(event.is_operator_message());
        assert_eq!(event.payload.buyer_id.as_deref(), Some("57633953"));
        assert_eq!(
            event.payload.conversation_id.as_deref(),
            Some("57633953.1-2216061614290.1#11001@cntaobao")
        );
        assert_eq!(
            event.payload.actor.as_ref().map(|actor| actor.id.as_str()),
            Some("2216061614290")
        );
        assert!(config.is_known_seller_id("2216061614290"));
    }

    #[test]
    fn rejects_mismatched_receiver_target_from_other_buyer() {
        let mut config = CollectorConfig::from_env();
        config.operator_account = "ZhangYue".into();
        config.operator_aliases.clear();
        config.operator_user_id.clear();
        config.seller_id.clear();
        config.operator_seller_ids.clear();
        config.collector_id = "collector-1".into();
        let text = r#"x{"mid":"m-mismatch","content":"实木框架床现代简约1.8米双人床","cid":"57633953.1-2216061614290.1#11001@cntaobao","buyerId":"57633953","sender":"57633953","receiverTargetId":"2217592675204","timestamp":1798884338228}"#;
        let offset = text.find(r#""mid""#).expect("signature");

        assert!(parse_json_like(
            &mut config,
            text.as_bytes(),
            offset,
            text.len(),
            false,
            0x1000,
            false,
        )
        .is_none());
    }

    #[test]
    fn parses_pnm_image_object_and_rejects_pnm_in_content_only() {
        let mut config = CollectorConfig::from_env();
        config.operator_account = "ZhangYue".into();
        config.operator_aliases.clear();
        config.operator_user_id.clear();
        config.seller_id.clear();
        config.operator_seller_ids.clear();
        config.collector_id = "collector-1".into();
        let text = r#"x{"mid":"4470258119894.PNM","msgType":"image","content":"","sid":"57633953.1-2216061614290.1#11001@cntaobao","buyerId":"57633953","sender":"57633953","picUrl":"https://img.alicdn.com/imgextra/photo.jpg","timestamp":1798884338228}"#;
        let offset = text.find(r#""mid""#).expect("signature");

        let event = parse_json_like(
            &mut config,
            text.as_bytes(),
            offset,
            text.len(),
            false,
            0x1000,
            false,
        )
        .expect("event");

        let message = event.payload.message.as_ref().expect("message");
        assert_eq!(message.message_type, "image");
        assert_eq!(message.text, "");
        assert_eq!(
            message.attachments.as_ref().expect("attachments")[0]["uri"],
            "https://img.alicdn.com/imgextra/photo.jpg"
        );
        assert_eq!(event.payload.buyer_id.as_deref(), Some("57633953"));

        let content_only = r#"x{"content":"买家发了 4470258119894.PNM 这个编号","sid":"conv-1","sender":"2218407736478","receiver":"tb940472610424","timestamp":1794704327469}"#;
        let offset = content_only.find(".PNM").expect("pnm");
        assert!(parse_json_like(
            &mut config,
            content_only.as_bytes(),
            offset,
            content_only.len(),
            false,
            0x1000,
            false,
        )
        .is_none());
    }

    #[test]
    fn marks_timeout_prompt_and_current_page_hint_as_internal() {
        let mut config = CollectorConfig::from_env();
        config.operator_account = "ZhangYue".into();
        config.operator_aliases.clear();
        config.operator_user_id.clear();
        config.seller_id.clear();
        config.operator_seller_ids.clear();
        config.collector_id = "collector-1".into();
        let text = r#"x{"mid":"m-timeout","msgType":"text","content":"请尽快回复，避免超时","cid":"57633953.1-2216061614290.1#11001@cntaobao","buyerId":"57633953","sender":"57633953","timestamp":1798884338228}"#;
        let offset = text.find(r#""mid""#).expect("signature");

        let event = parse_json_like(
            &mut config,
            text.as_bytes(),
            offset,
            text.len(),
            false,
            0x1000,
            false,
        )
        .expect("event");
        assert_eq!(
            event
                .payload
                .message
                .as_ref()
                .expect("message")
                .message_type,
            "internal"
        );

        let text = r#"x{"mid":"m-page","msgType":"text","content":"当前用户来自 商品详情页","cid":"57633953.1-2216061614290.1#11001@cntaobao","buyerId":"57633953","sender":"57633953","timestamp":1798884338228}"#;
        let offset = text.find(r#""mid""#).expect("signature");
        let event = parse_json_like(
            &mut config,
            text.as_bytes(),
            offset,
            text.len(),
            false,
            0x1000,
            false,
        )
        .expect("event");
        assert_eq!(
            event
                .payload
                .message
                .as_ref()
                .expect("message")
                .message_type,
            "internal"
        );
    }

    #[test]
    fn uses_direction_hint_when_record_has_no_sender_fields() {
        let mut config = CollectorConfig::from_env();
        config.operator_account = "ZhangYue".into();
        config.operator_aliases.clear();
        config.operator_user_id.clear();
        config.seller_id = "2216061614290".into();
        config.operator_seller_ids.clear();
        config.collector_id = "collector-1".into();
        let text = r#"x{"mid":"m-hint","content":"自动欢迎语","buyerId":"57633953","direction":"out","timestamp":1798884338228}"#;
        let offset = text.find(r#""mid""#).expect("signature");

        let event = parse_json_like(
            &mut config,
            text.as_bytes(),
            offset,
            text.len(),
            false,
            0x1000,
            false,
        )
        .expect("event");

        assert!(event.is_operator_message());
        assert_eq!(event.payload.buyer_id.as_deref(), Some("57633953"));
        assert_eq!(
            event.payload.conversation_id.as_deref(),
            Some("57633953.1-2216061614290.1#11001@cntaobao")
        );
    }

    #[test]
    fn marks_platform_service_json_record_as_platform_actor() {
        let mut config = CollectorConfig::from_env();
        config.operator_account = "ZhangYue".into();
        config.operator_aliases.clear();
        config.operator_user_id.clear();
        config.seller_id = "2216377197480".into();
        config.operator_seller_ids.clear();
        config.collector_id = "collector-1".into();
        let text = r#"x{"mid":"m-xiaoer","msgType":"text","content":"官方客服与您协商，请立即跟进","cid":"2221905107656.1-2216377197480.2#11005@cntaobao","sender":"cntaobao徐栖鹤","receiver":"cntaobao盛成家居生活馆:七月","timestamp":1798884338228}"#;
        let offset = text.find(r#""mid""#).expect("signature");

        let event = parse_json_like(
            &mut config,
            text.as_bytes(),
            offset,
            text.len(),
            false,
            0x1000,
            false,
        )
        .expect("platform event");

        let actor = event.payload.actor.as_ref().expect("actor");
        assert_eq!(actor.actor_type, "platform");
        assert_eq!(actor.id, "徐栖鹤");
        assert!(!event.is_operator_message());
        let source = event.payload.source.expect("source");
        assert_eq!(source["platform_service"], true);
        assert_eq!(source["platform_marker"], "conversation_domain:11005");
    }
}
