use crate::workflow::types::{DecisionRequest, DecisionResponse};

pub trait LlmClient: Send + Sync {
    fn complete(&self, system: &str, user: &str) -> Result<String, String>;
}

pub trait DecisionPublisher: Send + Sync {
    fn publish(&self, request: &DecisionRequest, response: &DecisionResponse)
        -> Result<(), String>;
}
