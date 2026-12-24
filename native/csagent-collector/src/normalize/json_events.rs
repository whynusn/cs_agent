//! JSON-like Qianniu record parser found directly in process memory.

use csagent_proto::{Actor, MessageContent, PlatformEvent, PlatformEventPayload};

use crate::config::CollectorConfig;
use crate::normalize::attachments::attachments_from_json_text;
use crate::normalize::msgpack_events::is_operator_identity;

/// Parse a JSON-like chat record located around `offset`.
pub fn parse_json_like(
    config: &CollectorConfig,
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

    let mid = extract_string_field(&chunk, &["mid", "messageId", "msgId"])?;
    if mid.trim().is_empty() {
        return None;
    }
    let content =
        extract_string_field(&chunk, &["content", "text", "message", "msg"]).unwrap_or_default();
    let sid = extract_string_field(&chunk, &["sid", "sessionId"]);
    let cid = extract_string_field(&chunk, &["cid", "conversationId", "conversation_id"]);
    let buyer_field = extract_string_field(
        &chunk,
        &["buyerId", "buyer_id", "buyer", "unb", "fromUserId"],
    );
    let sender_field = extract_string_field(&chunk, &["sender", "fromUser", "from"]);
    let receiver_field = extract_string_field(&chunk, &["receiver", "toUser", "to"]);
    let sender_target = extract_string_field(
        &chunk,
        &[
            "senderTargetId",
            "sender_target_id",
            "senderId",
            "sender_id",
            "msg_sender_id",
            "selfTargetId",
        ],
    );
    let receiver_target = extract_string_field(
        &chunk,
        &[
            "receiverTargetId",
            "receiver_target_id",
            "receiverId",
            "receiver_id",
            "msg_receiver_id",
        ],
    );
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
    let message_type = if attachments.is_empty() {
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
    let time_value = extract_string_field(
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
        let mut field_pos = text.find(&needle);
        while let Some(position) = field_pos {
            let after_field = position + needle.len();
            if let Some(colon) = text[after_field..].find(':') {
                let colon = after_field + colon;
                if colon - position <= needle.len() + 8 {
                    if let Some(value) = quoted_string(&text[colon + 1..]) {
                        return Some(value);
                    }
                }
            }
            field_pos = text[after_field..]
                .find(&needle)
                .map(|found| after_field + found);
        }
    }
    None
}

fn quoted_string(text: &str) -> Option<String> {
    let quote = text.find('"')?;
    let bytes = text.as_bytes();
    let mut end = quote + 1;
    while end < bytes.len() {
        if bytes[end] == b'\\' {
            end += 2;
            continue;
        }
        if bytes[end] == b'"' {
            return Some(text[quote + 1..end].to_string());
        }
        end += 1;
    }
    None
}

fn parse_time_ms(value: &str) -> Option<u64> {
    let parsed: i64 = value.trim().parse().ok()?;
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
            &config,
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
            &config,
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
            &config,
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
            &config,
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
}
