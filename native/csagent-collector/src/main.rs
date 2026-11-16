//! Low-memory Qianniu collector entry point.
//!
//! Run as a native desktop process so the customer-service machine does not
//! keep an empty console window alive.
#![cfg_attr(windows, windows_subsystem = "windows")]
// Several parsers and operational helpers are exercised only by the Windows
// binary or tests; keep the shared Linux test build warning-clean.
#![allow(dead_code)]

mod app;
mod config;
mod events;
mod identity;
mod json_events;
mod logging;
#[cfg(windows)]
mod memory;

#[cfg(not(windows))]
mod memory {
    use std::sync::Arc;

    use csagent_proto::PlatformEvent;

    use crate::config::CollectorConfig;
    use crate::seen::SeenCache;

    /// Non-Windows placeholder so the orchestration code remains testable.
    pub struct MemoryCollector;

    impl MemoryCollector {
        pub fn new(_seen: Arc<SeenCache>) -> Self {
            Self
        }

        pub fn status(&self) -> &'static str {
            "windows-only"
        }

        pub fn should_force_full(&self, _full_scan_interval_ms: u64) -> bool {
            false
        }

        pub fn scan_once(
            &mut self,
            _config: &mut CollectorConfig,
            _force_full: bool,
        ) -> Vec<PlatformEvent> {
            Vec::new()
        }
    }
}
mod metrics;
mod msgpack;
mod outbox;
mod scan;
mod seen;
mod sender;
mod single_instance;
mod triggers;

use app::CollectorApp;

fn main() {
    let arguments: Vec<String> = std::env::args().skip(1).collect();
    let config = config::CollectorConfig::load(&arguments);
    let mut application = CollectorApp::new(config);
    if !application.try_acquire_single_instance() {
        std::process::exit(1);
    }
    application.load_persisted_events();
    install_shutdown_handler(application.shutdown_flag());
    application.run();
}

#[cfg(windows)]
fn install_shutdown_handler(flag: std::sync::Arc<std::sync::atomic::AtomicBool>) {
    use std::sync::OnceLock;
    use windows::core::BOOL;
    use windows::Win32::System::Console::{SetConsoleCtrlHandler, CTRL_CLOSE_EVENT, CTRL_C_EVENT};

    static FLAG: OnceLock<std::sync::Arc<std::sync::atomic::AtomicBool>> = OnceLock::new();
    let _ = FLAG.set(flag);
    unsafe extern "system" fn handler(_event: u32) -> BOOL {
        if _event == CTRL_C_EVENT || _event == CTRL_CLOSE_EVENT {
            if let Some(flag) = FLAG.get() {
                flag.store(false, std::sync::atomic::Ordering::SeqCst);
            }
        }
        true.into()
    }
    unsafe {
        let _ = SetConsoleCtrlHandler(Some(handler), true);
    }
}

#[cfg(not(windows))]
fn install_shutdown_handler(_flag: std::sync::Arc<std::sync::atomic::AtomicBool>) {}
