//! Versioned knowledge packs, deterministic retrieval, and evidence projection.

pub mod injection;
pub mod intents;
pub mod model;
pub mod retrieval;
pub mod service;

pub use injection::{knowledge_evidence, retrieval_query, Evidence, HistoryTurn, SlotEvidence};
pub use intents::{detect_intent, detect_intents};
pub use model::{KnowledgeError, KnowledgePack, KnowledgeUnit, SourceRef};
pub use retrieval::{detect_topic, retrieve, retrieve_by_intent, select_always_on};
pub use service::{KnowledgeService, KnowledgeServiceError};
