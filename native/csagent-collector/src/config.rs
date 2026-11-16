//! Collector runtime configuration.

/// Tunable collector settings; low-memory profiles use smaller buffers.
#[derive(Debug, Clone)]
pub struct CollectorConfig {
    pub server_url: String,
    pub collector_token: String,
    pub collector_id: String,
    pub producer_instance: String,
    pub platform: String,
    pub shop_id: String,
    pub operator_account: String,
    pub operator_user_id: String,
    pub process_names: Vec<String>,
    pub scan_interval_ms: u64,
    pub full_scan_interval_ms: u64,
    pub max_chunk_bytes: usize,
    pub max_events_per_scan: usize,
    pub outbox_directory: String,
}

impl CollectorConfig {
    /// Load collector settings from environment variables.
    pub fn from_env() -> Self {
        Self {
            server_url: env_string("CS_AGENT_SERVER_URL", "http://127.0.0.1:8765"),
            collector_token: env_string("CS_AGENT_COLLECTOR_TOKEN", ""),
            collector_id: env_string("CS_AGENT_COLLECTOR_ID", "native-collector"),
            producer_instance: env_string("CS_AGENT_PRODUCER_INSTANCE", "native-collector"),
            platform: env_string("CS_AGENT_PLATFORM", "taobao"),
            shop_id: env_string("CS_AGENT_SHOP_ID", "unknown-shop"),
            operator_account: env_string("CS_AGENT_OPERATOR_ACCOUNT", ""),
            operator_user_id: env_string("CS_AGENT_OPERATOR_USER_ID", ""),
            process_names: env_list(
                "CS_AGENT_PROCESS_NAMES",
                &["AliWorkbench", "Qianniu", "qianniu"],
            ),
            scan_interval_ms: env_parse("CS_AGENT_SCAN_INTERVAL_MS", 1_000),
            full_scan_interval_ms: env_parse("CS_AGENT_FULL_SCAN_INTERVAL_MS", 60_000),
            max_chunk_bytes: env_parse("CS_AGENT_MAX_CHUNK_BYTES", 1_048_576),
            max_events_per_scan: env_parse("CS_AGENT_MAX_EVENTS_PER_SCAN", 200),
            outbox_directory: env_string("CS_AGENT_OUTBOX_DIR", "collector-outbox"),
        }
    }

    /// Detect a Qianniu process by executable image name.
    pub fn matches_process_name(&self, image_name: &str) -> bool {
        let image = image_name
            .rsplit(['\\', '/'])
            .next()
            .unwrap_or(image_name)
            .to_ascii_lowercase();
        self.process_names.iter().any(|name| {
            let name = name.trim().to_ascii_lowercase();
            image == name || image == format!("{name}.exe")
        })
    }
}

fn env_string(name: &str, default: &str) -> String {
    std::env::var(name)
        .ok()
        .filter(|value| !value.trim().is_empty())
        .unwrap_or_else(|| default.to_string())
}

fn env_parse<T: std::str::FromStr>(name: &str, default: T) -> T {
    std::env::var(name)
        .ok()
        .and_then(|value| value.trim().parse().ok())
        .unwrap_or(default)
}

fn env_list(name: &str, default: &[&str]) -> Vec<String> {
    std::env::var(name)
        .ok()
        .filter(|value| !value.trim().is_empty())
        .map(|value| {
            value
                .split(',')
                .map(|item| item.trim().to_string())
                .filter(|item| !item.is_empty())
                .collect()
        })
        .unwrap_or_else(|| default.iter().map(|value| value.to_string()).collect())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn matches_image_name_case_insensitively() {
        let config = CollectorConfig::from_env();

        assert!(config.matches_process_name("AliWorkbench.exe"));
        assert!(config.matches_process_name("aliworkbench"));
        assert!(!config.matches_process_name("explorer.exe"));
    }
}
