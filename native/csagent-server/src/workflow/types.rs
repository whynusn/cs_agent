use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::knowledge::{Evidence, HistoryTurn, KnowledgeUnit};
use crate::rules::{Action, DecisionPlan, PriorState, VerifiedResult};

fn default_tenant() -> String {
    "default".to_string()
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct DecisionRequest {
    #[serde(default = "default_tenant")]
    pub tenant_id: String,
    #[serde(default)]
    pub shop_id: Option<String>,
    #[serde(default)]
    pub product_ids: Vec<String>,
    #[serde(default)]
    pub conversation_id: Option<String>,
    pub message: String,
    #[serde(default)]
    pub history: Vec<HistoryTurn>,
    #[serde(default)]
    pub facts: Vec<Value>,
    #[serde(default)]
    pub prior_state: PriorState,
}

#[derive(Debug, Clone)]
pub struct PreparedContext {
    pub request: DecisionRequest,
    pub pack_version: String,
    pub policy: crate::rules::PolicyPack,
    pub always_on: Vec<KnowledgeUnit>,
    pub candidates: Vec<KnowledgeUnit>,
    pub evidence: Vec<Evidence>,
    pub query: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DecisionResponse {
    pub decision_id: String,
    pub pack_version: String,
    pub policy_version: String,
    pub action: Action,
    pub draft: Option<String>,
    pub fallback_template: Option<String>,
    pub used_fallback: bool,
    pub scenario: String,
    pub intent: String,
    pub step: u8,
    pub band: [i64; 2],
    pub ladder: Vec<i64>,
    pub evidence_ids: Vec<String>,
    pub constraints: Vec<String>,
    pub risk_flags: Vec<String>,
    pub missing_facts: Vec<String>,
    pub signals: Vec<String>,
    pub llm_source: String,
    pub decision_reason: String,
}

impl DecisionResponse {
    pub fn from_verified(
        decision_id: String,
        pack_version: String,
        policy_version: String,
        verified: VerifiedResult,
        signals: Vec<String>,
        llm_source: String,
    ) -> Self {
        let DecisionPlan {
            scenario,
            intent,
            action,
            step,
            band,
            ladder,
            evidence_ids,
            constraints,
            risk_flags,
            missing_facts,
            reason,
            ..
        } = verified.decision;
        Self {
            decision_id,
            pack_version,
            policy_version,
            action,
            draft: verified.draft,
            fallback_template: verified.fallback_template,
            used_fallback: verified.used_fallback,
            scenario,
            intent,
            step,
            band,
            ladder,
            evidence_ids,
            constraints,
            risk_flags,
            missing_facts,
            signals,
            llm_source,
            decision_reason: reason,
        }
    }
}
