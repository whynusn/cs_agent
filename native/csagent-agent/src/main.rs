//! Native local backend and overlay entry point.
// Run as a native desktop process so the customer-service machine does not keep
// an empty console window alive.
#![cfg_attr(windows, windows_subsystem = "windows")]

mod config;
mod focus;
mod http;
mod overlay;
mod store;
mod time;

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

use config::AgentConfig;
use store::Store;

fn main() {
    let config = AgentConfig::from_env();
    let store = match Store::open(&config.database_path) {
        Ok(store) => Arc::new(store),
        Err(error) => {
            eprintln!("csagent-agent: open database failed: {error}");
            std::process::exit(2);
        }
    };

    let overlay_state = Arc::new(Mutex::new(overlay::OverlayState::default()));
    let focus_state = Arc::new(focus::FocusState::new());
    focus::spawn(
        config.clone(),
        store.clone(),
        focus_state.clone(),
        overlay_state.clone(),
    );
    let server_config = config.clone();
    let server_store = store.clone();
    let server_state = overlay_state.clone();
    let server_focus = focus_state.clone();
    let shutdown = Arc::new(AtomicBool::new(false));
    let server_shutdown = shutdown.clone();
    let server = std::thread::spawn(move || {
        if let Err(error) = http::serve(
            server_config,
            server_store,
            server_state,
            server_focus,
            server_shutdown,
        ) {
            eprintln!("csagent-agent: http server failed: {error}");
            std::process::exit(2);
        }
    });

    if let Err(error) = overlay::run(overlay_state) {
        eprintln!("csagent-agent: overlay failed: {error}");
        std::process::exit(3);
    }
    shutdown.store(true, Ordering::Release);
    let _ = server.join();
}
