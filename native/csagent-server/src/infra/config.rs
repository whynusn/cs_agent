use std::env;
use std::path::PathBuf;

#[derive(Debug, Clone)]
pub struct ServerConfig {
    pub addr: String,
    pub db_path: PathBuf,
    pub knowledge_pack: Option<PathBuf>,
    pub workers: usize,
}

impl ServerConfig {
    pub fn from_env() -> Self {
        let addr = env::var("CS_AGENT_SERVER_ADDR")
            .ok()
            .filter(|value| !value.trim().is_empty())
            .unwrap_or_else(|| "127.0.0.1:8765".to_string());
        let db_path = env::var("CS_AGENT_DB_PATH")
            .ok()
            .filter(|value| !value.trim().is_empty())
            .map(PathBuf::from)
            .unwrap_or_else(|| PathBuf::from("data/cs_agent.sqlite3"));
        let knowledge_pack = env::var("CS_AGENT_KNOWLEDGE_PACK")
            .ok()
            .filter(|value| !value.trim().is_empty())
            .map(PathBuf::from);
        let workers = env::var("CS_AGENT_SERVER_WORKERS")
            .ok()
            .and_then(|value| value.parse::<usize>().ok())
            .unwrap_or(4)
            .clamp(1, 32);
        Self {
            addr,
            db_path,
            knowledge_pack,
            workers,
        }
    }
}
