//! Automatic Qianniu operator identity discovery from process memory.

use crate::config::CollectorConfig;

/// Discover operator account and latest UID directly from a memory buffer.
///
/// This mirrors the proven C# discovery rules: `longNick<account>:<nick>` and
/// `qn_login_records{"3|<uid>":<timestamp>}`.  No user input is required.
pub fn scan_buffer(config: &mut CollectorConfig, buffer: &[u8]) {
    if let Some(account) = find_long_nick(buffer) {
        set_account(config, account);
    }
    if let Some(user_id) = find_latest_login_uid(buffer) {
        config.operator_user_id = user_id;
    }
    learn_staff_aliases(config, buffer);
}

fn learn_staff_aliases(config: &mut CollectorConfig, buffer: &[u8]) {
    let mut learned = 0usize;
    for needle in [b"sender_nick".as_slice(), b"receiver_nick".as_slice()] {
        for index in memchr::memmem::find_iter(buffer, needle) {
            if learned >= 128 {
                return;
            }
            let after = &buffer[index + needle.len()..];
            let Some(nick) = decode_msgpack_string_at(after) else {
                continue;
            };
            if nick.contains([':', '：']) {
                crate::normalize::msgpack_events::learn_operator_alias_from_nick(
                    config,
                    Some(&nick),
                );
                learned += 1;
            }
        }
    }
}

fn decode_msgpack_string_at(bytes: &[u8]) -> Option<String> {
    let first = *bytes.first()?;
    let (length, offset) = match first {
        0xa0..=0xbf => ((first & 0x1f) as usize, 1usize),
        0xd9 => (*bytes.get(1)? as usize, 2usize),
        0xda => (
            u16::from_be_bytes([*bytes.get(1)?, *bytes.get(2)?]) as usize,
            3usize,
        ),
        0xdb => (
            u32::from_be_bytes([
                *bytes.get(1)?,
                *bytes.get(2)?,
                *bytes.get(3)?,
                *bytes.get(4)?,
            ]) as usize,
            5usize,
        ),
        _ => return None,
    };
    if length == 0 || length > 160 {
        return None;
    }
    let data = bytes.get(offset..offset.checked_add(length)?)?;
    String::from_utf8(data.to_vec()).ok()
}

/// Discover the operator account from a Qianniu window title such as
/// `tb940...:达芬奇-接待中心`.
pub fn from_window_title(config: &mut CollectorConfig, title: &str) {
    static WINDOW_ACCOUNT_LOGGED: std::sync::atomic::AtomicBool =
        std::sync::atomic::AtomicBool::new(false);
    let title = title.trim();
    if title.is_empty() {
        return;
    }
    let Some(separator) = title.find([':', '：']) else {
        return;
    };
    let account = title[..separator].trim();
    if account.len() < 3 || account.len() > 64 || account.chars().any(char::is_whitespace) {
        return;
    }
    if config.operator_account.eq_ignore_ascii_case(account) {
        return;
    }
    let previous = config.operator_account.clone();
    config.operator_account = account.to_string();
    if !WINDOW_ACCOUNT_LOGGED.swap(true, std::sync::atomic::Ordering::Relaxed) {
        crate::logging::info(
            "operator.account_discovered",
            &[
                ("source", "window_title"),
                ("account", account),
                ("previous", &previous),
            ],
        );
    }
}

fn find_long_nick(buffer: &[u8]) -> Option<String> {
    let needle = b"longNick";
    let index = find_ascii(buffer, needle)?;
    let mut start = index + needle.len();
    while start < buffer.len() && (buffer[start] as char).is_ascii_whitespace() {
        start += 1;
    }
    let mut end = start;
    while end < buffer.len() && (buffer[end] as char).is_ascii_alphanumeric() {
        end += 1;
    }
    if end - start < 3 || end - start > 64 {
        return None;
    }
    Some(String::from_utf8_lossy(&buffer[start..end]).to_string())
}

fn find_latest_login_uid(buffer: &[u8]) -> Option<String> {
    let needle = b"qn_login_records";
    let index = find_ascii(buffer, needle)?;
    let start = index.saturating_sub(32);
    let end = (index + 4_096).min(buffer.len());
    let text = String::from_utf8_lossy(&buffer[start..end]);
    let mut best_uid: Option<String> = None;
    let mut best_time: i64 = -1;

    let bytes = text.as_bytes();
    let mut position = 0;
    while let Some(relative) = find_substring(&bytes[position..], b"\"3|") {
        let uid_start = position + relative + 3;
        let mut uid_end = uid_start;
        while uid_end < bytes.len() && bytes[uid_end].is_ascii_digit() {
            uid_end += 1;
        }
        if uid_end - uid_start >= 8 && uid_end - uid_start <= 20 {
            let after_uid = &bytes[uid_end..];
            if after_uid.starts_with(b"\":") {
                let time_start = uid_end + 2;
                let mut time_end = time_start;
                while time_end < bytes.len() && bytes[time_end].is_ascii_digit() {
                    time_end += 1;
                }
                if time_end > time_start {
                    let uid = text[uid_start..uid_end].to_string();
                    let timestamp: i64 = text[time_start..time_end].parse().unwrap_or(-1);
                    if timestamp > best_time {
                        best_time = timestamp;
                        best_uid = Some(uid);
                    }
                }
            }
        }
        position = uid_end.max(position + 1);
    }
    best_uid
}

fn set_account(config: &mut CollectorConfig, account: String) {
    if account.len() < 3 || account.len() > 64 {
        return;
    }
    if config.operator_account.eq_ignore_ascii_case(&account) {
        return;
    }
    config.operator_account = account;
}

fn find_ascii(buffer: &[u8], needle: &[u8]) -> Option<usize> {
    find_substring(buffer, needle)
}

fn find_substring(haystack: &[u8], needle: &[u8]) -> Option<usize> {
    if needle.is_empty() || haystack.len() < needle.len() {
        return None;
    }
    memchr::memmem::find(haystack, needle)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn discovers_account_and_latest_uid_from_memory_fixture() {
        let mut config = CollectorConfig::from_env();
        let fixture = format!(
            "padding-longNick{account}:达芬奇-qian\nqn_login_records{{\"3|{old}\":1794628124116,\"3|{new}\":1794704327469}}",
            account = "tb940472610424",
            old = "2218407736478",
            new = "2223362706600"
        );
        let buffer = fixture.as_bytes();

        scan_buffer(&mut config, buffer);

        assert_eq!(config.operator_account, "tb940472610424");
        assert_eq!(config.operator_user_id, "2223362706600");
    }

    #[test]
    fn ignores_buffers_without_identity_markers() {
        let mut config = CollectorConfig::from_env();
        config.operator_account = "configured".to_string();
        config.operator_user_id = "123".to_string();

        scan_buffer(&mut config, b"ordinary memory bytes");

        assert_eq!(config.operator_account, "configured");
        assert_eq!(config.operator_user_id, "123");
    }

    #[test]
    fn discovers_account_from_window_title() {
        let mut config = CollectorConfig::from_env();
        from_window_title(&mut config, "tb940472610424:达芬奇-接待中心");
        assert_eq!(config.operator_account, "tb940472610424");
    }

    #[test]
    fn learns_staff_nick_alias_before_message_parsing() {
        let mut config = CollectorConfig::from_env();
        let nick = "cntaobao谢罗123456789:七月";
        let mut buffer = Vec::new();
        buffer.extend_from_slice(b"sender_nick");
        buffer.push(0xd9);
        buffer.push(nick.len() as u8);
        buffer.extend_from_slice(nick.as_bytes());

        scan_buffer(&mut config, &buffer);

        assert!(config
            .operator_aliases
            .iter()
            .any(|alias| alias == "谢罗123456789"));
    }
}
