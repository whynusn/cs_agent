//! JSON-like Qianniu record parser found directly in process memory.

use csagent_proto::{
    is_platform_notice, normalize_message_text, Actor, MessageContent, PlatformEvent,
    PlatformEventPayload,
};

use crate::config::CollectorConfig;
use crate::normalize::attachments::attachments_from_json_text;
use crate::normalize::msgpack_events::{is_operator_identity, learn_operator_alias_from_nick};

/// Parse a JSON-like chat record located around `offset`.
pub fn parse_json_like(
    config: &mut CollectorConfig,
    buffer: &[u8],
    offset: usize,
    end: usize,
    utf16: bool,
    address: u64,
    require_envelope: bool,
) -> Option<PlatformEvent> {
    let back = if utf16 { 8192 } else { 4096 };
    let forward = if utf16 { 16384 } else { 8192 };
    let mut start = offset.saturating_sub(back);
    let stop = end.min(offset.saturating_add(forward));
    if utf16 {
        let remainder = start % 2;
        start = start.saturating_sub(remainder);
    }
    let chunk = decode_chunk(buffer, start, stop, utf16);

    let mid = extract_string_field(&chunk, &["mid", "messageId", "msgId"])
        .or_else(|| extract_pnm_mid(&chunk))?;
    if mid.trim().is_empty() {
        return None;
    }
    let mut content =
        extract_content_text(&chunk, &["content", "text", "message", "msg"]).unwrap_or_default();
    let sid = extract_string_field(&chunk, &["sid", "sessionId"]);
    let cid = extract_string_field(&chunk, &["cid", "conversationId", "conversation_id"]);
    let buyer_field = extract_string_field(
        &chunk,
        &["buyerId", "buyer_id", "buyer", "unb", "fromUserId"],
    );
    let sender_identity = extract_identity_field(&chunk, &["sender", "fromUser", "from"]);
    let receiver_identity = extract_identity_field(&chunk, &["receiver", "toUser", "to"]);
    let sender_field = sender_identity
        .0
        .or_else(|| extract_string_field(&chunk, &["sender", "fromUser", "from"]));
    let receiver_field = receiver_identity
        .0
        .or_else(|| extract_string_field(&chunk, &["receiver", "toUser", "to"]));
    learn_operator_alias_from_nick(config, sender_field.as_deref());
    learn_operator_alias_from_nick(config, receiver_field.as_deref());
    let sender_target = first_non_empty([
        extract_string_field(
            &chunk,
            &[
                "senderTargetId",
                "sender_target_id",
                "senderId",
                "sender_id",
                "msg_sender_id",
                "selfTargetId",
            ],
        ),
        sender_identity.1,
    ]);
    let receiver_target = first_non_empty([
        extract_string_field(
            &chunk,
            &[
                "receiverTargetId",
                "receiver_target_id",
                "receiverId",
                "receiver_id",
                "msg_receiver_id",
            ],
        ),
        receiver_identity.1,
    ]);
    let message_type = extract_string_field(&chunk, &["msgType", "messageType", "type"])
        .unwrap_or_else(|| "text".to_string());
    let message_type_lower = message_type.to_ascii_lowercase();
    let image_like = message_type_lower.contains("image") || message_type_lower.contains("pic");
    let include_generic_attachment = image_like
        || message_type_lower.contains("file")
        || message_type_lower.contains("attach")
        || content.trim().is_empty();
    let attachments =
        attachments_from_json_text(&chunk, &mid, include_generic_attachment, image_like);
    let mut message_type = if attachments.is_empty() {
        message_type
    } else if content.trim().is_empty()
        && (message_type.is_empty() || message_type.eq_ignore_ascii_case("text"))
    {
        if attachments.iter().all(|item| {
            item.get("content_type")
                .and_then(serde_json::Value::as_str)
                .is_some_and(|value| value.starts_with("image/"))
        }) {
            "image".to_string()
        } else {
            "file".to_string()
        }
    } else {
        message_type
    };
    if content.trim().is_empty() && attachments.is_empty() {
        if message_type.is_empty() || message_type.eq_ignore_ascii_case("text") {
            content = extract_fallback_content(&chunk);
        }
        if content.trim().is_empty() {
            return None;
        }
    }
    if message_type.eq_ignore_ascii_case("read")
        || (message_type.eq_ignore_ascii_case("text") && is_platform_notice(&content))
    {
        message_type = "internal".to_string();
    }
    let time_value = extract_scalar_field(
        &chunk,
        &[
            "occurredAt",
            "occurred_at",
            "time",
            "timestamp",
            "createTime",
        ],
    );

    let has_envelope = sid.as_deref().is_some_and(|v| !v.trim().is_empty())
        || sender_field
            .as_deref()
            .is_some_and(|v| !v.trim().is_empty())
        || receiver_field
            .as_deref()
            .is_some_and(|v| !v.trim().is_empty())
        || !content.trim().is_empty();
    if !has_envelope {
        return None;
    }
    if require_envelope && sid.is_none() && sender_field.is_none() && receiver_field.is_none() {
        return None;
    }
    if content.trim().is_empty() && message_type.eq_ignore_ascii_case("version") {
        return None;
    }

    let timestamp_ms = time_value
        .as_deref()
        .and_then(parse_time_ms)
        .unwrap_or_else(now_millis);
    let sender = first_non_empty([
        sender_field
            .clone()
            .and_then(|v| crate::normalize::msgpack_events::clean_ali_id(Some(&v))),
        sender_target.clone(),
    ]);
    let receiver = first_non_empty([
        receiver_field
            .clone()
            .and_then(|v| crate::normalize::msgpack_events::clean_ali_id(Some(&v))),
        receiver_target.clone(),
    ]);
    let sender_is_operator = sender
        .as_deref()
        .is_some_and(|v| is_operator_identity(v, config))
        || sender_target
            .as_deref()
            .is_some_and(|v| is_operator_identity(v, config));
    let receiver_is_operator = receiver
        .as_deref()
        .is_some_and(|v| is_operator_identity(v, config))
        || receiver_target
            .as_deref()
            .is_some_and(|v| is_operator_identity(v, config));
    let outgoing = sender_is_operator && !receiver_is_operator;
    let buyer = buyer_field.clone().or_else(|| {
        if outgoing {
            receiver.clone()
        } else {
            sender.clone()
        }
    });
    let conversation = first_non_empty([sid, cid]).unwrap_or_else(|| {
        let seller_num = config.operator_user_id.trim();
        let buyer_num = buyer
            .as_deref()
            .and_then(|v| crate::normalize::msgpack_events::clean_ali_id(Some(v)));
        if let Some(buyer_num) =
            buyer_num.filter(|v| crate::normalize::fact_events::looks_like_numeric_id(v))
        {
            if crate::normalize::fact_events::looks_like_numeric_id(seller_num) {
                return format!("{buyer_num}.1-{seller_num}.1#11001@cntaobao");
            }
        }
        format!(
            "{}.{}#{}",
            config.shop_id,
            buyer.clone().unwrap_or_else(|| "unknown".to_string()),
            config.collector_id
        )
    });
    let operator_account = if !config.operator_account.is_empty() {
        config.operator_account.clone()
    } else if outgoing {
        // Outbound replies are sent BY the operator: prefer sender, never the buyer receiver.
        sender.clone().or_else(|| receiver.clone())?
    } else {
        receiver.clone().or_else(|| sender.clone())?
    };
    let actor_id = sender_target.clone().or(sender.clone())?;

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
            buyer_id: buyer.clone(),
            customer_profile: None,
            conversation_id: Some(conversation),
            actor: Some(Actor {
                actor_type: if outgoing { "agent" } else { "customer" }.to_string(),
                id: actor_id,
            }),
            message: Some(MessageContent {
                source_message_id: mid,
                message_type: if message_type.is_empty() {
                    "text".to_string()
                } else {
                    message_type
                },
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
                "buyer_id": buyer,
                "direction": if outgoing { "out" } else { "in" },
            })),
        },
    })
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

fn extract_scalar_field(text: &str, names: &[&str]) -> Option<String> {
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
            let value_text = trimmed[1..].trim_start();
            if value_text.starts_with('"') {
                if let Some(value) = quoted_string(value_text) {
                    return Some(value);
                }
                continue;
            }
            let token = value_text
                .chars()
                .take_while(|character| {
                    !character.is_whitespace() && !matches!(*character, ',' | '}' | ']')
                })
                .collect::<String>();
            if !token.is_empty() {
                return Some(token);
            }
        }
    }
    None
}

fn extract_fallback_content(text: &str) -> String {
    for names in [
        &["title", "summary", "description", "desc", "cnName"][..],
        &["buyerNick", "buyer_nick", "buyerId", "buyerUID"][..],
    ] {
        if let Some(value) = extract_string_field(text, names) {
            let normalized = normalize_message_text(&value);
            if !normalized.is_empty() {
                return normalized;
            }
        }
    }
    String::new()
}

fn extract_content_text(text: &str, names: &[&str]) -> Option<String> {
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
            let value_text = trimmed[1..].trim_start();
            if value_text.starts_with('"') {
                let Some(raw) = quoted_string(value_text) else {
                    continue;
                };
                let normalized = normalize_message_text(&raw);
                if !normalized.is_empty() {
                    return Some(normalized);
                }
                continue;
            }
            if value_text.starts_with('{') || value_text.starts_with('[') {
                if let Some(value) = parse_leading_json_value(value_text) {
                    if let Some(normalized) = json_value_to_message_text(&value) {
                        if !normalized.is_empty() {
                            return Some(normalized);
                        }
                    }
                }
            }
        }
    }
    None
}

fn parse_leading_json_value(text: &str) -> Option<serde_json::Value> {
    let mut stream = serde_json::Deserializer::from_str(text).into_iter::<serde_json::Value>();
    stream.next()?.ok()
}

fn json_value_to_message_text(value: &serde_json::Value) -> Option<String> {
    match value {
        serde_json::Value::String(text) => {
            let normalized = normalize_message_text(text);
            (!normalized.is_empty()).then_some(normalized)
        }
        serde_json::Value::Array(items) => {
            let parts = items
                .iter()
                .filter_map(json_value_to_message_text)
                .collect::<Vec<_>>();
            (!parts.is_empty()).then(|| parts.join("\n"))
        }
        serde_json::Value::Object(_) => {
            let serialized = serde_json::to_string(value).ok()?;
            let normalized = normalize_message_text(&serialized);
            (!normalized.is_empty()).then_some(normalized)
        }
        _ => None,
    }
}

fn extract_pnm_mid(text: &str) -> Option<String> {
    let mut search = 0usize;
    while let Some(relative) = text[search..].find(".PNM") {
        let position = search + relative;
        search = position + 4;
        let quote = text[..position].rfind('"')?;
        if position - quote > 160 {
            continue;
        }
        let after = position + 4;
        let end = text[after..].find('"')? + after;
        let raw = &text[quote + 1..end];
        if raw.contains('"') || raw.len() > 128 {
            continue;
        }
        let unescaped = serde_json::from_str::<String>(&format!("\"{raw}\""))
            .unwrap_or_else(|_| raw.to_string());
        if unescaped.ends_with(".PNM") {
            return Some(unescaped);
        }
    }
    None
}

fn extract_identity_field(text: &str, names: &[&str]) -> (Option<String>, Option<String>) {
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
            let value_text = trimmed[1..].trim_start();
            if value_text.starts_with('"') {
                if let Some(value) = quoted_string(value_text) {
                    if !value.trim().is_empty() {
                        return (Some(value), None);
                    }
                }
                continue;
            }
            if value_text.starts_with('{') {
                let Some(value) = parse_leading_json_value(value_text) else {
                    continue;
                };
                let nick = json_field_string(
                    &value,
                    &[
                        "nick",
                        "nickName",
                        "nickname",
                        "displayName",
                        "name",
                        "targetNick",
                        "target_nick",
                        "userNick",
                    ],
                );
                let target = json_field_string(
                    &value,
                    &["targetId", "target_id", "userId", "user_id", "id"],
                );
                if nick.is_some() || target.is_some() {
                    return (nick, target);
                }
            }
        }
    }
    (None, None)
}

fn json_field_string(value: &serde_json::Value, names: &[&str]) -> Option<String> {
    let object = value.as_object()?;
    for name in names {
        let Some(field) = object.get(*name) else {
            continue;
        };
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

fn parse_time_ms(value: &str) -> Option<u64> {
    let trimmed = value.trim().trim_matches('"');
    if let Ok(parsed) = trimmed.parse::<i64>() {
        return normalize_timestamp(parsed);
    }
    if let Ok(parsed) = trimmed.parse::<f64>() {
        return normalize_timestamp(parsed as i64);
    }
    None
}

fn normalize_timestamp(parsed: i64) -> Option<u64> {
    if parsed > 1_000_000_000_000 {
        Some(parsed as u64)
    } else if parsed > 1_000_000_000 {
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
}
