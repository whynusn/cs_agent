use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq, Default)]
#[serde(rename_all = "snake_case")]
pub enum Action {
    Answer,
    #[default]
    AskClarification,
    EscalateHuman,
    Wait,
}

impl Action {
    pub fn as_str(self) -> &'static str {
        match self {
            Action::Answer => "answer",
            Action::AskClarification => "ask_clarification",
            Action::EscalateHuman => "escalate_human",
            Action::Wait => "wait",
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, Default)]
pub struct PriorState {
    #[serde(default)]
    pub scenario_intent: String,
    #[serde(default)]
    pub intent: String,
    #[serde(default)]
    pub step: u8,
    #[serde(default)]
    pub at_ceiling: bool,
    #[serde(default)]
    pub ladder_index: usize,
    #[serde(default)]
    pub rejections: u32,
    #[serde(default)]
    pub return_unlocked: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize, Default, PartialEq)]
pub struct Understanding {
    #[serde(default)]
    pub scenario: String,
    #[serde(default)]
    pub intent: String,
    #[serde(default)]
    pub confidence: f32,
    #[serde(default)]
    pub missing_facts: Vec<String>,
    #[serde(default)]
    pub ambiguities: Vec<String>,
    #[serde(default)]
    pub evidence_spans: Vec<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, Default, PartialEq)]
pub struct LlmProposal {
    #[serde(default)]
    pub understanding: Understanding,
    #[serde(default)]
    pub proposed_action: Action,
    #[serde(default)]
    pub evidence_ids: Vec<String>,
    #[serde(default)]
    pub draft: Option<String>,
    #[serde(default)]
    pub risk_flags: Vec<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct DecisionPlan {
    pub scenario: String,
    pub intent: String,
    pub action: Action,
    pub step: u8,
    pub band: [i64; 2],
    pub ladder: Vec<i64>,
    pub max_chars: usize,
    pub forbidden_phrases: Vec<String>,
    pub preferred_alternative: String,
    pub forbid_amount_fabrication: bool,
    pub return_unlocked: bool,
    pub customer_asked_return: bool,
    pub evidence_ids: Vec<String>,
    pub constraints: Vec<String>,
    pub risk_flags: Vec<String>,
    pub missing_facts: Vec<String>,
    pub reason: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct VerifiedResult {
    pub decision: DecisionPlan,
    pub draft: Option<String>,
    pub fallback_template: Option<String>,
    pub used_fallback: bool,
    pub signals: Vec<String>,
}
