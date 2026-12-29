use std::collections::HashSet;

use crate::knowledge::KnowledgeUnit;
use crate::rules::model::{Action, DecisionPlan, LlmProposal, PriorState};
use crate::rules::pack::PolicyPack;

const CONFIDENCE_FLOOR: f32 = 0.35;
const REJECT_TOKENS: &[&str] = &[
    "太少",
    "不行",
    "不同意",
    "不接受",
    "再加",
    "加点",
    "便宜点",
    "这点钱",
    "不够",
    "太少了吧",
    "还是少",
    "不愿意",
    "不想留",
    "凭什么只",
];
const RETURN_TOKENS: &[&str] = &["退货", "退款", "换货", "退掉"];
const INTERNAL_LEAK_MARKERS: &[&str] = &[
    "内部给AI",
    "不要原样发给客户",
    "给AI的执行指引",
    "场景处理策略",
    "全局回复风格：",
    "【本轮SOP",
    "SOPDirective",
];
const PROACTIVE_RETURN_PATTERNS: &[&str] = &[
    "退货方案",
    "办理退货",
    "安排退货",
    "给您退货",
    "帮您退货",
    "给你退货",
    "协商退货",
    "申请退货",
    "给您退款",
    "帮您退款",
    "给你退款",
    "给您退",
    "帮您退",
    "再提退货",
    "提退货",
    "走退货",
    "退货处理",
    "退款退货",
];

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DraftVerification {
    pub valid: bool,
    pub cleaned: String,
    pub signals: Vec<String>,
    pub reasons: Vec<String>,
}

pub fn fallback_template(action: Action) -> &'static str {
    match action {
        Action::Answer => "亲亲 您的问题我这边先帮您核实一下，稍后给您准确答复哈🙏",
        Action::AskClarification => "亲亲 麻烦您再补充一下具体情况，我帮您核实处理哈🙏",
        Action::EscalateHuman => "亲亲 您的问题我这边先帮您记录，稍后由人工客服进一步核实处理哈🙏",
        Action::Wait => "亲亲 我这边先帮您核实一下，请稍等哈🙏",
    }
}

fn dedup_push(target: &mut Vec<String>, seen: &mut HashSet<String>, value: &str) {
    let trimmed = value.trim();
    if trimmed.is_empty() {
        return;
    }
    if seen.insert(trimmed.to_string()) {
        target.push(trimmed.to_string());
    }
}

pub fn authorize(
    message: &str,
    proposal: &LlmProposal,
    candidates: &[KnowledgeUnit],
    policy: &PolicyPack,
    prior: &PriorState,
) -> DecisionPlan {
    let scenario = proposal.understanding.scenario.trim().to_string();
    let intent = {
        let raw = proposal.understanding.intent.trim();
        if raw.is_empty() {
            "general".to_string()
        } else {
            raw.to_string()
        }
    };
    let candidate_by_id: std::collections::HashMap<&str, &KnowledgeUnit> = candidates
        .iter()
        .map(|unit| (unit.knowledge_id.as_str(), unit))
        .collect();
    let mut evidence_ids = Vec::new();
    let mut seen_ids = HashSet::new();
    for id in &proposal.evidence_ids {
        if candidate_by_id.contains_key(id.as_str()) && seen_ids.insert(id.clone()) {
            evidence_ids.push(id.clone());
        }
    }

    let mut missing_facts: Vec<String> = proposal
        .understanding
        .missing_facts
        .iter()
        .map(|item| item.trim().to_string())
        .filter(|item| !item.is_empty())
        .collect();
    missing_facts.sort();
    missing_facts.dedup();

    let mut action = proposal.proposed_action;
    let mut reason = String::from("ok");
    if (scenario.is_empty() || scenario == "unknown") && action == Action::Answer {
        action = Action::AskClarification;
        reason = "scenario_unknown".to_string();
    }
    if proposal.understanding.confidence < CONFIDENCE_FLOOR && action == Action::Answer {
        action = Action::AskClarification;
        reason = "low_confidence".to_string();
    }
    if !missing_facts.is_empty() && action == Action::Answer {
        action = Action::AskClarification;
        reason = "missing_facts".to_string();
    }
    if action == Action::Answer && evidence_ids.is_empty() {
        action = Action::EscalateHuman;
        reason = "evidence_insufficient".to_string();
    }

    let customer_asked_return = RETURN_TOKENS.iter().any(|token| message.contains(token));
    let rejected = REJECT_TOKENS.iter().any(|token| message.contains(token));
    let same_scenario = !scenario.is_empty() && prior.scenario_intent == scenario;
    let prior_step = prior.step;
    let customer_rejected_offer = rejected && same_scenario && prior_step > 0;

    let mut step = if same_scenario && prior_step > 0 {
        prior_step
    } else {
        1
    };
    let mut ladder_index = if same_scenario && prior_step > 0 {
        prior.ladder_index
    } else {
        0
    };
    let mut return_unlocked = same_scenario && prior.return_unlocked;
    if customer_rejected_offer {
        if prior.at_ceiling || step >= 3 {
            step = 4;
            return_unlocked = true;
        } else {
            step = (step + 1).min(3);
            ladder_index = (ladder_index + 1).min(policy.ladder.len().saturating_sub(1));
        }
    }
    if same_scenario && prior.at_ceiling && customer_rejected_offer {
        step = 4;
        return_unlocked = true;
    }
    let base_band = policy
        .intent_bands
        .get(&scenario)
        .copied()
        .unwrap_or([25, 50]);
    let last_ladder = *policy.ladder.last().unwrap_or(&600);
    let band = match step {
        1 => base_band,
        2 => {
            let ladder_value = policy
                .ladder
                .get(ladder_index.min(policy.ladder.len().saturating_sub(1)))
                .copied()
                .unwrap_or(base_band[1]);
            [base_band[0], ladder_value.max(base_band[0])]
        }
        _ => [300.min(last_ladder), last_ladder],
    };

    let mut constraints = Vec::new();
    let mut risk_flags = Vec::new();
    let mut seen_constraints = HashSet::new();
    let mut seen_risks = HashSet::new();
    for id in &evidence_ids {
        if let Some(unit) = candidate_by_id.get(id.as_str()) {
            for constraint in &unit.constraints {
                dedup_push(&mut constraints, &mut seen_constraints, constraint);
            }
            for flag in &unit.risk_flags {
                dedup_push(&mut risk_flags, &mut seen_risks, flag);
            }
        }
    }
    for flag in &proposal.risk_flags {
        dedup_push(&mut risk_flags, &mut seen_risks, flag);
    }
    risk_flags.sort();

    DecisionPlan {
        scenario,
        intent,
        action,
        step,
        band,
        ladder: policy.ladder.clone(),
        max_chars: policy.max_chars,
        forbidden_phrases: policy.forbidden_phrases.clone(),
        preferred_alternative: policy.preferred_alternative.clone(),
        forbid_amount_fabrication: policy.forbid_amount_fabrication,
        return_unlocked,
        customer_asked_return,
        evidence_ids,
        constraints,
        risk_flags,
        missing_facts,
        reason,
    }
}

fn has_fabricated_amount(text: &str) -> bool {
    let chars: Vec<char> = text.chars().collect();
    for (index, ch) in chars.iter().enumerate() {
        if !ch.is_ascii_digit() {
            continue;
        }
        let mut probe = index + 1;
        while probe < chars.len() && chars[probe].is_whitespace() {
            probe += 1;
        }
        if probe < chars.len() && chars[probe] == '元' {
            return true;
        }
    }
    false
}

pub fn verify_draft(draft: &str, plan: &DecisionPlan, policy: &PolicyPack) -> DraftVerification {
    let mut cleaned = draft.trim().to_string();
    let mut signals = Vec::new();

    if cleaned.is_empty() {
        return DraftVerification {
            valid: false,
            cleaned,
            signals,
            reasons: vec!["empty_draft".to_string()],
        };
    }
    if INTERNAL_LEAK_MARKERS
        .iter()
        .any(|marker| cleaned.contains(marker))
    {
        return DraftVerification {
            valid: false,
            cleaned,
            signals,
            reasons: vec!["internal_leak".to_string()],
        };
    }
    let mut replaced = false;
    for phrase in &plan.forbidden_phrases {
        if !phrase.is_empty() && cleaned.contains(phrase) {
            let alternative = if policy.preferred_alternative.is_empty() {
                "按您当时选的款式给您安排"
            } else {
                policy.preferred_alternative.as_str()
            };
            cleaned = cleaned.replace(phrase, alternative);
            replaced = true;
        }
    }
    if replaced {
        signals.push("GUARDRAIL_PHRASE_REPLACED".to_string());
    }
    if policy.forbid_proactive_return
        && !plan.customer_asked_return
        && !plan.return_unlocked
        && PROACTIVE_RETURN_PATTERNS
            .iter()
            .any(|pattern| cleaned.contains(pattern))
    {
        return DraftVerification {
            valid: false,
            cleaned,
            signals,
            reasons: vec!["proactive_return".to_string()],
        };
    }
    if plan.forbid_amount_fabrication && has_fabricated_amount(&cleaned) {
        return DraftVerification {
            valid: false,
            cleaned,
            signals,
            reasons: vec!["fabricated_amount".to_string()],
        };
    }
    if cleaned.trim().is_empty() {
        return DraftVerification {
            valid: false,
            cleaned,
            signals,
            reasons: vec!["empty_after_sanitize".to_string()],
        };
    }
    DraftVerification {
        valid: true,
        cleaned,
        signals,
        reasons: Vec::new(),
    }
}
