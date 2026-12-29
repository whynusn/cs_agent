use std::env;
use std::path::PathBuf;

#[derive(Debug, Clone, Default)]
pub struct AuthConfig {
    pub collector_token: String,
    pub collector_ids: Vec<String>,
    pub collector_shop_id: String,
    pub overlay_token: String,
    pub api_token: String,
}

#[derive(Debug, Clone)]
pub struct ServerConfig {
    pub addr: String,
    pub db_path: PathBuf,
    pub knowledge_pack: Option<PathBuf>,
    pub workers: usize,
    pub push_ttl_secs: u64,
    pub auth: AuthConfig,
}

fn env_trimmed(name: &str) -> Option<String> {
    env::var(name)
        .ok()
        .map(|value| value.trim().to_string())
        .filter(|value| !value.is_empty())
}

impl ServerConfig {
    pub fn from_env() -> Self {
        let addr =
            env_trimmed("CS_AGENT_SERVER_ADDR").unwrap_or_else(|| "127.0.0.1:8765".to_string());
        let db_path = env_trimmed("CS_AGENT_DB_PATH")
            .map(PathBuf::from)
            .unwrap_or_else(|| PathBuf::from("data/cs_agent.sqlite3"));
        let knowledge_pack = env_trimmed("CS_AGENT_KNOWLEDGE_PACK").map(PathBuf::from);
        let workers = env::var("CS_AGENT_SERVER_WORKERS")
            .ok()
            .and_then(|value| value.parse::<usize>().ok())
            .unwrap_or(4)
            .clamp(1, 32);
        let push_ttl_secs = env::var("CS_AGENT_PUSH_TTL_S")
            .ok()
            .and_then(|value| value.parse::<u64>().ok())
            .unwrap_or(30)
            .clamp(5, 3600);
        let collector_ids = env::var("CS_AGENT_COLLECTOR_IDS")
            .unwrap_or_default()
            .split(',')
            .map(str::trim)
            .filter(|value| !value.is_empty())
            .map(str::to_string)
            .collect();
        let auth = AuthConfig {
            collector_token: env_trimmed("CS_AGENT_COLLECTOR_TOKEN").unwrap_or_default(),
            collector_ids,
            collector_shop_id: env_trimmed("CS_AGENT_COLLECTOR_SHOP_ID").unwrap_or_default(),
            overlay_token: env_trimmed("CS_AGENT_OVERLAY_TOKEN").unwrap_or_default(),
            api_token: env_trimmed("CS_AGENT_API_TOKEN").unwrap_or_default(),
        };
        Self {
            addr,
            db_path,
            knowledge_pack,
            workers,
            push_ttl_secs,
            auth,
        }
    }
}
