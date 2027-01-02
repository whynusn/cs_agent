use std::env;
use std::time::Duration;

use serde_json::{json, Value};

use crate::workflow::ports::LlmClient;

pub struct HttpLlmClient {
    base_url: String,
    api_key: Option<String>,
    model: String,
    agent: ureq::Agent,
}

impl HttpLlmClient {
    pub fn from_env() -> Option<Self> {
        let base_url = env::var("CS_AGENT_LLM_BASE_URL")
            .ok()?
            .trim()
            .trim_end_matches('/')
            .to_string();
        if base_url.is_empty() {
            return None;
        }
        let model = env::var("CS_AGENT_LLM_MODEL")
            .ok()
            .map(|value| value.trim().to_string())
            .filter(|value| !value.is_empty())
            .unwrap_or_else(|| "default".to_string());
        let api_key = env::var("CS_AGENT_LLM_API_KEY")
            .ok()
            .map(|value| value.trim().to_string())
            .filter(|value| !value.is_empty());
        let timeout_secs = env::var("CS_AGENT_LLM_TIMEOUT_SECS")
            .ok()
            .and_then(|value| value.parse::<u64>().ok())
            .unwrap_or(20)
            .clamp(1, 120);
        let agent = ureq::AgentBuilder::new()
            .timeout(Duration::from_secs(timeout_secs))
            .max_idle_connections(4)
            .build();
        Some(Self {
            base_url,
            api_key,
            model,
            agent,
        })
    }

    fn endpoint(&self) -> String {
        if self.base_url.ends_with("/chat/completions") {
            self.base_url.clone()
        } else {
            format!("{}/chat/completions", self.base_url)
        }
    }
}

impl LlmClient for HttpLlmClient {
    fn complete(&self, system: &str, user: &str) -> Result<String, String> {
        let body = json!({
            "model": self.model,
            "messages": [
                {"role": "system", "content": system},
                {"role": "user", "content": user}
            ],
            "temperature": 0
        });
        let mut request = self
            .agent
            .post(&self.endpoint())
            .set("Content-Type", "application/json");
        if let Some(api_key) = &self.api_key {
            request = request.set("Authorization", &format!("Bearer {api_key}"));
        }
        match request.send_json(body) {
            Ok(response) => {
                let value: Value = response
                    .into_json()
                    .map_err(|error| format!("invalid LLM response JSON: {error}"))?;
                extract_content(&value)
                    .ok_or_else(|| "LLM response missing choices[0].message.content".to_string())
            }
            Err(ureq::Error::Status(code, response)) => {
                let text = response.into_string().unwrap_or_default();
                let short: String = text.chars().take(300).collect();
                Err(format!("LLM HTTP {code}: {short}"))
            }
            Err(error) => Err(format!("LLM transport error: {error}")),
        }
    }
}

fn extract_content(value: &Value) -> Option<String> {
    let content = value.pointer("/choices/0/message/content")?;
    if let Some(text) = content.as_str() {
        return Some(text.to_string());
    }
    let parts = content.as_array()?;
    let joined: String = parts
        .iter()
        .filter_map(|part| part.get("text").and_then(Value::as_str))
        .collect::<Vec<_>>()
        .join("");
    (!joined.is_empty()).then_some(joined)
}
