use crate::rules::{authorize, fallback_template, verify_draft, Action, VerifiedResult};
use crate::workflow::types::PreparedContext;

pub fn authorize_and_verify(
    prepared: &PreparedContext,
    proposal: &crate::rules::LlmProposal,
) -> VerifiedResult {
    let plan = authorize(
        &prepared.request.message,
        proposal,
        &prepared.candidates,
        &prepared.policy,
        &prepared.request.prior_state,
    );
    if plan.action == Action::Answer {
        if let Some(draft) = proposal.draft.as_deref() {
            let verification = verify_draft(draft, &plan, &prepared.policy);
            if verification.valid {
                return VerifiedResult {
                    decision: plan,
                    draft: Some(verification.cleaned),
                    fallback_template: None,
                    used_fallback: false,
                    signals: verification.signals,
                };
            }
            let mut signals = verification.signals;
            signals.extend(
                verification
                    .reasons
                    .iter()
                    .map(|reason| format!("FALLBACK_{}", reason.to_uppercase())),
            );
            let fallback = fallback_template(plan.action).to_string();
            return VerifiedResult {
                decision: plan,
                draft: Some(fallback.clone()),
                fallback_template: Some(fallback),
                used_fallback: true,
                signals,
            };
        }
        let fallback = fallback_template(plan.action).to_string();
        return VerifiedResult {
            decision: plan,
            draft: Some(fallback.clone()),
            fallback_template: Some(fallback),
            used_fallback: true,
            signals: vec!["FALLBACK_EMPTY_DRAFT".to_string()],
        };
    }
    let fallback = fallback_template(plan.action).to_string();
    let mut signals = Vec::new();
    if plan.reason != "ok" {
        signals.push(format!("POLICY_{}", plan.reason.to_uppercase()));
    }
    VerifiedResult {
        decision: plan,
        draft: Some(fallback.clone()),
        fallback_template: Some(fallback),
        used_fallback: true,
        signals,
    }
}
