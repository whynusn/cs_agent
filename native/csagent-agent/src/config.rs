//! Runtime configuration for the local agent process.

use std::path::PathBuf;

/// Low-memory runtime configuration.
#[derive(Debug, Clone)]
pub struct AgentConfig {
    pub http_host: String,
    pub http_port: u16,
    pub database_path: PathBuf,
    pub collector_token: String,
    pub overlay_token: String,
    #[expect(dead_code, reason = "reserved for socket read-timeout tuning")]
    pub http_read_timeout_seconds: u64,
    pub worker_threads: usize,
    pub platform: String,
    pub shop_id: String,
    pub operator_account: String,
    pub focus_process_names: Vec<String>,
    pub focus_poll_interval_ms: u64,
    /// Optional low-latency UIA assist while native log events are healthy.
    /// Zero disables it; a positive value is the assist polling interval.
    pub focus_uia_assist_interval_ms: u64,
    /// Opt-in memory hot-region focus probe. Validated on Qianniu: the
    /// logger's pending buffers expose `SetActiveCid` lines ~100ms before the
    /// app.log flush, so this channel beats the file watcher on switches.
    /// Off by default.
    #[cfg_attr(
        not(windows),
        expect(dead_code, reason = "only the Windows focus orchestrator reads this")
    )]
    pub focus_memory_assist_enabled: bool,
    /// Poll cadence of the memory hot-region focus probe.
    #[cfg_attr(
        not(windows),
        expect(dead_code, reason = "only the Windows focus orchestrator reads this")
    )]
    pub focus_memory_poll_interval_ms: u64,
    pub qianniu_log_path: Option<String>,
    pub focus_log_poll_interval_ms: u64,
    /// Emit detailed stderr logs for every focus observation and switch.
    pub focus_verbose_log: bool,
    /// Append-only file used by the detailed focus log when enabled.
    pub focus_verbose_log_path: Option<PathBuf>,
    /// CEF DevTools push channel (Plan B). Qianniu's chat UI is a CEF web
    /// view that exposes no UIA selection events; when Qianniu is started with
    /// `--remote-debugging-port`, this channel probes the selected conversation
    /// row over the DevTools protocol and can switch focus within ~300ms.
    #[cfg_attr(
        not(windows),
        expect(dead_code, reason = "only the Windows CDP focus source reads this")
    )]
    pub focus_cdp_enabled: bool,
    #[cfg_attr(
        not(windows),
        expect(dead_code, reason = "only the Windows CDP focus source reads this")
    )]
    pub focus_cdp_url: String,
    #[cfg_attr(
        not(windows),
        expect(dead_code, reason = "only the Windows CDP focus source reads this")
    )]
    pub focus_cdp_probe_interval_ms: u64,
    #[cfg_attr(
        not(windows),
        expect(dead_code, reason = "read only by the Windows log watcher")
    )]
    pub focus_watch_mode: String,
    /// Decision-server base URL for the relay trunks (T4/T5/T7).  Unset
    /// disables the relay entirely (local-only deployment).
    pub relay_url: Option<String>,
    /// Crash-safe directory for batches awaiting relay delivery.
    pub relay_outbox_dir: Option<PathBuf>,
    /// Interval between focus-history uploads (trunk T7).
    pub focus_report_interval_ms: u64,
    /// Whether the drafts websocket client (trunk T5) is enabled.
    pub relay_ws_enabled: bool,
}

impl AgentConfig {
    /// Load configuration from environment variables with safe local defaults.
    pub fn from_env() -> Self {
        let data_dir = std::env::var("CS_AGENT_DATA_DIR")
            .ok()
            .map(PathBuf::from)
            .or_else(default_data_dir)
            .unwrap_or_else(|| PathBuf::from("."));
        let database_path = std::env::var("CS_AGENT_DATABASE_PATH")
            .ok()
            .map(PathBuf::from)
            .unwrap_or_else(|| data_dir.join("cs_agent_native.sqlite3"));
        let focus_verbose_log_path = std::env::var("CS_AGENT_FOCUS_VERBOSE_LOG_PATH")
            .ok()
            .filter(|value| !value.trim().is_empty())
            .map(PathBuf::from)
            .or_else(|| {
                database_path
                    .parent()
                    .map(|parent| parent.join("focus-verbose.log"))
            });

        Self {
            http_host: env_string("CS_AGENT_HTTP_HOST", "127.0.0.1"),
            http_port: env_parse("CS_AGENT_HTTP_PORT", 8765),
            database_path,
            collector_token: env_string("CS_AGENT_COLLECTOR_TOKEN", ""),
            overlay_token: env_string("CS_AGENT_OVERLAY_TOKEN", ""),
            http_read_timeout_seconds: env_parse("CS_AGENT_HTTP_TIMEOUT_SECONDS", 5),
            worker_threads: env_parse("CS_AGENT_HTTP_WORKERS", 2).clamp(1, 4),
            platform: env_string("CS_AGENT_PLATFORM", "taobao"),
            shop_id: env_string("CS_AGENT_SHOP_ID", "unknown-shop"),
            operator_account: env_string("CS_AGENT_OPERATOR_ACCOUNT", ""),
            focus_process_names: env_list(
                "CS_AGENT_FOCUS_PROCESS_NAMES",
                &["AliWorkbench", "AliWorkbenchHelper", "Qianniu", "qianniu"],
            ),
            focus_poll_interval_ms: env_parse("CS_AGENT_FOCUS_POLL_INTERVAL_MS", 250)
                .clamp(80, 5_000),
            // Current Qianniu/CEF builds do not expose the conversation list
            // through UIA, so event/poll assist is opt-in diagnostics only.
            focus_uia_assist_interval_ms: env_parse("CS_AGENT_FOCUS_UIA_ASSIST_INTERVAL_MS", 0)
                .min(5_000),
            focus_memory_assist_enabled: env_bool("CS_AGENT_FOCUS_MEMORY_ASSIST", false),
            focus_memory_poll_interval_ms: env_parse("CS_AGENT_FOCUS_MEMORY_POLL_MS", 100)
                .clamp(20, 5_000),
            qianniu_log_path: std::env::var("CS_AGENT_QIANNIU_LOG_PATH")
                .ok()
                .filter(|value| !value.trim().is_empty()),
            focus_log_poll_interval_ms: env_parse("CS_AGENT_FOCUS_LOG_POLL_INTERVAL_MS", 250)
                .clamp(20, 5_000),
            focus_verbose_log: env_bool("CS_AGENT_FOCUS_VERBOSE_LOG", false),
            focus_verbose_log_path,
            focus_watch_mode: env_string("CS_AGENT_FOCUS_WATCH_MODE", "auto").to_ascii_lowercase(),
            focus_cdp_enabled: env_bool("CS_AGENT_FOCUS_CDP_ENABLED", false),
            focus_cdp_url: env_string("CS_AGENT_FOCUS_CDP_URL", "http://127.0.0.1:9222"),
            focus_cdp_probe_interval_ms: env_parse("CS_AGENT_FOCUS_CDP_PROBE_INTERVAL_MS", 300)
                .clamp(100, 5_000),
            relay_url: std::env::var("CS_AGENT_RELAY_URL")
                .ok()
                .map(|value| value.trim().to_string())
                .filter(|value| !value.is_empty()),
            relay_outbox_dir: std::env::var("CS_AGENT_RELAY_OUTBOX_DIR")
                .ok()
                .map(PathBuf::from)
                .filter(|value| !value.as_os_str().is_empty()),
            focus_report_interval_ms: env_parse("CS_AGENT_FOCUS_REPORT_INTERVAL_MS", 5_000)
                .clamp(1_000, 300_000),
            relay_ws_enabled: env_bool("CS_AGENT_RELAY_WS_ENABLED", true),
        }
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

fn env_bool(name: &str, default: bool) -> bool {
    std::env::var(name)
        .ok()
        .map(|value| {
            matches!(
                value.trim().to_ascii_lowercase().as_str(),
                "1" | "true" | "on" | "yes"
            )
        })
        .unwrap_or(default)
}

fn env_list(name: &str, default: &[&str]) -> Vec<String> {
    std::env::var(name)
        .ok()
        .map(|value| {
            value
                .split([',', ';'])
                .map(|item| item.trim().to_string())
                .filter(|item| !item.is_empty())
                .collect()
        })
        .unwrap_or_else(|| default.iter().map(|value| value.to_string()).collect())
}

fn default_data_dir() -> Option<PathBuf> {
    #[cfg(target_os = "windows")]
    {
        std::env::var("LOCALAPPDATA").ok().map(|value| {
            std::path::PathBuf::from(value)
                .join("CsAgent")
                .join("native")
        })
    }
    #[cfg(not(target_os = "windows"))]
    {
        std::env::current_dir().ok().map(|value| value.join("data"))
    }
}
