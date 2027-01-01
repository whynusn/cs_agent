//! IO adapters: SQLite, HTTP LLM gateway, and environment configuration.

pub mod config;
pub mod llm;
pub mod store;

pub use config::{AuthConfig, CollectorTokenBinding, ServerConfig};
pub use llm::HttpLlmClient;
pub use store::{SessionRecord, SqliteStore, StoreError};
