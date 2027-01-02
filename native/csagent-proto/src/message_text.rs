//! Normalize platform message text for storage and display.
//!
//! Qianniu occasionally stores trade cards as escaped JSON inside the message
//! text, and memory captures can leave control characters or URL fragments in
//! card fields.  The collector normalizes new messages and the server applies
//! the same function to already stored rows so old conversations stay
//! readable.

use serde_json::Value;

const MAX_CARD_LINE_CHARS: usize = 300;
const MAX_PLAIN_TEXT_CHARS: usize = 4000;

/// Detect Qianniu platform notices and internal AI prompts that are stored as
/// ordinary chat text but must not be shown as customer messages.
pub fn is_platform_notice(text: &str) -> bool {
    let trimmed = text.trim();
    if trimmed.is_empty() {
        return false;
    }
    const NOTICE_PREFIXES: [&str; 14] = [
        "买家已付款",
        "卖家已发货",
        "退款已完成",
        "退款成功",
        "订单关闭",
        "新退款申请",
        "子订单打款成功",
        "风险预警",
        "消费者维权",
        "新工单",
        "订单已发货",
        "等待买家付款",
        "系统通知",
        "平台通知",
    ];
    for prefix in NOTICE_PREFIXES {
        if let Some(rest) = trimmed.strip_prefix(prefix) {
            if rest.trim_start().starts_with([':', '：']) {
                return true;
            }
        }
    }
    if trimmed.contains("买家正在向您提出") && trimmed.contains("法律") {
        return true;
    }
    if trimmed.contains("未经用户授权") && trimmed.contains("数据泄露") {
        return true;
    }
    if trimmed.contains("请做好用户接待") && trimmed.contains("及时解决问题") {
        return true;
    }
    if trimmed.contains("买家多次进线咨询") && trimmed.contains("及时解决问题") {
        return true;
    }
    if trimmed.starts_with("由 ") && trimmed.contains("转交给") {
        return true;
    }
    if trimmed.contains("预计赔付金额") && trimmed.contains("违规") {
        return true;
    }
    if trimmed.contains("请尽快回复") && trimmed.contains("避免超时") {
        return true;
    }
    if trimmed.starts_with("当前用户来自") {
        return true;
    }
    if trimmed.contains("包裹派送异常") && trimmed.contains("服务") {
        return true;
    }
    if trimmed.contains("在聊天过程中")
        && trimmed.contains("好评返现")
        && trimmed.contains("平台将依照相关规则")
    {
        return true;
    }
    if trimmed.contains("系统检测买家提及少件/错发") && trimmed.contains("平台将按规处理")
    {
        return true;
    }
    false
}

/// Taobao/Qianniu routes platform after-sales staff conversations through a
/// dedicated conversation domain instead of the normal buyer domain `11001`.
pub fn is_platform_service_conversation(conversation_id: &str) -> bool {
    let Some((_, domain)) = conversation_id.rsplit_once('#') else {
        return false;
    };
    let code = domain.split('@').next().unwrap_or(domain).trim();
    code == "11005"
}

/// Fallback signatures for Taobao platform customer-service messages that
/// appear outside the dedicated platform-service conversation domain.
pub fn is_platform_service_text(text: &str) -> bool {
    let trimmed = text.trim();
    if trimmed.is_empty() {
        return false;
    }
    if trimmed.contains("亲爱的商家您好") && trimmed.contains("淘宝平台官方客服") {
        return true;
    }
    if trimmed.contains("官方客服与您协商") && trimmed.contains("请立即跟进") {
        return true;
    }
    if trimmed.starts_with("尊敬的卖家您好")
        && trimmed.contains("订单编号")
        && trimmed.contains("淘宝通知您")
    {
        return true;
    }
    if trimmed.contains("买家购买了您店铺的")
        && (trimmed.contains("这边想和您沟通") || trimmed.contains("想和您确认"))
    {
        return true;
    }
    if trimmed.contains("您看下是否认可这个方案") && trimmed.contains("我帮您和消费者协商")
    {
        return true;
    }
    if trimmed.contains("平台将按退货退款") && trimmed.contains("与买家协商") {
        return true;
    }
    if trimmed.contains("现在超时未举证") && trimmed.contains("售后方案") {
        return true;
    }
    false
}

/// Convert raw message text into a human-readable form.
pub fn normalize_message_text(raw: &str) -> String {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return String::new();
    }

    if let Some(decoded) = decode_escaped_json_string(trimmed) {
        let decoded = decoded.trim();
        if !decoded.is_empty() {
            return normalize_decoded_text(decoded);
        }
    }

    if trimmed.starts_with('"') && trimmed.ends_with('"') {
        if let Ok(Value::String(inner)) = serde_json::from_str::<Value>(trimmed) {
            let inner = inner.trim();
            if !inner.is_empty() {
                return normalize_decoded_text(inner);
            }
        }
    }

    normalize_decoded_text(trimmed)
}

fn normalize_decoded_text(text: &str) -> String {
    let trimmed = text.trim();
    if trimmed.is_empty() {
        return String::new();
    }
    if trimmed.starts_with('{') {
        if let Ok(Value::Object(map)) = serde_json::from_str::<Value>(trimmed) {
            if let Some(formatted) = format_json_card(&map) {
                return formatted;
            }
            if let Some(value) = map.get("text").and_then(Value::as_str) {
                let normalized = normalize_message_text(value);
                if !normalized.is_empty() {
                    return normalized;
                }
            }
            if let Some(value) = map.get("content").and_then(Value::as_str) {
                let normalized = normalize_message_text(value);
                if !normalized.is_empty() {
                    return normalized;
                }
            }
            if let Some(value) = map.get("title").and_then(Value::as_str) {
                let normalized = clean_plain_text(value);
                if !normalized.is_empty() {
                    return normalized;
                }
            }
            if let Some(summary) = format_generic_json_summary(&map) {
                return summary;
            }
        }
        if let Some(formatted) = format_card_fragment(trimmed) {
            return formatted;
        }
    }
    clean_plain_text(trimmed)
}

fn decode_escaped_json_string(raw: &str) -> Option<String> {
    if !raw.contains("\\\"") && !raw.contains("\\u") && !raw.contains("\\n") {
        return None;
    }
    let sanitized = raw
        .chars()
        .filter(|character| !character.is_control())
        .collect::<String>();
    let wrapped = format!("\"{sanitized}\"");
    serde_json::from_str::<String>(&wrapped).ok()
}

fn format_json_card(map: &serde_json::Map<String, Value>) -> Option<String> {
    let is_card = map.contains_key("cnName")
        || map.get("content").is_some_and(Value::is_array)
        || map.contains_key("topic")
        || map.contains_key("status")
        || map.contains_key("extdata");
    if !is_card {
        return None;
    }

    let heading = map
        .get("cnName")
        .and_then(Value::as_str)
        .map(clean_card_line)
        .filter(|value| !value.is_empty());
    let mut lines = Vec::new();
    if let Some(heading) = heading.as_deref() {
        lines.push(format!("[{heading}]"));
    }

    match map.get("content") {
        Some(Value::Array(items)) => {
            for item in items {
                if let Some(line) = readable_card_value(item) {
                    push_unique_line(&mut lines, line);
                }
            }
        }
        Some(Value::String(value)) => {
            let line = clean_card_line(value);
            push_unique_line(&mut lines, line);
        }
        _ => {}
    }

    if let Some(title) = map.get("title").and_then(Value::as_str) {
        let title = clean_card_line(title);
        if !title.is_empty() && !lines.iter().any(|line| line.contains(&title)) {
            push_unique_line(&mut lines, format!("商品: {title}"));
        }
    }

    if lines.is_empty() {
        return None;
    }
    Some(lines.join("\n"))
}

fn format_generic_json_summary(map: &serde_json::Map<String, Value>) -> Option<String> {
    const FIELDS: [(&str, &str); 12] = [
        ("cnName", ""),
        ("title", "商品"),
        ("buyerNick", "买家"),
        ("buyerId", "买家ID"),
        ("buyerUID", "买家UID"),
        ("orderId", "订单"),
        ("tid", "订单"),
        ("status", "状态"),
        ("amount", "金额"),
        ("payment", "金额"),
        ("summary", "摘要"),
        ("description", "说明"),
    ];
    let mut lines = Vec::new();
    for (key, label) in FIELDS {
        let Some(value) = map.get(key) else {
            continue;
        };
        let Some(text) = readable_card_value(value) else {
            continue;
        };
        if label.is_empty() {
            push_unique_line(&mut lines, format!("[{text}]"));
        } else {
            push_unique_line(&mut lines, format!("{label}: {text}"));
        }
    }
    if lines.is_empty() {
        return None;
    }
    Some(lines.join("\n"))
}

fn format_card_fragment(text: &str) -> Option<String> {
    let heading = extract_string_after_key(text, "cnName").map(|value| clean_card_line(&value));
    let content = extract_string_array_after_key(text, "content");
    let title = extract_string_after_key(text, "title").map(|value| clean_card_line(&value));
    if heading.as_deref().is_none_or(str::is_empty)
        && content.is_empty()
        && title.as_deref().is_none_or(str::is_empty)
    {
        return None;
    }

    let mut lines = Vec::new();
    if let Some(heading) = heading.as_deref().filter(|value| !value.is_empty()) {
        lines.push(format!("[{heading}]"));
    }
    for value in content {
        let line = clean_card_line(&value);
        push_unique_line(&mut lines, line);
    }
    if let Some(title) = title.as_deref().filter(|value| !value.is_empty()) {
        if !lines.iter().any(|line| line.contains(title)) {
            push_unique_line(&mut lines, format!("商品: {title}"));
        }
    }
    (!lines.is_empty()).then(|| lines.join("\n"))
}

fn readable_card_value(value: &Value) -> Option<String> {
    match value {
        Value::String(text) => {
            let line = clean_card_line(text);
            (!line.is_empty()).then_some(line)
        }
        Value::Array(items) => {
            let parts = items
                .iter()
                .filter_map(readable_card_value)
                .collect::<Vec<_>>();
            (!parts.is_empty()).then(|| parts.join(" "))
        }
        Value::Object(map) => {
            for key in ["text", "content", "title", "cnName", "name"] {
                if let Some(text) = map.get(key).and_then(Value::as_str) {
                    let line = clean_card_line(text);
                    if !line.is_empty() {
                        return Some(line);
                    }
                }
            }
            None
        }
        Value::Number(number) => Some(number.to_string()),
        Value::Bool(value) => Some(value.to_string()),
        _ => None,
    }
}

fn push_unique_line(lines: &mut Vec<String>, line: String) {
    if line.is_empty() || lines.len() >= 8 {
        return;
    }
    if lines.iter().any(|existing| existing == &line) {
        return;
    }
    lines.push(line);
}

fn extract_string_after_key(text: &str, key: &str) -> Option<String> {
    let needle = format!("\"{key}\"");
    let position = text.find(&needle)?;
    let after = &text[position + needle.len()..];
    let colon = after.find(':')?;
    if colon > 8 {
        return None;
    }
    let rest = after[colon + 1..].trim_start();
    parse_json_string_at(rest).map(|(value, _)| value)
}

fn extract_string_array_after_key(text: &str, key: &str) -> Vec<String> {
    let needle = format!("\"{key}\"");
    let Some(position) = text.find(&needle) else {
        return Vec::new();
    };
    let after = &text[position + needle.len()..];
    let Some(colon) = after.find(':') else {
        return Vec::new();
    };
    if colon > 8 {
        return Vec::new();
    }
    let rest = after[colon + 1..].trim_start();
    if !rest.starts_with('[') {
        return Vec::new();
    }
    let mut items = Vec::new();
    let mut remaining = &rest[1..];
    while !remaining.is_empty() && items.len() < 12 {
        remaining = remaining
            .trim_start_matches(|character: char| character.is_whitespace() || character == ',');
        if remaining.starts_with(']') {
            break;
        }
        if remaining.starts_with('"') {
            let Some((value, consumed)) = parse_json_string_at(remaining) else {
                items.push(remaining[1..].to_string());
                break;
            };
            items.push(value);
            remaining = &remaining[consumed..];
            continue;
        }
        let Some(next) = remaining.find(',') else {
            break;
        };
        remaining = &remaining[next + 1..];
    }
    items
}

fn parse_json_string_at(text: &str) -> Option<(String, usize)> {
    if !text.starts_with('"') {
        return None;
    }
    let bytes = text.as_bytes();
    let mut end = 1;
    while end < bytes.len() {
        if bytes[end] == b'\\' {
            end += 2;
            continue;
        }
        if bytes[end] == b'"' {
            let literal = &text[..=end];
            let value = serde_json::from_str::<String>(literal).ok()?;
            return Some((value, end + 1));
        }
        end += 1;
    }
    None
}

fn clean_card_line(raw: &str) -> String {
    let mut line = raw.replace(['\r', '\n'], " ");
    if let Some(index) = line
        .char_indices()
        .find(|(_, character)| *character == '\u{FFFD}' || character.is_control())
        .map(|(index, _)| index)
    {
        line.truncate(index);
    }
    let lower = line.to_ascii_lowercase();
    for marker in ["wangx://", "http://", "https://"] {
        if let Some(index) = lower.find(marker) {
            line.truncate(index);
            break;
        }
    }
    let cleaned = line
        .chars()
        .filter(|character| {
            !character.is_control() && !matches!(*character, '\u{FFFD}' | '\u{200B}' | '\u{FEFF}')
        })
        .collect::<String>();
    let collapsed = cleaned.split_whitespace().collect::<Vec<_>>().join(" ");
    let trimmed = collapsed
        .trim()
        .trim_end_matches([';', '；', ',', '，', '-', '—', ' '])
        .trim();
    truncate_chars(trimmed, MAX_CARD_LINE_CHARS)
}

fn clean_plain_text(raw: &str) -> String {
    let mut output = String::with_capacity(raw.len());
    for character in raw.chars() {
        match character {
            '\r' => {}
            '\n' => output.push('\n'),
            '\t' => output.push(' '),
            value if value.is_control() => {}
            '\u{FFFD}' | '\u{200B}' | '\u{FEFF}' => {}
            value => output.push(value),
        }
    }
    while let Some(start) = output.find("wangx://") {
        let end = output[start..]
            .find(char::is_whitespace)
            .map(|offset| start + offset)
            .unwrap_or(output.len());
        output.replace_range(start..end, "");
    }
    while output.contains("\n\n\n") {
        output = output.replace("\n\n\n", "\n\n");
    }
    let trimmed = output.trim();
    truncate_chars(trimmed, MAX_PLAIN_TEXT_CHARS)
}

fn truncate_chars(value: &str, limit: usize) -> String {
    if value.chars().count() <= limit {
        return value.to_string();
    }
    let mut truncated = value.chars().take(limit).collect::<String>();
    truncated.push('…');
    truncated
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn keeps_normal_chat_text() {
        assert_eq!(
            normalize_message_text("您好，请问什么时候发货？"),
            "您好，请问什么时候发货？"
        );
        assert_eq!(normalize_message_text("第一行\n第二行"), "第一行\n第二行");
    }

    #[test]
    fn formats_escaped_trade_card_json() {
        let raw = r##"{\"bizId\":5127486771241002033,\"bottom\":\"查看详情\",\"buyerNick\":\"nd33363\",\"buyerUID\":\"806494840\",\"category\":1,\"categoryType\":\"0\",\"cnName\":\"卖家已发货\",\"color\":\"#3089dc\",\"content\":[\"买家ID: nd33363\",\"颜色分类:单床;适用床垫尺寸:1500mm*2000mm;家具结构:框架结构\",\"金额: 509.00元 ● 数量: 2件 \"],\"extdata\":[],\"title\":\"现代简约实木床1.8米主卧双人床1.5M经济型高箱储物床榫卯结构\",\"topic\":\"trade\"}"##;

        let text = normalize_message_text(raw);

        assert!(text.starts_with("[卖家已发货]"), "{text}");
        assert!(text.contains("买家ID: nd33363"), "{text}");
        assert!(text.contains("金额: 509.00元 ● 数量: 2件"), "{text}");
        assert!(
            text.contains("商品: 现代简约实木床1.8米主卧双人床1.5M经济型高箱储物床榫卯结构"),
            "{text}"
        );
        assert!(!text.contains("bizId"), "{text}");
        assert!(!text.contains("\\\""), "{text}");
    }

    #[test]
    fn cleans_corrupted_card_and_drops_wangx_url() {
        let raw = "{\\\"bizId\\\":3317066365161005081,\\\"bottom\\\":\\\"查看详情\\\",\\\"buyerNick\\\":\\\"王恒tttttytttyyyhu\\\",\\\"buyerUID\\\":\\\"2757458710\\\",\\\"category\\\":1,\\\"categoryType\\\":\\\"0\\\",\\\"cnName\\\":\\\"买家已付款\\\",\\\"content\\\":[\\\"买家ID: 王恒tttttytttyyyhu\\\",\\\"颜色分类:床+10CM环保椰棕垫;适用床垫尺寸:1500mm*2000mm;家具结构:框架结构\\\",\\\"金额: 1\u{FFFD}J\u{FFFD}[\u{1}\u{0}wangx://p2sconversation/package?x=1\\\"],\\\"title\\\":\\\"白色实木床1.5米现代简约轻奢床主卧\\\"}";

        let text = normalize_message_text(raw);

        assert!(text.starts_with("[买家已付款]"), "{text}");
        assert!(text.contains("买家ID: 王恒tttttytttyyyhu"), "{text}");
        assert!(text.contains("金额: 1"), "{text}");
        assert!(!text.contains("wangx://"), "{text}");
        assert!(!text.contains('\u{FFFD}'), "{text}");
        assert!(!text.contains('\u{1}'), "{text}");
    }

    #[test]
    fn extracts_readable_fields_from_truncated_card_fragment() {
        let raw = r#"{\"cnName\":\"买家已付款\",\"content\":[\"买家ID: eve\",\"金额: 740.01元\"]}"#;

        let text = normalize_message_text(raw);

        assert_eq!(text, "[买家已付款]\n买家ID: eve\n金额: 740.01元");
    }

    #[test]
    fn recovers_unterminated_trailing_card_line() {
        let raw = "{\"cnName\":\"买家已付款\",\"content\":[\"买家ID: 王恒\",\"金额: 1\u{FFFD}J[\u{1}wangx://x";

        let text = normalize_message_text(raw);

        assert_eq!(text, "[买家已付款]\n买家ID: 王恒\n金额: 1");
    }

    #[test]
    fn unescapes_plain_json_string_content() {
        assert_eq!(
            normalize_message_text(r#"{"content":"你好\n世界"}"#),
            "你好\n世界"
        );
    }

    #[test]
    fn detects_platform_notices_but_not_normal_chat() {
        assert!(is_platform_notice(
            "买家正在向您提出退换货、催派件、修改收件信息、核实物流状态等要求，若因您未经用户授权擅自将消费者个人信息复制到公开群组上导致数据泄露事件发生，您将因此承担数据泄露的法律责任，平台也有权追究您的责任！"
        ));
        assert!(is_platform_notice(
            "买家已付款: 买家：eve泽泽，740.01元，1件"
        ));
        assert!(is_platform_notice("由 小羽毛 转交给 七月，原因【其他】"));
        assert!(is_platform_notice("请尽快回复，避免超时"));
        assert!(is_platform_notice("当前用户来自 商品详情页"));
        assert!(is_platform_notice("包裹派送异常，请按照以下服务"));
        assert!(is_platform_notice(
            "在聊天过程中，请勿以骚扰、诱导、好评返现等方式引导用户进行不真实评价，若出现干扰用户评价真实性、客观性、自主性的行为及内容，平台将依照相关规则进行违规处理。"
        ));
        assert!(is_platform_notice(
            "系统检测买家提及少件/错发等关键词，若情形属实，请您积极响应解决，若未协商一致引发买家投诉，平台将按规处理。"
        ));
        assert!(!is_platform_notice("你好，帮我看看，床到哪里了"));
        assert!(!is_platform_notice("买家已付款了吗？"));
    }

    #[test]
    fn detects_taobao_platform_service_conversations_and_messages() {
        assert!(is_platform_service_conversation(
            "2221905107656.1-2216377197480.2#11005@cntaobao"
        ));
        assert!(!is_platform_service_conversation(
            "57633953.1-3074455331.1#11001@cntaobao"
        ));
        assert!(is_platform_service_text(
            "亲爱的商家您好，这边是淘宝平台官方客服, 有笔编号为5127923844261027548, 买家昵称为zhanquan1975的订单需要找您沟通一下～"
        ));
        assert!(is_platform_service_text("官方客服与您协商，请立即跟进"));
        assert!(is_platform_service_text(
            "好的，收到您这边反馈，那平台将按退货退款、退货运费由卖家承担去与买家协商，感谢您的配合。"
        ));
        assert!(!is_platform_service_text("你好，帮我看看，床到哪里了"));
    }
}
