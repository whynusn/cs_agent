//! Normalization of raw Qianniu artifacts into canonical platform events.
//!
//! Raw sources are MessagePack records and JSON-like chat records found in
//! process memory; each parser here produces deduplicated `PlatformEvent`s
//! with canonical buyer/operator identities.

pub mod attachments;
pub mod dedup;
pub mod fact_events;
pub mod identity;
pub mod json_events;
pub mod msgpack;
pub mod msgpack_events;
pub mod order_cards;
