//! Convert Qianniu MessagePack observations into canonical platform events.

use csagent_proto::{
    is_platform_notice, normalize_message_text, Actor, MessageContent, PlatformEvent,
    PlatformEventPayload,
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
    let body = top.get(&Value::Int(1))?;
    let conversation_id = body.get(&Value::Int(2))?.as_str()?.to_string();
    let message_id = body.get(&Value::Int(3))?.as_str()?.to_string();
    if message_id.is_empty() {
        return None;
    }
    let timestamp = body.get(&Value::Int(5))?.as_i64()?;
    if timestamp <= 1_000_000_000_000 {
        return None;
    }

    let content_root = body.get(&Value::Int(6))?;
    let content_map = content_root.get(&Value::Int(2)).unwrap_or(content_root);
    let text = normalize_message_text(
        content_map
            .get(&Value::Int(1))
            .and_then(Value::as_str)
            .unwrap_or(""),
    );
    let attachments = attachments_from_msgpack(content_root, &message_id);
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
    let metadata = content_map
        .get(&Value::Int(2))
        .cloned()
        .unwrap_or(Value::Nil);
    let push_metadata = body.get(&Value::Int(10)).cloned().unwrap_or(Value::Nil);

    let push_type = string_field(&push_metadata, "pushMsgType");
    if let Some(push_type) = push_type.as_deref() {
        if !push_type.is_empty() && push_type != "bc_chat" {
            return None;
        }
    }

    let sender_nick = string_field(&metadata, "sender_nick")
        .or_else(|| string_field(&push_metadata, "sender_nick"));
    let receiver_nick = string_field(&metadata, "receiver_nick")
        .or_else(|| string_field(&push_metadata, "receiver_nick"));
    learn_operator_alias_from_nick(config, sender_nick.as_deref());
    learn_operator_alias_from_nick(config, receiver_nick.as_deref());
    let sender_target = first_non_empty([
        target_id(&metadata, &["sender", "fromUser", "from"]),
        target_id(&push_metadata, &["sender", "fromUser", "from"]),
    ]);
    let receiver_target = first_non_empty([
        target_id(&metadata, &["receiver", "toUser", "to"]),
        target_id(&push_metadata, &["receiver", "toUser", "to"]),
    ]);
    let sender = first_non_empty([clean_ali_id(sender_nick.as_deref()), sender_target.clone()])?;
    let receiver = first_non_empty([
        clean_ali_id(receiver_nick.as_deref()),
        receiver_target.clone(),
    ])?;

    let sender_is_operator = is_operator_identity(&sender, config)
        || sender_target
            .as_deref()
            .is_some_and(|value| is_operator_identity(value, config));
    let receiver_is_operator = is_operator_identity(&receiver, config)
        || receiver_target
            .as_deref()
            .is_some_and(|value| is_operator_identity(value, config));
    let outgoing = sender_is_operator && !receiver_is_operator;
    let buyer = if outgoing {
        receiver.clone()
    } else {
        sender.clone()
    };
    let operator_account = if config.operator_account.is_empty() {
        if receiver_is_operator {
            receiver.clone()
        } else {
            sender.clone()
        }
    } else {
        config.operator_account.clone()
    };

    let actor_id = sender_target.clone().unwrap_or(sender);
    let source = serde_json::json!({
        "detection_source": "memory_msgpack",
        "memory_address": format!("{address:016x}"),
        "sender_target_id": sender_target,
        "receiver_target_id": receiver_target,
        "sender_nick": sender_nick,
        "receiver_nick": receiver_nick,
        "buyer_id": buyer,
        "direction": if outgoing { "out" } else { "in" },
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
    if trimmed.is_empty() {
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
}
