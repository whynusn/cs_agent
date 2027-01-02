//! Collector runtime configuration with C# collector-compatible INI loading.
//!
//! Configuration is resolved in this order: explicit `-c/--config`, a
//! `collector.ini` beside the executable, `%LOCALAPPDATA%\CsAgent\collector.ini`,
//! and finally `collector.ini` in the current directory. Environment variables
//! remain supported for the native launcher and tests.

use std::collections::HashMap;
use std::path::{Path, PathBuf};

use csagent_proto::PlatformEvent;

/// Tunable collector settings; low-memory profiles use smaller buffers.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CollectorConfig {
    pub config_path: String,
    pub server_url: String,
    pub collector_token: String,
    pub collector_id: String,
    pub producer_instance: String,
    pub platform: String,
    pub shop_id: String,
    pub operator_account: String,
    pub operator_user_id: String,
    pub operator_aliases: Vec<String>,
    /// Seller ids observed in Qianniu conversation ids; multi-account clients can
    /// expose several seller ids in the same process.
    pub operator_seller_ids: Vec<String>,
    /// Seller id embedded in Qianniu conversation ids (`<buyer>.1-<seller>.1#...`).
    pub seller_id: String,
    /// Per-account or per-seller shop mappings from `[shops]` / `CS_AGENT_SHOP_MAP`.
    pub shop_mappings: Vec<(String, String)>,

    pub memory_enabled: bool,
    pub process_names: Vec<String>,
    pub renderer_enabled: bool,
    pub renderer_process_names: Vec<String>,
    pub renderer_scan_interval_ms: u64,
    pub renderer_max_processes: usize,
    pub memory_max_processes: usize,
    pub signature_text: String,
    pub json_parser_enabled: bool,
    pub fast_interval_ms: u64,
    pub slow_interval_ms: u64,
    pub full_scan_interval_ms: u64,
    pub fast_hold_ms: u64,
    pub max_chunk_bytes: usize,
    pub max_hot_window_bytes: usize,
    pub max_events_per_scan: usize,
    pub max_seen_events: usize,
    pub debug_dump_empty: bool,

    pub uia_enabled: bool,
    pub uia_poll_interval_ms: u64,
    pub uia_max_nodes: usize,

    pub file_enabled: bool,
    pub file_path_patterns: Vec<String>,

    pub udp_enabled: bool,
    pub udp_port: u16,

    pub http_timeout_ms: u64,
    pub heartbeat_interval_ms: u64,
    pub retry_delay_ms: u64,
    pub post_batch_max_events: usize,
    pub post_batch_max_wait_ms: u64,
    pub max_pending_events: usize,
    pub max_outbox_files: usize,
    pub max_outbox_bytes: u64,
    pub log_directory: String,
    pub outbox_directory: String,
}

impl CollectorConfig {
    /// Load collector settings from command-line arguments and the environment.
    pub fn load(args: &[String]) -> Self {
        let path = find_config_path(args);
        let map = path.as_deref().map(parse_ini_file).unwrap_or_default();

        let mut config = Self {
            config_path: path
                .as_ref()
                .map(|path| path.to_string_lossy().into_owned())
                .unwrap_or_default(),
            server_url: "http://127.0.0.1:8765".to_string(),
            collector_token: String::new(),
            collector_id: machine_name(),
            producer_instance: String::new(),
            platform: "taobao".to_string(),
            shop_id: "unknown-shop".to_string(),
            operator_account: user_name(),
            operator_user_id: String::new(),
            operator_aliases: Vec::new(),
            operator_seller_ids: Vec::new(),
            seller_id: String::new(),
            shop_mappings: Vec::new(),

            memory_enabled: true,
            process_names: vec![
                "Qianniu".to_string(),
                "qianniu".to_string(),
                "AliWorkbench".to_string(),
                "QianniuLikeTarget64".to_string(),
            ],
            renderer_enabled: true,
            renderer_process_names: vec!["AliRender".to_string()],
            renderer_scan_interval_ms: 15_000,
            renderer_max_processes: 1,
            memory_max_processes: 6,
            signature_text: "QNLKMSG".to_string(),
            json_parser_enabled: true,
            fast_interval_ms: 250,
            slow_interval_ms: 2_000,
            full_scan_interval_ms: 60_000,
            fast_hold_ms: 30_000,
            max_chunk_bytes: 8 * 1024 * 1024,
            max_hot_window_bytes: 512 * 1024,
            max_events_per_scan: 5_000,
            max_seen_events: 100_000,
            debug_dump_empty: false,

            uia_enabled: true,
            uia_poll_interval_ms: 1_000,
            uia_max_nodes: 240,

            file_enabled: false,
            file_path_patterns: Vec::new(),

            udp_enabled: false,
            udp_port: 0,

            http_timeout_ms: 8_000,
            heartbeat_interval_ms: 30_000,
            retry_delay_ms: 2_000,
            post_batch_max_events: 50,
            post_batch_max_wait_ms: 25,
            max_pending_events: 5_000,
            max_outbox_files: 20_000,
            max_outbox_bytes: 256 * 1024 * 1024,
            log_directory: default_log_directory(),
            outbox_directory: String::new(),
        };

        let env_token = env_string("CS_AGENT_COLLECTOR_TOKEN", "");
        let env_shop_id = env_string("CS_AGENT_SHOP_ID", "");
        let env_operator = env_string("CS_AGENT_OPERATOR_ACCOUNT", "");
        let env_operator_user_id = env_string("CS_AGENT_OPERATOR_USER_ID", "");
        let env_seller_id = env_string("CS_AGENT_SELLER_ID", "");
        let env_shop_map = env_string("CS_AGENT_SHOP_MAP", "");
        let env_instance = env_string("CS_AGENT_PRODUCER_INSTANCE", "");

        config.server_url = get_string(&map, "server.url", &config.server_url)
            .trim_end_matches('/')
            .to_string();
        config.collector_token = get_string(&map, "server.token", &env_token);
        config.collector_id = get_string(&map, "collector.id", &config.collector_id);
        config.shop_id = first_non_empty_option([
            map_value(&map, "collector.shop_id"),
            (!env_shop_id.is_empty()).then_some(env_shop_id.clone()),
            Some(config.shop_id.clone()),
        ]);
        config.platform = get_string(&map, "collector.platform", &config.platform);
        config.operator_account = first_non_empty_option([
            map_value(&map, "collector.operator_account"),
            (!env_operator.is_empty()).then_some(env_operator.clone()),
            Some(user_name()),
        ]);
        config.operator_user_id =
            get_string(&map, "collector.operator_user_id", &env_operator_user_id);
        config.seller_id = first_non_empty_option([
            map_value(&map, "collector.seller_id"),
            (!env_seller_id.is_empty()).then_some(env_seller_id.clone()),
            Some(config.seller_id.clone()),
        ]);
        config.shop_mappings = parse_shop_mappings(&map, &env_shop_map);
        config.producer_instance = first_non_empty_option([
            map_value(&map, "collector.instance"),
            (!env_instance.is_empty()).then_some(env_instance.clone()),
            Some(config.collector_id.clone()),
        ]);

        config.memory_enabled = get_bool(&map, "memory.enabled", config.memory_enabled);
        config.process_names = get_list(&map, "memory.process_names", &config.process_names);
        config.renderer_enabled =
            get_bool(&map, "memory.renderer_enabled", config.renderer_enabled);
        config.renderer_process_names = get_list(
            &map,
            "memory.renderer_process_names",
            &config.renderer_process_names,
        );
        config.renderer_scan_interval_ms = get_number(
            &map,
            "memory.renderer_scan_interval_ms",
            config.renderer_scan_interval_ms,
        )
        .max(250);
        config.renderer_max_processes = get_number(
            &map,
            "memory.renderer_max_processes",
            config.renderer_max_processes,
        )
        .clamp(1, 2);
        config.memory_max_processes =
            get_number(&map, "memory.max_processes", config.memory_max_processes).clamp(1, 64);
        config.signature_text = get_string(&map, "memory.signature_text", &config.signature_text);
        config.json_parser_enabled = get_bool(
            &map,
            "memory.json_parser_enabled",
            config.json_parser_enabled,
        );
        config.fast_interval_ms =
            get_number(&map, "memory.fast_interval_ms", config.fast_interval_ms).max(50);
        // Keep the legacy native environment name working alongside the INI key.
        config.fast_interval_ms =
            env_number("CS_AGENT_SCAN_INTERVAL_MS", config.fast_interval_ms).max(50);
        config.slow_interval_ms =
            get_number(&map, "memory.slow_interval_ms", config.slow_interval_ms)
                .max(config.fast_interval_ms);
        config.full_scan_interval_ms = get_number(
            &map,
            "memory.full_interval_ms",
            config.full_scan_interval_ms,
        )
        .max(1_000);
        config.fast_hold_ms =
            get_number(&map, "memory.fast_hold_ms", config.fast_hold_ms).max(1_000);
        config.max_chunk_bytes =
            get_number(&map, "memory.max_chunk_bytes", config.max_chunk_bytes).max(64 * 1024);
        config.max_hot_window_bytes = get_number(
            &map,
            "memory.max_hot_window_bytes",
            config.max_hot_window_bytes,
        )
        .max(64 * 1024);
        config.max_events_per_scan = get_number(
            &map,
            "memory.max_events_per_full_scan",
            config.max_events_per_scan,
        )
        .max(1);
        config.max_events_per_scan =
            env_number("CS_AGENT_MAX_EVENTS_PER_SCAN", config.max_events_per_scan).max(1);
        config.max_seen_events =
            get_number(&map, "memory.max_seen_events", config.max_seen_events).max(1_000);
        config.debug_dump_empty =
            get_bool(&map, "memory.debug_dump_empty", config.debug_dump_empty);

        config.uia_enabled = get_bool(&map, "uia.enabled", config.uia_enabled);
        config.uia_poll_interval_ms =
            get_number(&map, "uia.poll_interval_ms", config.uia_poll_interval_ms).max(100);
        config.uia_max_nodes = get_number(&map, "uia.max_nodes", config.uia_max_nodes).max(20);

        config.file_enabled = get_bool(&map, "file.enabled", config.file_enabled);
        config.file_path_patterns = get_list(&map, "file.paths", &config.file_path_patterns);

        config.udp_enabled = get_bool(&map, "udp.enabled", config.udp_enabled);
        config.udp_port = get_number(&map, "udp.port", u64::from(config.udp_port))
            .min(u64::from(u16::MAX)) as u16;

        config.http_timeout_ms =
            get_number(&map, "server.timeout_ms", config.http_timeout_ms).max(1_000);
        config.heartbeat_interval_ms = get_number(
            &map,
            "server.heartbeat_interval_ms",
            config.heartbeat_interval_ms,
        )
        .max(5_000);
        config.retry_delay_ms =
            get_number(&map, "server.retry_delay_ms", config.retry_delay_ms).max(250);
        config.post_batch_max_events = get_number(
            &map,
            "server.batch_max_events",
            config.post_batch_max_events as u64,
        )
        .clamp(1, 500) as usize;
        config.post_batch_max_events = env_number(
            "CS_AGENT_POST_BATCH_MAX_EVENTS",
            config.post_batch_max_events as u64,
        )
        .clamp(1, 500) as usize;
        config.post_batch_max_wait_ms = get_number(
            &map,
            "server.batch_max_wait_ms",
            config.post_batch_max_wait_ms,
        )
        .min(1_000);
        config.post_batch_max_wait_ms = env_number(
            "CS_AGENT_POST_BATCH_MAX_WAIT_MS",
            config.post_batch_max_wait_ms,
        )
        .min(1_000);
        config.max_pending_events =
            get_number(&map, "outbox.max_pending_events", config.max_pending_events).max(1);
        config.max_outbox_files =
            get_number(&map, "outbox.max_files", config.max_outbox_files).max(100);
        config.max_outbox_bytes =
            get_number(&map, "outbox.max_bytes", config.max_outbox_bytes).max(1024 * 1024);
        config.log_directory = get_string(&map, "log.directory", &config.log_directory);
        config.outbox_directory = Path::new(&config.log_directory)
            .join("outbox")
            .to_string_lossy()
            .into_owned();
        config
    }

    /// Compatibility helper used by existing callers and tests.
    pub fn from_env() -> Self {
        Self::load(&[])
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

    /// Detect an AliRender-family process by executable image name.
    pub fn matches_renderer_process_name(&self, image_name: &str) -> bool {
        let image = image_name
            .rsplit(['\\', '/'])
            .next()
            .unwrap_or(image_name)
            .to_ascii_lowercase();
        self.renderer_process_names.iter().any(|name| {
            let name = name.trim().to_ascii_lowercase();
            image == name || image == format!("{name}.exe")
        })
    }

    /// Fallback shop configured in `[collector] shop_id`, ignoring the
    /// placeholder value used when the server token decides the shop.
    pub fn configured_shop_id(&self) -> Option<&str> {
        let shop = self.shop_id.trim();
        if shop.is_empty() || shop.eq_ignore_ascii_case("unknown-shop") {
            None
        } else {
            Some(shop)
        }
    }

    /// Learn a numeric seller id observed in a Qianniu conversation id.
    /// Multi-account clients can expose multiple seller ids in one process.
    pub fn learn_operator_seller_id(&mut self, raw: &str) -> bool {
        let seller = raw.trim();
        if seller.len() < 6
            || seller.len() > 32
            || !seller.chars().all(|character| character.is_ascii_digit())
        {
            return false;
        }
        if self.seller_id.trim().is_empty() {
            self.seller_id = seller.to_string();
        }
        if seller == self.seller_id.trim()
            || self.operator_seller_ids.iter().any(|known| known == seller)
        {
            return true;
        }
        if self.operator_seller_ids.len() >= 64 {
            self.operator_seller_ids.remove(0);
        }
        self.operator_seller_ids.push(seller.to_string());
        true
    }

    /// Whether a value is a seller id observed in conversation ids.
    pub fn is_known_seller_id(&self, candidate: &str) -> bool {
        let candidate = candidate.trim();
        !candidate.is_empty()
            && (candidate == self.seller_id.trim()
                || self
                    .operator_seller_ids
                    .iter()
                    .any(|known| known == candidate))
    }

    /// Resolve a shop from an operator account or seller id mapping.
    pub fn resolve_shop_for_identity(&self, account: &str, seller_id: &str) -> Option<String> {
        let account = account.trim();
        let seller_id = seller_id.trim();
        for (key, shop) in &self.shop_mappings {
            let key = key.trim();
            if let Some(expected_seller) = key.strip_prefix("seller:") {
                if !seller_id.is_empty() && expected_seller.trim() == seller_id {
                    return Some(shop.clone());
                }
            } else if let Some(expected_account) = key.strip_prefix("account:") {
                if !account.is_empty() && expected_account.trim().eq_ignore_ascii_case(account) {
                    return Some(shop.clone());
                }
            } else if !key.contains(':') && !account.is_empty() && key.eq_ignore_ascii_case(account)
            {
                return Some(shop.clone());
            }
        }
        None
    }

    /// Resolve the shop for one event using its account and conversation id.
    pub fn resolve_shop_for_event(&self, event: &PlatformEvent) -> Option<String> {
        let account = event
            .payload
            .account_id
            .as_deref()
            .filter(|value| !value.trim().is_empty())
            .unwrap_or(&self.operator_account);
        let seller_id = event
            .payload
            .conversation_id
            .as_deref()
            .and_then(seller_id_from_conversation_id)
            .unwrap_or_else(|| self.seller_id.clone());
        self.resolve_shop_for_identity(account, &seller_id)
    }

    /// Resolve the shop for an account/conversation pair.
    pub fn resolve_shop_for_conversation(
        &self,
        account: &str,
        conversation_id: Option<&str>,
    ) -> Option<String> {
        let seller_id = conversation_id
            .and_then(seller_id_from_conversation_id)
            .unwrap_or_else(|| self.seller_id.clone());
        self.resolve_shop_for_identity(account, &seller_id)
    }
}

fn parse_shop_mappings(map: &HashMap<String, String>, env_map: &str) -> Vec<(String, String)> {
    let mut mappings: Vec<(String, String)> = Vec::new();
    let mut push = |raw_key: &str, raw_shop: &str| {
        let shop = raw_shop.trim();
        if shop.is_empty() {
            return;
        }
        let raw_key = raw_key.trim().to_ascii_lowercase();
        if raw_key.is_empty() {
            return;
        }
        let key = if let Some(account) = raw_key.strip_prefix("account:") {
            format!("account:{}", account.trim())
        } else if let Some(seller) = raw_key.strip_prefix("seller:") {
            format!("seller:{}", seller.trim())
        } else {
            raw_key
        };
        if let Some(existing) = mappings.iter_mut().find(|(item, _)| item == &key) {
            existing.1 = shop.to_string();
        } else {
            mappings.push((key, shop.to_string()));
        }
    };
    for (key, shop) in map {
        if let Some(raw_key) = key.strip_prefix("shops.") {
            push(raw_key, shop);
        }
    }
    for entry in env_map.split([',', ';', '\n']) {
        let entry = entry.trim();
        if entry.is_empty() {
            continue;
        }
        if let Some((key, shop)) = entry.split_once('=') {
            push(key, shop);
        }
    }
    mappings
}

/// Extract the numeric seller id from a Qianniu conversation id such as
/// `<buyer>.1-<seller>.1#11001@cntaobao`.
pub fn seller_id_from_conversation_id(conversation_id: &str) -> Option<String> {
    let marker = ".1-";
    let start = conversation_id.find(marker)? + marker.len();
    let rest = &conversation_id[start..];
    let end = rest.find(".1#")?;
    let candidate = &rest[..end];
    if candidate.len() >= 6 && candidate.chars().all(|ch| ch.is_ascii_digit()) {
        Some(candidate.to_string())
    } else {
        None
    }
}

fn find_config_path(args: &[String]) -> Option<PathBuf> {
    let mut explicit = None;
    let mut index = 0;
    while index + 1 < args.len() {
        let argument = args[index].to_ascii_lowercase();
        if argument == "-c" || argument == "--config" {
            explicit = Some(PathBuf::from(&args[index + 1]));
        }
        index += 1;
    }

    let exe_path = std::env::current_exe()
        .ok()
        .and_then(|path| path.parent().map(|parent| parent.join("collector.ini")));
    let appdata_path = std::env::var("LOCALAPPDATA")
        .ok()
        .map(|value| Path::new(&value).join("CsAgent").join("collector.ini"));
    let current_path = std::env::current_dir()
        .ok()
        .map(|path| path.join("collector.ini"));

    [explicit, exe_path, appdata_path, current_path]
        .into_iter()
        .flatten()
        .find(|path| path.is_file())
}

fn parse_ini_file(path: &Path) -> HashMap<String, String> {
    let Ok(content) = std::fs::read_to_string(path) else {
        return HashMap::new();
    };
    let mut result = HashMap::new();
    let mut section = String::new();
    for raw_line in content.lines() {
        let line = raw_line.trim();
        if line.is_empty() || line.starts_with('#') || line.starts_with(';') {
            continue;
        }
        if line.starts_with('[') && line.ends_with(']') {
            section = line[1..line.len() - 1].trim().to_ascii_lowercase();
            continue;
        }
        let Some(eq) = line.find('=') else {
            continue;
        };
        if eq == 0 {
            continue;
        }
        let key = format!("{}.{}", section, line[..eq].trim().to_ascii_lowercase());
        result.insert(key, line[eq + 1..].trim().to_string());
    }
    result
}

fn get_string(map: &HashMap<String, String>, key: &str, fallback: &str) -> String {
    map.get(key)
        .map(|value| value.trim().to_string())
        .filter(|value| !value.is_empty())
        .unwrap_or_else(|| fallback.to_string())
}

fn map_value(map: &HashMap<String, String>, key: &str) -> Option<String> {
    map.get(key)
        .map(|value| value.trim().to_string())
        .filter(|value| !value.is_empty())
}

fn first_non_empty_option<const N: usize>(values: [Option<String>; N]) -> String {
    values
        .into_iter()
        .flatten()
        .find(|value| !value.trim().is_empty())
        .unwrap_or_default()
}

fn get_number<T: std::str::FromStr + Copy>(
    map: &HashMap<String, String>,
    key: &str,
    fallback: T,
) -> T {
    map.get(key)
        .and_then(|value| value.trim().parse::<T>().ok())
        .unwrap_or(fallback)
}

fn env_number<T: std::str::FromStr + Copy>(name: &str, fallback: T) -> T {
    std::env::var(name)
        .ok()
        .and_then(|value| value.trim().parse::<T>().ok())
        .unwrap_or(fallback)
}

fn env_string(name: &str, default: &str) -> String {
    std::env::var(name)
        .ok()
        .map(|value| value.trim().to_string())
        .filter(|value| !value.is_empty())
        .unwrap_or_else(|| default.to_string())
}

fn get_bool(map: &HashMap<String, String>, key: &str, fallback: bool) -> bool {
    let Some(value) = map.get(key).map(|value| value.trim().to_ascii_lowercase()) else {
        return fallback;
    };
    match value.as_str() {
        "1" | "true" | "yes" | "on" => true,
        "0" | "false" | "no" | "off" => false,
        _ => fallback,
    }
}

fn get_list(map: &HashMap<String, String>, key: &str, fallback: &[String]) -> Vec<String> {
    let Some(value) = map.get(key).map(|value| value.trim().to_string()) else {
        return fallback.to_vec();
    };
    let items: Vec<String> = value
        .split([',', ';'])
        .map(|item| item.trim().to_string())
        .filter(|item| !item.is_empty())
        .collect();
    if items.is_empty() {
        fallback.to_vec()
    } else {
        items
    }
}

pub(crate) fn machine_name() -> String {
    if env_string("COMPUTERNAME", "").is_empty() {
        env_string("HOSTNAME", "collector")
    } else {
        env_string("COMPUTERNAME", "collector")
    }
}

fn user_name() -> String {
    if env_string("USERNAME", "").is_empty() {
        env_string("USER", "")
    } else {
        env_string("USERNAME", "")
    }
}

fn default_log_directory() -> String {
    std::env::current_exe()
        .ok()
        .and_then(|path| path.parent().map(|parent| parent.join("logs")))
        .unwrap_or_else(|| PathBuf::from("logs"))
        .to_string_lossy()
        .into_owned()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn write_ini(content: &str) -> PathBuf {
        let path = std::env::temp_dir().join(format!(
            "csagent-collector-config-{}-{}.ini",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap_or_default()
                .as_nanos()
        ));
        std::fs::write(&path, content).expect("write ini");
        path
    }

    #[test]
    fn matches_image_name_case_insensitively() {
        let config = CollectorConfig::from_env();

        assert!(config.matches_process_name("AliWorkbench.exe"));
        assert!(config.matches_process_name("aliworkbench"));
        assert!(!config.matches_process_name("explorer.exe"));
        assert!(config.matches_renderer_process_name("AliRender.exe"));
        assert!(config.matches_renderer_process_name("alirender"));
        assert!(!config.matches_renderer_process_name("AliWorkbench.exe"));
    }

    #[test]
    fn batch_settings_have_bounded_defaults_and_ini_overrides() {
        let defaults = CollectorConfig::from_env();
        assert_eq!(defaults.post_batch_max_events, 50);
        assert_eq!(defaults.post_batch_max_wait_ms, 25);

        let path = write_ini("[server]\nbatch_max_events = 12\nbatch_max_wait_ms = 7\n");
        let args = vec!["-c".to_string(), path.to_string_lossy().into_owned()];
        let config = CollectorConfig::load(&args);
        assert_eq!(config.post_batch_max_events, 12);
        assert_eq!(config.post_batch_max_wait_ms, 7);
        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn parses_csharp_compatible_ini_sections() {
        let path = write_ini(
            "# comment\n[server]\nurl = http://127.0.0.1:9000/\ntoken = secret\ntimeout_ms = 3000\n\n[collector]\nid = vm-test\nshop_id = shop-123\noperator_account = op-1\n\n[memory]\nfast_interval_ms = 120\nmax_events_per_full_scan = 33\nrenderer_enabled = false\nrenderer_process_names = AliRender,CustomRender\nrenderer_scan_interval_ms = 1500\n\n[uia]\nenabled = false\n\n[udp]\nenabled = true\nport = 9443\n\n[log]\ndirectory = /tmp/csagent-test-logs\n",
        );
        let args = vec!["-c".to_string(), path.to_string_lossy().into_owned()];
        let config = CollectorConfig::load(&args);

        assert_eq!(config.config_path, path.to_string_lossy());
        assert_eq!(config.server_url, "http://127.0.0.1:9000");
        assert_eq!(config.collector_token, "secret");
        assert_eq!(config.collector_id, "vm-test");
        assert_eq!(config.shop_id, "shop-123");
        assert_eq!(config.operator_account, "op-1");
        assert_eq!(config.fast_interval_ms, 120);
        assert_eq!(config.max_events_per_scan, 33);
        assert!(!config.renderer_enabled);
        assert_eq!(
            config.renderer_process_names,
            vec!["AliRender".to_string(), "CustomRender".to_string()]
        );
        assert_eq!(config.renderer_scan_interval_ms, 1500);
        assert!(!config.uia_enabled);
        assert!(config.udp_enabled);
        assert_eq!(config.udp_port, 9443);
        assert_eq!(
            config.outbox_directory,
            Path::new("/tmp/csagent-test-logs")
                .join("outbox")
                .to_string_lossy()
                .as_ref()
        );
        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn parses_shop_mappings_and_optional_shop_id() {
        let path = write_ini(
            "[collector]\nshop_id =\noperator_account =\n\n[shops]\naccount:Tb940472610424 = 391610546\nseller:2218407736478 = 391610546\nseller:3333333333333 = 999999\n",
        );
        let args = vec!["-c".to_string(), path.to_string_lossy().into_owned()];
        let config = CollectorConfig::load(&args);
        assert_eq!(config.configured_shop_id(), None);
        assert_eq!(
            config
                .resolve_shop_for_identity("tb940472610424", "")
                .as_deref(),
            Some("391610546")
        );
        assert_eq!(
            config
                .resolve_shop_for_identity("other-account", "2218407736478")
                .as_deref(),
            Some("391610546")
        );
        assert_eq!(
            config
                .resolve_shop_for_identity("other-account", "3333333333333")
                .as_deref(),
            Some("999999")
        );
        assert_eq!(
            seller_id_from_conversation_id("2220000000002.1-2218407736478.1#11001@cntaobao")
                .as_deref(),
            Some("2218407736478")
        );
        let _ = std::fs::remove_file(&path);
    }
}
