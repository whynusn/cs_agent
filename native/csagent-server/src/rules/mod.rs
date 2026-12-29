//! Deterministic policy pack, authorization kernel, and draft guardrails.

pub mod kernel;
pub mod model;
pub mod pack;

pub use kernel::{authorize, fallback_template, verify_draft, DraftVerification};
pub use model::{Action, DecisionPlan, LlmProposal, PriorState, Understanding, VerifiedResult};
pub use pack::PolicyPack;
