use std::env;
use std::path::PathBuf;

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct CollectorTokenBinding {
    pub token: String,
    pub shop_id: String,
}

impl CollectorTokenBinding {
    pub fn bound_shop(&self) -> Option<&str> {
        let shop = self.shop_id.trim();
        if shop.is_empty() || shop == "*" {
            None
        } else {
            Some(shop)
        }
    }
}

#[derive(Debug, Clone, Default)]
pub struct AuthConfig {
    pub collector_token: String,
    pub collector_tokens: Vec<CollectorTokenBinding>,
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

pub fn parse_collector_token_bindings(raw: &str) -> Vec<CollectorTokenBinding> {
    raw.split([',', ';', '\n'])
        .filter_map(|entry| {
            let entry = entry.trim();
            if entry.is_empty() {
                return None;
            }
            let (token, shop) = entry.split_once('=').unwrap_or((entry, ""));
            let token = token.trim();
            if token.is_empty() {
                return None;
            }
            let shop = shop.trim();
            Some(CollectorTokenBinding {
                token: token.to_string(),
                shop_id: if shop == "*" {
                    String::new()
                } else {
                    shop.to_string()
                },
            })
        })
        .collect()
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
        let collector_tokens = env::var("CS_AGENT_COLLECTOR_TOKENS")
            .map(|raw| parse_collector_token_bindings(&raw))
            .unwrap_or_default();
        let auth = AuthConfig {
            collector_token: env_trimmed("CS_AGENT_COLLECTOR_TOKEN").unwrap_or_default(),
            collector_tokens,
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_collector_token_bindings_with_bound_and_wildcard_tokens() {
        let bindings = parse_collector_token_bindings(
            "token-a=391610546, token-b = 222222 ; token-wild=* ,bad",
        );
        assert_eq!(
            bindings,
            vec![
                CollectorTokenBinding {
                    token: "token-a".to_string(),
                    shop_id: "391610546".to_string(),
                },
                CollectorTokenBinding {
                    token: "token-b".to_string(),
                    shop_id: "222222".to_string(),
                },
                CollectorTokenBinding {
                    token: "token-wild".to_string(),
                    shop_id: String::new(),
                },
                CollectorTokenBinding {
                    token: "bad".to_string(),
                    shop_id: String::new(),
                },
            ]
        );
        assert_eq!(bindings[0].bound_shop(), Some("391610546"));
        assert_eq!(bindings[2].bound_shop(), None);
    }
}
