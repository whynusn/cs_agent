use std::sync::atomic::AtomicBool;
use std::sync::Arc;

use csagent_server::api::{serve, AppState};
use csagent_server::infra::{HttpLlmClient, ServerConfig, SqliteStore};
use csagent_server::knowledge::KnowledgePack;
use csagent_server::workflow::DecisionWorkflow;

fn main() {
    let config = ServerConfig::from_env();
    let store = match SqliteStore::open(&config.db_path) {
        Ok(store) => store,
        Err(error) => {
            eprintln!("csagent-server: failed to open sqlite store: {error}");
            std::process::exit(1);
        }
    };
    let pack = match &config.knowledge_pack {
        Some(path) => match KnowledgePack::load(path) {
            Ok(pack) => pack,
            Err(error) => {
                eprintln!("csagent-server: failed to load knowledge pack: {error}");
                std::process::exit(1);
            }
        },
        None => {
            eprintln!("csagent-server: CS_AGENT_KNOWLEDGE_PACK not set; starting with an empty knowledge pack");
            KnowledgePack::default()
        }
    };
    let pack = Arc::new(pack);
    let publisher: Arc<dyn csagent_server::workflow::ports::DecisionPublisher> =
        Arc::new(store.clone());
    let llm = HttpLlmClient::from_env()
        .map(|client| Arc::new(client) as Arc<dyn csagent_server::workflow::ports::LlmClient>);
    let llm_configured = llm.is_some();
    let workflow = Arc::new(DecisionWorkflow::new(Arc::clone(&pack), publisher, llm));
    let state = match AppState::with_options(
        workflow,
        store,
        pack,
        llm_configured,
        config.auth.clone(),
        config.push_ttl_secs,
    ) {
        Ok(state) => Arc::new(state),
        Err(error) => {
            eprintln!("csagent-server: failed to initialize state: {error}");
            std::process::exit(1);
        }
    };
    let shutdown = Arc::new(AtomicBool::new(false));
    eprintln!(
        "csagent-server: listening on {} (workers={}, knowledge_units={}, llm_configured={})",
        config.addr,
        config.workers,
        state.pack_snapshot().published_units().len(),
        llm_configured
    );
    if let Err(error) = serve(&config.addr, state, config.workers, shutdown) {
        eprintln!("csagent-server: server stopped: {error}");
        std::process::exit(1);
    }
}
