//! Fixed workflow: Prepare -> single LLM node -> Authorize & Verify -> Publish.

pub mod authorize;
pub mod llm;
pub mod ports;
pub mod prepare;
pub mod publish;
pub mod types;

use std::sync::Arc;

use thiserror::Error;

use crate::knowledge::KnowledgePack;
use crate::workflow::authorize::authorize_and_verify;
use crate::workflow::llm::propose;
use crate::workflow::ports::{DecisionPublisher, LlmClient};
use crate::workflow::prepare::prepare;
use crate::workflow::types::{DecisionRequest, DecisionResponse};

#[derive(Debug, Error)]
pub enum WorkflowError {
    #[error("publish failed: {0}")]
    Publish(String),
}

pub struct DecisionWorkflow {
    pub pack: Arc<KnowledgePack>,
    pub publisher: Arc<dyn DecisionPublisher>,
    pub llm: Option<Arc<dyn LlmClient>>,
}

impl DecisionWorkflow {
    pub fn new(
        pack: Arc<KnowledgePack>,
        publisher: Arc<dyn DecisionPublisher>,
        llm: Option<Arc<dyn LlmClient>>,
    ) -> Self {
        Self {
            pack,
            publisher,
            llm,
        }
    }

    pub fn run(&self, request: DecisionRequest) -> Result<DecisionResponse, WorkflowError> {
        let prepared = prepare(&self.pack, &request);
        let (proposal, llm_source) = propose(self.llm.as_deref(), &prepared);
        let mut verified = authorize_and_verify(&prepared, &proposal);
        if llm_source != "llm" {
            verified.used_fallback = true;
            if verified.fallback_template.is_none() {
                verified.fallback_template = verified.draft.clone();
            }
        }
        let decision_id = format!("dec_{}", uuid::Uuid::new_v4().simple());
        let signals = verified.signals.clone();
        let response = DecisionResponse::from_verified(
            decision_id,
            prepared.pack_version.clone(),
            prepared.policy.version.clone(),
            verified,
            signals,
            llm_source,
        );
        self.publisher
            .publish(&request, &response)
            .map_err(WorkflowError::Publish)?;
        Ok(response)
    }
}
