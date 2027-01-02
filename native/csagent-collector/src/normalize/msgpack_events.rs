//! Convert Qianniu MessagePack observations into canonical platform events.

use csagent_proto::{
    is_platform_notice, is_platform_service_conversation, is_platform_service_text,
    normalize_message_text, Actor, MessageContent, PlatformEvent, PlatformEventPayload,
};

use crate::config::CollectorConfig;
use crate::normalize::attachments::attachments_from_msgpack;
use crate::normalize::msgpack::{self, Value};

/// Parse one Qianniu chat MessagePack record.
pub fn parse_message_pack(
    config: &mut CollectorConfig,
    buffer: &[u8],
    offset: usize,
    end: usize,
    address: u64,
) -> Option<PlatformEvent> {
    let (top, _consumed) = msgpack::decode(&buffer[offset..end], 0).ok()?;
    let body = select_message_body(&top)?;
    let conversation_id = extract_conversation_id(body)?;
    let message_id = extract_message_id(body)?;
    if message_id.is_empty() {
        return None;
    }
    let timestamp = extract_timestamp(body)?;
    if timestamp <= 1_000_000_000_000 {
        return None;
    }

    let content_root = body
        .get(&Value::Int(6))
        .cloned()
        .unwrap_or_else(|| body.clone());
    let (raw_text, content_metadata) = extract_content(&content_root);
    let text = normalize_message_text(&raw_text);
    let attachments = attachments_from_msgpack(&content_root, &message_id);
    if text.trim().is_empty() && attachments.is_empty() {
        return None;
    }
    let message_type = if text.trim().is_empty() && !attachments.is_empty() {
        if attachments.iter().all(|item| {
            item.get("content_type")
                .and_then(serde_json::Value::as_str)
                .is_some_and(|value| value.starts_with("image/"))
        }) {
            "image"
        } else {
            "file"
        }
    } else if is_platform_notice(&text) {
        "internal"
    } else {
        "text"
    };
    let metadata = if has_identity_fields(&content_metadata) {
        content_metadata
    } else {
        find_identity_metadata(&content_root)
            .or_else(|| find_identity_metadata(body))
            .unwrap_or(content_metadata)
    };
    let push_metadata = body.get(&Value::Int(10)).cloned().unwrap_or(Value::Nil);
    let push_msg_type = find_field(&push_metadata, "pushMsgType", 0)
        .and_then(value_text)
        .or_else(|| find_field(body, "pushMsgType", 0).and_then(value_text));

    let scopes: [&Value; 4] = [&metadata, &push_metadata, &content_root, body];
    let sender_nick = identity_nick(&scopes, "sender");
    let receiver_nick = identity_nick(&scopes, "receiver");
    learn_operator_alias_from_nick(config, sender_nick.as_deref());
    learn_operator_alias_from_nick(config, receiver_nick.as_deref());
    let sender_target = target_id_from_scopes(&scopes, &["sender", "fromUser", "from"]);
    let receiver_target = target_id_from_scopes(&scopes, &["receiver", "toUser", "to"]);

    let mut sender = first_non_empty([clean_ali_id(sender_nick.as_deref()), sender_target.clone()]);
    let mut receiver = first_non_empty([
        clean_ali_id(receiver_nick.as_deref()),
        receiver_target.clone(),
    ]);
    let mut sender_is_operator = sender
        .as_deref()
        .is_some_and(|value| is_operator_identity(value, config))
        || sender_target
            .as_deref()
            .is_some_and(|value| is_operator_identity(value, config));
    let mut receiver_is_operator = receiver
        .as_deref()
        .is_some_and(|value| is_operator_identity(value, config))
        || receiver_target
            .as_deref()
            .is_some_and(|value| is_operator_identity(value, config));

    let (buyer_number, seller_number) = conversation_parties(&conversation_id);
    let operator_fallback = first_non_empty([
        (!config.operator_account.trim().is_empty())
            .then(|| config.operator_account.trim().to_string()),
        (!config.operator_user_id.trim().is_empty())
            .then(|| config.operator_user_id.trim().to_string()),
        seller_number,
    ]);
    let buyer_fallback = buyer_number;

    if sender.is_none() && receiver.is_none() {
        sender = buyer_fallback.clone();
        receiver = operator_fallback.clone();
        sender_is_operator = false;
        receiver_is_operator = receiver.is_some();
    } else {
        if sender.is_none() {
            if receiver_is_operator {
                sender = buyer_fallback.clone();
                sender_is_operator = false;
            } else {
                sender = operator_fallback.clone();
                sender_is_operator = sender.is_some();
            }
        }
        if receiver.is_none() {
            if sender_is_operator {
                receiver = buyer_fallback.clone();
                receiver_is_operator = false;
            } else {
                receiver = operator_fallback.clone();
                receiver_is_operator = receiver.is_some();
            }
        }
    }
    let sender = sender?;
    let receiver = receiver?;
    if sender == receiver {
        return None;
    }

    let sender_display = display_nick(&scopes, "sender");
    let receiver_display = display_nick(&scopes, "receiver");
    let send_hint = extract_send_hint(body, &push_metadata);
    let outgoing = match send_hint {
        Some(true) => true,
        _ => sender_is_operator && !receiver_is_operator,
    };
    let platform_conversation = is_platform_service_conversation(&conversation_id);
    let platform_text = is_platform_service_text(&text);
    let platform_service = !outgoing && (platform_conversation || platform_text);
    let platform_marker = platform_service.then_some({
        if platform_conversation {
            "conversation_domain:11005"
        } else {
            "text:official_customer_service"
        }
    });
    let inbound_display = sender_display
        .clone()
        .filter(|value| !is_operator_identity(value, config));
    let outbound_display = receiver_display
        .clone()
        .filter(|value| !is_operator_identity(value, config));
    let buyer = if outgoing {
        if !receiver_is_operator {
            outbound_display.clone().unwrap_or_else(|| receiver.clone())
        } else {
            buyer_fallback
                .clone()
                .or_else(|| (!sender_is_operator).then(|| sender.clone()))?
        }
    } else if !sender_is_operator {
        inbound_display.clone().unwrap_or_else(|| sender.clone())
    } else {
        buyer_fallback
            .clone()
            .or_else(|| (!receiver_is_operator).then(|| receiver.clone()))?
    };
    let operator_account = if !config.operator_account.is_empty() {
        config.operator_account.clone()
    } else if outgoing {
        operator_fallback
            .clone()
            .or_else(|| receiver_is_operator.then(|| receiver.clone()))?
    } else {
        Some(receiver.clone()).or_else(|| operator_fallback.clone())?
    };

    learn_operator_seller_from_conversation(config, Some(&conversation_id));
    let actor_id = if outgoing {
        sender_target
            .clone()
            .filter(|target| is_operator_identity(target, config))
            .or_else(|| Some(sender.clone()).filter(|value| is_operator_identity(value, config)))
            .or_else(|| operator_fallback.clone())
            .or_else(|| sender_target.clone())
            .or_else(|| Some(sender.clone()))?
    } else {
        sender_target
            .clone()
            .or_else(|| inbound_display.clone())
            .or_else(|| Some(sender.clone()))
            .or_else(|| buyer_fallback.clone())?
    };
    let source = serde_json::json!({
        "detection_source": "memory_msgpack",
        "memory_address": format!("{address:016x}"),
        "sender_target_id": sender_target,
        "receiver_target_id": receiver_target,
        "sender_nick": sender_nick,
        "receiver_nick": receiver_nick,
        "sender_display_name": sender_display,
        "receiver_display_name": receiver_display,
        "buyer_id": buyer,
        "direction": if outgoing { "out" } else { "in" },
        "push_msg_type": push_msg_type,
        "platform_service": platform_service,
        "platform_marker": platform_marker,
    });

    Some(PlatformEvent {
        schema_version: csagent_proto::PROTOCOL_VERSION.to_string(),
        event_id: format!("qn-{message_id}"),
        message_type: "platform.message.created".to_string(),
        producer: "csagent-native-collector".to_string(),
        producer_instance: config.producer_instance.clone(),
        trace_id: None,
        causation_id: None,
        occurred_at: csagent_proto::unix_millis_to_rfc3339(timestamp as u64),
        sent_at: csagent_proto::unix_millis_to_rfc3339(timestamp as u64),
        sequence: timestamp as u64,
        idempotency_key: format!("qn-{message_id}"),
        payload: PlatformEventPayload {
            platform: config.platform.clone(),
            shop_id: config.shop_id.clone(),
            account_id: Some(operator_account),
            buyer_id: Some(buyer.clone()),
            customer_profile: None,
            conversation_id: Some(conversation_id),
            actor: Some(Actor {
                actor_type: if outgoing {
                    "agent".to_string()
                } else if platform_service {
                    "platform".to_string()
                } else {
                    "customer".to_string()
                },
                id: actor_id,
            }),
            message: Some(MessageContent {
                source_message_id: message_id.clone(),
                message_type: message_type.to_string(),
                text,
                attachments: (!attachments.is_empty()).then_some(attachments),
            }),
            order: None,
            logistics: None,
            source: Some(source),
        },
    })
}

fn extract_send_hint(body: &Value, push_metadata: &Value) -> Option<bool> {
    for scope in [push_metadata, body] {
        for key in [
            "pushMsgType",
            "push_msg_type",
            "sendType",
            "send_type",
            "direction",
            "msgDirection",
        ] {
            let Some(value) = find_field(scope, key, 0).and_then(value_text) else {
                continue;
            };
            let lower = value.to_ascii_lowercase();
            if lower.contains("send") || lower.contains("out") || lower == "self" || lower == "1" {
                return Some(true);
            }
            if lower.contains("recv") || lower.contains("receive") || lower == "in" || lower == "0"
            {
                return Some(false);
            }
        }
    }
    None
}

fn select_message_body(top: &Value) -> Option<&Value> {
    if let Some(body) = top.get(&Value::Int(1)) {
        if matches!(body, Value::Map(_)) && body_has_message_signal(body) {
            return Some(body);
        }
    }
    if matches!(top, Value::Map(_)) && body_has_message_signal(top) {
        return Some(top);
    }
    find_message_body(top, 0)
}

fn find_message_body(value: &Value, depth: usize) -> Option<&Value> {
    if depth > 8 {
        return None;
    }
    match value {
        Value::Map(entries) => {
            if body_has_message_signal(value) {
                return Some(value);
            }
            for (_, child) in entries {
                if let Some(found) = find_message_body(child, depth + 1) {
                    return Some(found);
                }
            }
            None
        }
        Value::Array(items) => {
            for item in items {
                if let Some(found) = find_message_body(item, depth + 1) {
                    return Some(found);
                }
            }
            None
        }
        _ => None,
    }
}

fn body_has_message_signal(value: &Value) -> bool {
    value.get(&Value::Int(3)).is_some()
        || find_field(value, "mid", 0).is_some()
        || find_string_matching(value, &|candidate| candidate.ends_with(".PNM"), 0).is_some()
        || (value
            .get(&Value::Int(2))
            .and_then(value_text)
            .is_some_and(|candidate| looks_like_conversation_id(&candidate))
            && value
                .get(&Value::Int(5))
                .and_then(Value::as_i64)
                .is_some_and(|timestamp| timestamp > 1_000_000_000_000))
}

fn looks_like_conversation_id(value: &str) -> bool {
    value.contains("@cntaobao")
        || value.contains("#11001")
        || value.contains(".1-")
        || value.starts_with("refundRemind_")
        || value.starts_with("aftersales_")
}

fn extract_message_id(body: &Value) -> Option<String> {
    if let Some(value) = body.get(&Value::Int(3)).and_then(value_text) {
        if !value.is_empty() {
            return Some(value);
        }
    }
    for key in [
        "mid",
        "messageId",
        "message_id",
        "msgId",
        "msgID",
        "msg_id",
        "clientMsgId",
        "client_msg_id",
        "sourceMessageId",
    ] {
        if let Some(value) = find_field(body, key, 0).and_then(value_text) {
            if !value.is_empty() {
                return Some(value);
            }
        }
    }
    find_string_matching(body, &|candidate| candidate.ends_with(".PNM"), 0)
}

fn extract_conversation_id(body: &Value) -> Option<String> {
    if let Some(value) = body.get(&Value::Int(2)).and_then(value_text) {
        if !value.is_empty() {
            return Some(value);
        }
    }
    for key in [
        "conversationId",
        "conversation_id",
        "cid",
        "sid",
        "sessionId",
        "session_id",
    ] {
        if let Some(value) = find_field(body, key, 0).and_then(value_text) {
            if !value.is_empty() {
                return Some(value);
            }
        }
    }
    find_string_matching(
        body,
        &|candidate| {
            candidate.contains("@cntaobao")
                || candidate.contains("#11001")
                || candidate.contains(".1-")
                || candidate.starts_with("refundRemind_")
                || candidate.starts_with("aftersales_")
        },
        0,
    )
}

fn extract_timestamp(body: &Value) -> Option<i64> {
    if let Some(timestamp) = body
        .get(&Value::Int(5))
        .and_then(Value::as_i64)
        .filter(|value| (1_000_000_000_000..=4_000_000_000_000).contains(value))
    {
        return Some(timestamp);
    }
    for key in [
        "time",
        "timestamp",
        "createTime",
        "sendTime",
        "occurredAt",
        "occurred_at",
    ] {
        if let Some(value) = find_field(body, key, 0) {
            if let Some(timestamp) = timestamp_value(value) {
                return Some(timestamp);
            }
        }
    }
    find_timestamp(body, 0)
}

fn timestamp_value(value: &Value) -> Option<i64> {
    let parsed = match value {
        Value::Int(value) => Some(*value),
        Value::Float(value) if value.is_finite() => Some(*value as i64),
        Value::Str(value) => value.trim().parse::<i64>().ok(),
        _ => None,
    }?;
    (1_000_000_000_000..=4_000_000_000_000)
        .contains(&parsed)
        .then_some(parsed)
}

fn find_timestamp(value: &Value, depth: usize) -> Option<i64> {
    if depth > 8 {
        return None;
    }
    let mut best: Option<i64> = None;
    match value {
        Value::Map(entries) => {
            for (_, child) in entries {
                if let Some(timestamp) = timestamp_value(child) {
                    best = Some(best.map_or(timestamp, |current| current.max(timestamp)));
                } else if let Some(timestamp) = find_timestamp(child, depth + 1) {
                    best = Some(best.map_or(timestamp, |current| current.max(timestamp)));
                }
            }
        }
        Value::Array(items) => {
            for child in items {
                if let Some(timestamp) = timestamp_value(child) {
                    best = Some(best.map_or(timestamp, |current| current.max(timestamp)));
                } else if let Some(timestamp) = find_timestamp(child, depth + 1) {
                    best = Some(best.map_or(timestamp, |current| current.max(timestamp)));
                }
            }
        }
        _ => {}
    }
    best
}

fn extract_content(root: &Value) -> (String, Value) {
    let mut candidates = Vec::new();
    collect_content_candidates(root, 0, &mut candidates);
    candidates.sort_by(|left, right| right.0.cmp(&left.0).then(left.1.cmp(&right.1)));
    if let Some((_, _, text, metadata)) = candidates.into_iter().next() {
        return (text, metadata);
    }
    (String::new(), Value::Nil)
}

fn collect_content_candidates(
    value: &Value,
    depth: usize,
    candidates: &mut Vec<(u8, usize, String, Value)>,
) {
    if depth > 8 || candidates.len() >= 48 {
        return;
    }
    match value {
        Value::Map(entries) => {
            let metadata = value.get(&Value::Int(2)).cloned().unwrap_or(Value::Nil);
            let mut text: Option<&str> = value.get(&Value::Int(1)).and_then(Value::as_str);
            if text.is_none() {
                for key in ["text", "content", "msg", "message"] {
                    if let Some(found) = value
                        .get(&Value::Str(key.to_string()))
                        .and_then(Value::as_str)
                    {
                        text = Some(found);
                        break;
                    }
                }
            }
            if let Some(text) = text {
                let mut score = 0u8;
                if !text.trim().is_empty() {
                    score = score.saturating_add(2);
                }
                if has_identity_fields(&metadata) {
                    score = score.saturating_add(4);
                }
                if value.get(&Value::Int(3)).is_some() {
                    score = score.saturating_add(1);
                }
                if value.get(&Value::Int(1)).is_some() {
                    score = score.saturating_add(1);
                }
                candidates.push((score, depth, text.to_string(), metadata));
            }
            for (_, child) in entries {
                collect_content_candidates(child, depth + 1, candidates);
            }
        }
        Value::Array(items) => {
            for child in items {
                collect_content_candidates(child, depth + 1, candidates);
            }
        }
        _ => {}
    }
}

fn has_identity_fields(value: &Value) -> bool {
    if !matches!(value, Value::Map(_)) {
        return false;
    }
    [
        "sender_nick",
        "receiver_nick",
        "senderNick",
        "receiverNick",
        "sender",
        "receiver",
        "fromUser",
        "toUser",
        "from",
        "to",
    ]
    .iter()
    .any(|key| value.get(&Value::Str((*key).to_string())).is_some())
}

fn find_identity_metadata(value: &Value) -> Option<Value> {
    find_identity_metadata_at(value, 0)
}

fn find_identity_metadata_at(value: &Value, depth: usize) -> Option<Value> {
    if depth > 8 {
        return None;
    }
    match value {
        Value::Map(entries) => {
            if has_identity_fields(value) {
                return Some(value.clone());
            }
            for (_, child) in entries {
                if let Some(found) = find_identity_metadata_at(child, depth + 1) {
                    return Some(found);
                }
            }
            None
        }
        Value::Array(items) => {
            for child in items {
                if let Some(found) = find_identity_metadata_at(child, depth + 1) {
                    return Some(found);
                }
            }
            None
        }
        _ => None,
    }
}

fn find_field<'a>(value: &'a Value, key: &str, depth: usize) -> Option<&'a Value> {
    if depth > 8 {
        return None;
    }
    match value {
        Value::Map(entries) => {
            for (candidate, field) in entries {
                if candidate.as_str() == Some(key) {
                    return Some(field);
                }
            }
            for (_, child) in entries {
                if let Some(found) = find_field(child, key, depth + 1) {
                    return Some(found);
                }
            }
            None
        }
        Value::Array(items) => {
            for child in items {
                if let Some(found) = find_field(child, key, depth + 1) {
                    return Some(found);
                }
            }
            None
        }
        _ => None,
    }
}

fn find_string_matching<F>(value: &Value, predicate: &F, depth: usize) -> Option<String>
where
    F: Fn(&str) -> bool,
{
    if depth > 8 {
        return None;
    }
    match value {
        Value::Str(candidate) => {
            let trimmed = candidate.trim();
            (!trimmed.is_empty() && predicate(trimmed)).then(|| trimmed.to_string())
        }
        Value::Map(entries) => {
            for (_, child) in entries {
                if let Some(found) = find_string_matching(child, predicate, depth + 1) {
                    return Some(found);
                }
            }
            None
        }
        Value::Array(items) => {
            for child in items {
                if let Some(found) = find_string_matching(child, predicate, depth + 1) {
                    return Some(found);
                }
            }
            None
        }
        _ => None,
    }
}

fn value_text(value: &Value) -> Option<String> {
    match value {
        Value::Str(text) => {
            let trimmed = text.trim();
            (!trimmed.is_empty()).then(|| trimmed.to_string())
        }
        Value::Int(number) => Some(number.to_string()),
        _ => None,
    }
}

fn identity_nick(scopes: &[&Value], side: &str) -> Option<String> {
    let direct_keys: &[&str] = if side == "sender" {
        &[
            "sender_nick",
            "senderNick",
            "sender_nickname",
            "senderName",
            "from_nick",
            "fromNick",
        ]
    } else {
        &[
            "receiver_nick",
            "receiverNick",
            "receiver_nickname",
            "receiverName",
            "to_nick",
            "toNick",
        ]
    };
    for scope in scopes {
        for key in direct_keys {
            if let Some(value) = find_field(scope, key, 0).and_then(value_text) {
                if !value.is_empty() {
                    return Some(value);
                }
            }
        }
    }
    let side_keys: &[&str] = if side == "sender" {
        &["sender", "fromUser", "from"]
    } else {
        &["receiver", "toUser", "to"]
    };
    for scope in scopes {
        for key in side_keys {
            let Some(field) = find_field(scope, key, 0) else {
                continue;
            };
            if let Some(text) = field.as_str() {
                if !text.trim().is_empty() {
                    return Some(text.trim().to_string());
                }
            }
            for nick_key in [
                "nick",
                "nickName",
                "nickname",
                "displayName",
                "name",
                "targetNick",
                "target_nick",
                "userNick",
            ] {
                if let Some(text) = field
                    .get(&Value::Str(nick_key.to_string()))
                    .and_then(Value::as_str)
                {
                    if !text.trim().is_empty() {
                        return Some(text.trim().to_string());
                    }
                }
            }
        }
    }
    None
}

fn display_nick(scopes: &[&Value], side: &str) -> Option<String> {
    let keys: &[&str] = if side == "sender" {
        &[
            "sender_display_name",
            "senderDisplayName",
            "sender_remark",
            "senderRemark",
            "sender_remark_name",
            "senderRemarkName",
            "sender_alias",
            "senderAlias",
            "sender_contact_name",
            "senderContactName",
            "from_display_name",
            "fromDisplayName",
            "from_remark",
            "fromRemark",
            "buyerRemark",
            "buyer_remark",
            "buyer_remark_name",
            "buyerRemarkName",
            "buyer_display_name",
            "buyerDisplayName",
            "remark",
            "remarkName",
            "remark_name",
            "contactName",
            "contact_name",
            "displayName",
            "display_name",
            "alias",
            "memo",
            "note",
            "nickName",
            "nickname",
        ]
    } else {
        &[
            "receiver_display_name",
            "receiverDisplayName",
            "receiver_remark",
            "receiverRemark",
            "receiver_remark_name",
            "receiverRemarkName",
            "receiver_alias",
            "receiverAlias",
            "receiver_contact_name",
            "receiverContactName",
            "to_display_name",
            "toDisplayName",
            "to_remark",
            "toRemark",
            "buyerRemark",
            "buyer_remark",
            "buyer_remark_name",
            "buyerRemarkName",
            "buyer_display_name",
            "buyerDisplayName",
            "remark",
            "remarkName",
            "remark_name",
            "contactName",
            "contact_name",
            "displayName",
            "display_name",
            "alias",
            "memo",
            "note",
            "nickName",
            "nickname",
        ]
    };
    for scope in scopes {
        for key in keys {
            if let Some(value) = find_field(scope, key, 0).and_then(value_text) {
                if let Some(cleaned) = clean_ali_id(Some(&value)) {
                    if !cleaned.is_empty()
                        && !cleaned.chars().all(|character| character.is_ascii_digit())
                    {
                        return Some(cleaned);
                    }
                }
            }
        }
    }
    None
}

fn target_id_from_scopes(scopes: &[&Value], keys: &[&str]) -> Option<String> {
    for scope in scopes {
        if let Some(id) = target_id(scope, keys) {
            return Some(id);
        }
        for key in keys {
            if let Some(field) = find_field(scope, key, 0) {
                if let Some(id) = parse_target_value(field) {
                    return Some(id);
                }
            }
        }
    }
    None
}

fn parse_target_value(field: &Value) -> Option<String> {
    if let Some(text) = field.as_str() {
        if !text.trim().is_empty() {
            return Some(text.trim().to_string());
        }
    }
    if let Some(number) = field.as_i64() {
        if number > 0 {
            return Some(number.to_string());
        }
    }
    for id_key in ["targetId", "target_id", "userId", "user_id", "id"] {
        if let Some(id) = field.get(&Value::Str(id_key.to_string())) {
            if let Some(text) = id.as_str() {
                if !text.trim().is_empty() {
                    return Some(text.trim().to_string());
                }
            } else if let Some(number) = id.as_i64() {
                if number > 0 {
                    return Some(number.to_string());
                }
            }
        }
    }
    None
}

fn conversation_parties(conversation_id: &str) -> (Option<String>, Option<String>) {
    let main = conversation_id
        .split(['#', '@'])
        .next()
        .unwrap_or(conversation_id);
    let Some((buyer, rest)) = main.split_once(".1-") else {
        return (None, None);
    };
    let buyer = buyer.trim();
    let seller = rest.split('.').next().unwrap_or(rest).trim();
    let is_numeric = |value: &str| {
        !value.is_empty() && value.chars().all(|character| character.is_ascii_digit())
    };
    (
        is_numeric(buyer).then(|| buyer.to_string()),
        is_numeric(seller).then(|| seller.to_string()),
    )
}

/// Remove nickname decoration and return the bare Ali account when possible.
pub fn clean_ali_id(nick: Option<&str>) -> Option<String> {
    let mut value = nick?.trim().to_string();
    if value.is_empty() {
        return None;
    }
    if let Some(colon) = value.find(':') {
        value.truncate(colon);
    }
    if value
        .as_bytes()
        .get(.."cntaobao".len())
        .is_some_and(|prefix| prefix.eq_ignore_ascii_case(b"cntaobao"))
    {
        value.drain(0.."cntaobao".len());
    }
    let trimmed = value.trim().to_string();
    if trimmed.is_empty()
        || trimmed.len() > 128
        || trimmed
            .chars()
            .any(|character| character.is_control() || character == '\u{FFFD}')
    {
        None
    } else {
        Some(trimmed)
    }
}

/// Prefer explicit SDK target IDs over display nicknames.
pub fn target_id(value: &Value, keys: &[&str]) -> Option<String> {
    for key in keys {
        let Some(field) = value.get(&Value::Str((*key).to_string())) else {
            continue;
        };
        if let Some(text) = field.as_str() {
            if !text.trim().is_empty() {
                return Some(text.trim().to_string());
            }
        }
        for id_key in ["targetId", "target_id", "userId", "user_id", "id"] {
            if let Some(id) = field.get(&Value::Str(id_key.to_string())) {
                if let Some(text) = id.as_str() {
                    if !text.trim().is_empty() {
                        return Some(text.trim().to_string());
                    }
                } else if let Some(number) = id.as_i64() {
                    if number > 0 {
                        return Some(number.to_string());
                    }
                }
            }
        }
        if let Some(number) = field.as_i64() {
            if number > 0 {
                return Some(number.to_string());
            }
        }
    }
    None
}

fn string_field(map: &Value, key: &str) -> Option<String> {
    map.get(&Value::Str(key.to_string()))
        .and_then(Value::as_str)
        .map(str::to_string)
}

fn first_non_empty<const N: usize>(values: [Option<String>; N]) -> Option<String> {
    values
        .into_iter()
        .flatten()
        .find(|value| !value.trim().is_empty())
        .map(|value| value.trim().to_string())
}

pub(crate) fn learn_operator_seller_from_conversation(
    config: &mut CollectorConfig,
    conversation_id: Option<&str>,
) {
    if let Some(seller) = conversation_id.and_then(crate::config::seller_id_from_conversation_id) {
        config.learn_operator_seller_id(&seller);
    }
}

pub(crate) fn is_operator_identity(value: &str, config: &CollectorConfig) -> bool {
    if value.trim().is_empty() {
        return false;
    }
    let candidate = value.trim();
    if !config.operator_account.is_empty()
        && candidate.eq_ignore_ascii_case(&config.operator_account)
    {
        return true;
    }
    if config
        .operator_aliases
        .iter()
        .any(|alias| candidate.eq_ignore_ascii_case(alias))
    {
        return true;
    }
    if config.is_known_seller_id(candidate) {
        return true;
    }
    if !config.operator_user_id.is_empty() {
        if candidate == config.operator_user_id {
            return true;
        }
        if candidate == format!("3{}", config.operator_user_id) {
            return true;
        }
    }
    false
}

/// Learn the operator's base nickname from a Qianniu staff nickname such as
/// `cntaobao谢罗123456789:七月`. The suffix after the colon identifies a
/// sub-account and is a reliable signal that the other side is the operator.
pub(crate) fn learn_operator_alias_from_nick(config: &mut CollectorConfig, raw_nick: Option<&str>) {
    let Some(raw_nick) = raw_nick else {
        return;
    };
    let trimmed = raw_nick.trim();
    let Some(colon) = trimmed.find([':', '：']) else {
        return;
    };
    let base = trimmed[..colon].trim();
    let base = base.strip_prefix("cntaobao").unwrap_or(base).trim();
    if base.len() < 2
        || base.len() > 64
        || base.chars().any(char::is_whitespace)
        || base.eq_ignore_ascii_case(&config.operator_account)
        || config
            .operator_aliases
            .iter()
            .any(|alias| alias.eq_ignore_ascii_case(base))
    {
        return;
    }
    config.operator_aliases.push(base.to_string());
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::CollectorConfig;

    fn config() -> CollectorConfig {
        let mut config = CollectorConfig::from_env();
        config.server_url = "http://127.0.0.1:8765".into();
        config.collector_token = String::new();
        config.collector_id = "collector-1".into();
        config.producer_instance = "vm-1".into();
        config.platform = "taobao".into();
        config.shop_id = "shop-1".into();
        config.operator_account = "tb940472610424".into();
        config.operator_user_id = "2223362706600".into();
        config.process_names = vec!["AliWorkbench".into()];
        config.fast_interval_ms = 1000;
        config.full_scan_interval_ms = 15000;
        config.max_chunk_bytes = 1024 * 1024;
        config.max_events_per_scan = 200;
        config.outbox_directory = "outbox".into();
        config
    }

    fn string(value: &str) -> Value {
        Value::Str(value.to_string())
    }

    fn map(entries: Vec<(Value, Value)>) -> Value {
        Value::Map(entries)
    }

    fn metadata() -> Value {
        map(vec![
            (string("sender_nick"), string("tb940472610424:达芬奇")),
            (string("receiver_nick"), string("tb764728668")),
            (
                string("sender"),
                map(vec![(string("targetId"), string("2223362706600"))]),
            ),
            (
                string("receiver"),
                map(vec![(string("targetId"), string("2218407736478"))]),
            ),
        ])
    }

    fn payload_with_content(content: Value) -> Vec<u8> {
        let body = map(vec![
            (
                Value::Int(2),
                string("2223047093745.1-2218407736478.1#11001@cntaobao"),
            ),
            (Value::Int(3), string("1794704327469001")),
            (Value::Int(5), Value::Int(1_794_704_327_469)),
            (Value::Int(6), map(vec![(Value::Int(2), content)])),
            (
                Value::Int(10),
                map(vec![(string("pushMsgType"), string("bc_chat"))]),
            ),
        ]);
        let mut bytes = Vec::new();
        encode_value(&mut bytes, &Value::Map(vec![(Value::Int(1), body)]));
        bytes
    }

    fn payload() -> Vec<u8> {
        payload_with_content(map(vec![
            (Value::Int(1), string("您好，稍等，我帮您查一下订单。")),
            (Value::Int(2), metadata()),
        ]))
    }

    fn encode_value(output: &mut Vec<u8>, value: &Value) {
        match value {
            Value::Nil => output.push(0xc0),
            Value::Bool(value) => output.push(if *value { 0xc3 } else { 0xc2 }),
            Value::Int(value) => match value {
                0..=127 => output.push(*value as u8),
                _ => {
                    output.push(0xd3);
                    output.extend_from_slice(&value.to_be_bytes());
                }
            },
            Value::Float(value) => {
                output.push(0xcb);
                output.extend_from_slice(&value.to_be_bytes());
            }
            Value::Str(value) => {
                let bytes = value.as_bytes();
                if bytes.len() <= 31 {
                    output.push(0xa0 | bytes.len() as u8);
                } else {
                    output.push(0xda);
                    output.extend_from_slice(&(bytes.len() as u16).to_be_bytes());
                }
                output.extend_from_slice(bytes);
            }
            Value::Bin(bytes) => {
                output.push(0xc6);
                output.extend_from_slice(&(bytes.len() as u32).to_be_bytes());
                output.extend_from_slice(bytes);
            }
            Value::Array(items) => {
                if items.len() <= 15 {
                    output.push(0x90 | items.len() as u8);
                } else {
                    output.push(0xdc);
                    output.extend_from_slice(&(items.len() as u16).to_be_bytes());
                }
                for item in items {
                    encode_value(output, item);
                }
            }
            Value::Map(entries) => {
                if entries.len() <= 15 {
                    output.push(0x80 | entries.len() as u8);
                } else {
                    output.push(0xde);
                    output.extend_from_slice(&(entries.len() as u16).to_be_bytes());
                }
                for (key, value) in entries {
                    encode_value(output, key);
                    encode_value(output, value);
                }
            }
        }
    }

    #[test]
    fn parses_outgoing_target_ids_and_roles() {
        let mut config = config();
        let buffer = payload();

        let event = parse_message_pack(&mut config, &buffer, 0, buffer.len(), 0x7f110000)
            .expect("event should parse");

        assert_eq!(event.event_id, "qn-1794704327469001");
        assert_eq!(event.payload.account_id.as_deref(), Some("tb940472610424"));
        assert_eq!(
            event.payload.message.as_ref().unwrap().text,
            "您好，稍等，我帮您查一下订单。"
        );
        assert!(event.is_operator_message());
        let source = event.payload.source.unwrap();
        assert_eq!(source["sender_target_id"], "2223362706600");
        assert_eq!(source["receiver_target_id"], "2218407736478");
        assert_eq!(source["direction"], "out");
    }

    #[test]
    fn parses_image_only_message_with_sanitized_attachment() {
        let mut config = config();
        let content = map(vec![
            (Value::Int(1), string("")),
            (Value::Int(2), metadata()),
            (
                Value::Int(3),
                map(vec![
                    (
                        string("picUrl"),
                        string("https://user:secret@img.example.invalid/chat/photo.jpg?sessionkey=secret&sign=x#frag"),
                    ),
                    (string("mimeType"), string("image/jpeg")),
                    (string("attachmentId"), string("platform-1")),
                ]),
            ),
        ]);
        let buffer = payload_with_content(content);

        let event = parse_message_pack(&mut config, &buffer, 0, buffer.len(), 0x7f110000)
            .expect("image event should parse");
        let message = event.payload.message.as_ref().expect("message");
        assert_eq!(message.message_type, "image");
        assert_eq!(message.text, "");
        let attachments = message.attachments.as_ref().expect("attachments");
        assert_eq!(attachments.len(), 1);
        assert_eq!(
            attachments[0]["uri"],
            "https://img.example.invalid/chat/photo.jpg"
        );
        assert_eq!(attachments[0]["content_type"], "image/jpeg");
        let attachment_id = attachments[0]["attachment_id"].as_str().unwrap_or_default();
        assert!(attachment_id.starts_with("att_"));
        assert_eq!(attachment_id.len(), 36);
    }

    #[test]
    fn rejects_image_only_message_with_unsafe_attachment_uri() {
        let mut config = config();
        let content = map(vec![
            (Value::Int(1), string("")),
            (Value::Int(2), metadata()),
            (
                Value::Int(3),
                map(vec![(
                    string("picUrl"),
                    string("data:image/png;base64,AAAA"),
                )]),
            ),
        ]);
        let buffer = payload_with_content(content);

        assert!(parse_message_pack(&mut config, &buffer, 0, buffer.len(), 0x7f110000).is_none());
    }

    #[test]
    fn clean_ali_id_handles_non_ascii_prefix_boundaries() {
        assert_eq!(
            clean_ali_id(Some("你好世界你好")).as_deref(),
            Some("你好世界你好")
        );
        assert_eq!(
            clean_ali_id(Some("cntaobaotb123")).as_deref(),
            Some("tb123")
        );
    }

    #[test]
    fn learns_staff_alias_and_marks_operator_reply_as_outgoing() {
        let mut config = config();
        config.operator_account = "ZhangYue".into();
        config.operator_aliases.clear();
        let metadata = map(vec![
            (string("sender_nick"), string("cntaobao谢罗123456789:七月")),
            (string("receiver_nick"), string("cntaobaoqq扯淡青春")),
        ]);
        let content = map(vec![
            (Value::Int(1), string("大部分市区县城里都是包送货安装的")),
            (Value::Int(2), metadata),
        ]);
        let buffer = payload_with_content(content);

        let event = parse_message_pack(&mut config, &buffer, 0, buffer.len(), 0x7f110000)
            .expect("operator event should parse");

        assert!(event.is_operator_message());
        assert_eq!(event.payload.buyer_id.as_deref(), Some("qq扯淡青春"));
        assert_eq!(event.payload.account_id.as_deref(), Some("ZhangYue"));
        let source = event.payload.source.unwrap();
        assert_eq!(source["direction"], "out");

        let metadata = map(vec![
            (string("sender_nick"), string("cntaobao谢罗123456789")),
            (
                string("receiver_nick"),
                string("cntaobao王恒tttttytttyyyhu"),
            ),
        ]);
        let content = map(vec![
            (Value::Int(1), string("箱框结构的床是有2个抽屉储物功能的")),
            (Value::Int(2), metadata),
        ]);
        let buffer = payload_with_content(content);
        let event = parse_message_pack(&mut config, &buffer, 0, buffer.len(), 0x7f110000)
            .expect("learned alias event should parse");
        assert!(event.is_operator_message());
    }

    #[test]
    fn marks_platform_ai_prompt_as_internal_notice() {
        let mut config = config();
        let text = "买家正在向您提出退换货、催派件、修改收件信息、核实物流状态等要求，若因您未经用户授权擅自将消费者个人信息复制到公开群组上导致数据泄露事件发生，您将因此承担数据泄露的法律责任，平台也有权追究您的责任！";
        let content = map(vec![
            (Value::Int(1), string(text)),
            (Value::Int(2), metadata()),
        ]);
        let buffer = payload_with_content(content);

        let event = parse_message_pack(&mut config, &buffer, 0, buffer.len(), 0x7f110000)
            .expect("notice event should parse");

        let message = event.payload.message.as_ref().expect("message");
        assert_eq!(message.message_type, "internal");
        assert_eq!(message.text, text);
    }

    #[test]
    fn cleans_ali_nickname() {
        assert_eq!(
            clean_ali_id(Some("tb940472610424:达芬奇")),
            Some("tb940472610424".to_string())
        );
        assert_eq!(
            clean_ali_id(Some("cntaobaotb940472610424")),
            Some("tb940472610424".to_string())
        );
    }
    #[test]
    fn parses_alternative_outbound_content_layout_and_push_type() {
        let mut config = config();
        config.operator_account = "ZhangYue".into();
        config.operator_aliases.clear();
        let metadata = map(vec![
            (string("sender_nick"), string("cntaobao谢罗123456789:七月")),
            (
                string("receiver_nick"),
                string("cntaobao王恒tttttytttyyyhu"),
            ),
        ]);
        let content_root = map(vec![
            (Value::Int(1), string("手动回复：可以的")),
            (Value::Int(2), metadata),
        ]);
        let body = map(vec![
            (
                Value::Int(2),
                string("2137041532.1-3074455331.1#11001@cntaobao"),
            ),
            (Value::Int(3), string("1794704327470001.PNM")),
            (Value::Int(5), Value::Float(1_794_704_327_470.0)),
            (Value::Int(6), content_root),
            (
                Value::Int(10),
                map(vec![(string("pushMsgType"), string("bc_chat_send"))]),
            ),
        ]);
        let mut buffer = Vec::new();
        encode_value(
            &mut buffer,
            &Value::Map(vec![
                (Value::Int(1), body),
                (Value::Int(2), string("extra")),
            ]),
        );

        let event = parse_message_pack(&mut config, &buffer, 0, buffer.len(), 0x7f110000)
            .expect("alternative outbound layout should parse");

        assert!(event.is_operator_message());
        assert_eq!(
            event.payload.buyer_id.as_deref(),
            Some("王恒tttttytttyyyhu")
        );
        assert_eq!(
            event.payload.message.as_ref().unwrap().text,
            "手动回复：可以的"
        );
    }

    #[test]
    fn infers_outbound_direction_from_targets_without_nicks() {
        let mut config = config();
        let metadata = map(vec![
            (
                string("sender"),
                map(vec![(string("targetId"), string("2223362706600"))]),
            ),
            (
                string("receiver"),
                map(vec![(string("targetId"), string("2218407736478"))]),
            ),
        ]);
        let content = map(vec![
            (Value::Int(1), string("已为您备注")),
            (Value::Int(2), metadata),
        ]);
        let buffer = payload_with_content(content);

        let event = parse_message_pack(&mut config, &buffer, 0, buffer.len(), 0x7f110000)
            .expect("target-only outbound event should parse");

        assert!(event.is_operator_message());
        assert_eq!(event.payload.buyer_id.as_deref(), Some("2218407736478"));
    }

    #[test]
    fn falls_back_to_conversation_parties_when_identity_metadata_missing() {
        let mut config = config();
        let content = map(vec![
            (Value::Int(1), string("买家侧消息")),
            (Value::Int(2), map(vec![])),
        ]);
        let buffer = payload_with_content(content);

        let event = parse_message_pack(&mut config, &buffer, 0, buffer.len(), 0x7f110000)
            .expect("conversation fallback event should parse");

        assert!(!event.is_operator_message());
        assert_eq!(event.payload.buyer_id.as_deref(), Some("2223047093745"));
    }

    #[test]
    fn uses_send_hint_when_sender_metadata_is_missing() {
        let mut config = config();
        config.operator_account = "ZhangYue".into();
        config.operator_aliases.clear();
        let metadata = map(vec![(
            string("receiver_nick"),
            string("cntaobao谢罗123456789:七月"),
        )]);
        let content_root = map(vec![
            (Value::Int(1), string("是的 亲亲")),
            (Value::Int(2), metadata),
        ]);
        let body = map(vec![
            (
                Value::Int(2),
                string("57633953.1-3074455331.1#11001@cntaobao"),
            ),
            (Value::Int(3), string("4480343728027.PNM")),
            (Value::Int(5), Value::Int(1_794_704_327_469)),
            (Value::Int(6), content_root),
            (
                Value::Int(10),
                map(vec![(string("pushMsgType"), string("bc_chat_send"))]),
            ),
        ]);
        let mut buffer = Vec::new();
        encode_value(&mut buffer, &Value::Map(vec![(Value::Int(1), body)]));

        let event = parse_message_pack(&mut config, &buffer, 0, buffer.len(), 0x7f110000)
            .expect("send hint event should parse");

        assert!(event.is_operator_message());
        assert_eq!(event.payload.buyer_id.as_deref(), Some("57633953"));
        assert_eq!(event.payload.account_id.as_deref(), Some("ZhangYue"));
        assert_eq!(event.payload.message.as_ref().unwrap().text, "是的 亲亲");
    }

    #[test]
    fn scan_buffer_finds_variant_envelope_via_pnm_anchor() {
        let mut config = config();
        config.operator_account = "ZhangYue".into();
        config.operator_aliases.clear();
        config.signature_text = String::new();
        let metadata = map(vec![
            (string("sender_nick"), string("cntaobao谢罗123456789:七月")),
            (
                string("receiver_nick"),
                string("cntaobao王恒tttttytttyyyhu"),
            ),
        ]);
        let content_root = map(vec![
            (Value::Int(1), string("通过锚点发现的手动回复")),
            (Value::Int(2), metadata),
        ]);
        let body = map(vec![
            (
                Value::Int(2),
                string("2137041532.1-3074455331.1#11001@cntaobao"),
            ),
            (Value::Int(3), string("1794704327470002.PNM")),
            (Value::Int(5), Value::Int(1_794_704_327_471)),
            (Value::Int(6), content_root),
            (
                Value::Int(10),
                map(vec![(string("pushMsgType"), string("bc_chat_send"))]),
            ),
        ]);
        let mut buffer = Vec::new();
        encode_value(
            &mut buffer,
            &Value::Map(vec![
                (Value::Int(1), body),
                (Value::Int(2), string("extra")),
            ]),
        );
        let seen = crate::normalize::dedup::SeenCache::new(100);
        let mut events = Vec::new();
        crate::memory::patterns::scan_buffer(&mut config, &seen, &buffer, 0x1000, &mut events);

        assert_eq!(events.len(), 1);
        assert!(events[0].is_operator_message());
        assert_eq!(
            events[0].payload.message.as_ref().unwrap().text,
            "通过锚点发现的手动回复"
        );
    }

    #[test]
    fn marks_platform_service_conversation_as_platform_actor() {
        let mut config = config();
        config.operator_account = "ZhangYue".into();
        config.operator_aliases.clear();
        let metadata = map(vec![
            (string("sender_nick"), string("cntaobao徐栖鹤")),
            (
                string("receiver_nick"),
                string("cntaobao盛成家居生活馆:七月"),
            ),
        ]);
        let content = map(vec![
            (
                Value::Int(1),
                string("亲爱的商家您好，这边是淘宝平台官方客服, 有笔编号为5127923844261027548, 买家昵称为zhanquan1975的订单需要找您沟通一下～"),
            ),
            (Value::Int(2), metadata),
        ]);
        let body = map(vec![
            (
                Value::Int(2),
                string("2221905107656.1-2216377197480.2#11005@cntaobao"),
            ),
            (Value::Int(3), string("4470292339183.PNM")),
            (Value::Int(5), Value::Int(1_794_704_327_469)),
            (Value::Int(6), content),
        ]);
        let mut buffer = Vec::new();
        encode_value(&mut buffer, &Value::Map(vec![(Value::Int(1), body)]));

        let event = parse_message_pack(&mut config, &buffer, 0, buffer.len(), 0x7f110000)
            .expect("platform service event should parse");

        let actor = event.payload.actor.as_ref().expect("actor");
        assert_eq!(actor.actor_type, "platform");
        assert_eq!(actor.id, "徐栖鹤");
        assert!(!event.is_operator_message());
        let source = event.payload.source.expect("source");
        assert_eq!(source["platform_service"], true);
        assert_eq!(source["platform_marker"], "conversation_domain:11005");

        let seller_metadata = map(vec![
            (string("sender_nick"), string("cntaobao盛成家居生活馆:七月")),
            (string("receiver_nick"), string("cntaobao徐栖鹤")),
        ]);
        let seller_content = map(vec![
            (Value::Int(1), string("收到，这边马上核实")),
            (Value::Int(2), seller_metadata),
        ]);
        let seller_body = map(vec![
            (
                Value::Int(2),
                string("2221905107656.1-2216377197480.2#11005@cntaobao"),
            ),
            (Value::Int(3), string("4470292339184.PNM")),
            (Value::Int(5), Value::Int(1_794_704_327_500)),
            (Value::Int(6), seller_content),
        ]);
        let mut seller_buffer = Vec::new();
        encode_value(
            &mut seller_buffer,
            &Value::Map(vec![(Value::Int(1), seller_body)]),
        );
        let seller_event = parse_message_pack(
            &mut config,
            &seller_buffer,
            0,
            seller_buffer.len(),
            0x7f110010,
        )
        .expect("seller reply should parse");
        assert!(seller_event.is_operator_message());
    }
}
