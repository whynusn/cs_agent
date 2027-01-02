//! Minimal Rust backend core for CS Agent.
//!
//! The crate is deliberately a single process with five modules:
//! `workflow` orchestrates Prepare -> LLM -> Authorize & Verify -> Publish,
//! `rules` owns deterministic policy/guardrails, `knowledge` owns packs and
//! retrieval/injection, `infra` owns SQLite/HTTP/LLM IO, and `api` exposes the
//! minimal HTTP surface.

#![forbid(unsafe_code)]

pub mod api;
pub mod infra;
pub mod knowledge;
pub mod rules;
pub mod workflow;
