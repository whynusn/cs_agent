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
    haystack
        .windows(needle.len())
        .position(|window| window == needle)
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
}
