//! Low-memory Qianniu collector entry point.
// Run as a native desktop process so the customer-service machine does not keep
// an empty console window alive.
#![cfg_attr(windows, windows_subsystem = "windows")]
#![cfg_attr(not(windows), allow(dead_code))]

mod config;
mod events;
mod identity;
mod json_events;
#[cfg(windows)]
mod memory;
mod msgpack;
mod scan;
mod sender;

use config::CollectorConfig;
use sender::Sender;

fn main() {
    #[cfg_attr(not(windows), allow(unused_mut))]
    let mut config = CollectorConfig::from_env();
    let sender = Sender::new(config.clone());

    #[cfg(windows)]
    {
        let mut collector = memory::MemoryCollector::new();
        let mut first = true;
        let mut scans = 0u64;
        loop {
            scans = scans.saturating_add(1);
            let events = collector.scan_once(&mut config, first);
            if first || !events.is_empty() || scans % 30 == 0 {
                eprintln!("csagent-collector: scan={} {}", scans, collector.status());
            }
            first = false;
            if !events.is_empty() {
                if let Err(error) = sender.send(&events) {
                    eprintln!("csagent-collector: submit failed: {error}");
                }
            }
            std::thread::sleep(std::time::Duration::from_millis(config.scan_interval_ms));
        }
    }

    #[cfg(not(windows))]
    {
        let _ = sender;
        let _ = &config;
        eprintln!(
            "csagent-collector: Windows memory scanning is compiled only on Windows; running idle"
        );
        loop {
            std::thread::sleep(std::time::Duration::from_secs(60));
        }
    }
}
