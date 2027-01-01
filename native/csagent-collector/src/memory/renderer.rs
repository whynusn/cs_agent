//! Background scanner for AliRender order-card traffic in private memory.

#[cfg(windows)]
use std::sync::Arc;

#[cfg(windows)]
use csagent_proto::PlatformEvent;

#[cfg(windows)]
use crate::config::CollectorConfig;
#[cfg(windows)]
use crate::normalize::dedup::SeenCache;
#[cfg(windows)]
use crate::normalize::order_cards::{scan_order_cards, OrderCardScanner};

#[cfg(windows)]
use super::regions::{open_matching_processes, regions};
#[cfg(windows)]
use windows::Win32::Foundation::CloseHandle;
#[cfg(windows)]
use windows::Win32::System::Diagnostics::Debug::ReadProcessMemory;

#[cfg(windows)]
const OVERLAP_BYTES: usize = 64 * 1024;

/// Multi-process AliRender scanner sharing the process-wide dedup cache.
#[cfg(windows)]
pub struct RendererCollector {
    seen: Arc<SeenCache>,
    scanner: OrderCardScanner,
    last_status: String,
}

#[cfg(windows)]
impl RendererCollector {
    /// Create a renderer collector sharing the bounded deduplication cache.
    pub fn new(seen: Arc<SeenCache>) -> Self {
        Self {
            seen,
            scanner: OrderCardScanner::new(),
            last_status: "starting".to_string(),
        }
    }

    /// Last human-readable renderer scan status (counts and sizes only).
    pub fn status(&self) -> &str {
        &self.last_status
    }

    /// Scan every matching AliRender process once.
    pub fn scan_once(&mut self, config: &CollectorConfig) -> Vec<PlatformEvent> {
        if !config.memory_enabled || !config.renderer_enabled {
            self.last_status = "renderer_disabled".to_string();
            return Vec::new();
        }
        if !config.json_parser_enabled {
            self.last_status = "json_parser_disabled".to_string();
            return Vec::new();
        }
        let targets = open_matching_processes(config, true);
        if targets.is_empty() {
            self.last_status = "renderer_not_found".to_string();
            return Vec::new();
        }
        let process_count = targets.len();
        let mut events = Vec::new();
        let mut scanned_bytes = 0u64;
        let mut region_count = 0usize;
        let mut scanned_process_count = 0usize;
        let chunk_size = config.max_chunk_bytes.max(64 * 1024);
        let mut buffer = vec![0u8; chunk_size];

        for (handle, process_id) in targets {
            if events.len() >= config.max_events_per_scan {
                unsafe {
                    let _ = CloseHandle(handle);
                }
                continue;
            }
            scanned_process_count += 1;
            let region_list = regions(&handle);
            region_count += region_list.len();
            'regions: for (base, size) in region_list {
                let mut offset = 0usize;
                while offset < size && events.len() < config.max_events_per_scan {
                    let read_size = chunk_size.min(size - offset);
                    let mut bytes_read = 0usize;
                    unsafe {
                        let ok = ReadProcessMemory(
                            handle,
                            (base + offset) as *const core::ffi::c_void,
                            buffer.as_mut_ptr().cast(),
                            read_size,
                            Some(&mut bytes_read),
                        );
                        if ok.is_err() || bytes_read == 0 {
                            break;
                        }
                    }
                    let valid = bytes_read;
                    scanned_bytes += valid as u64;
                    let chunk_base = base + offset;
                    scan_order_cards(
                        config,
                        &self.seen,
                        &buffer[..valid],
                        chunk_base as u64,
                        process_id,
                        &mut self.scanner,
                        &mut events,
                    );
                    let advance = valid.saturating_sub(OVERLAP_BYTES);
                    offset += advance;
                    if advance == 0 || valid < read_size {
                        break;
                    }
                    if events.len() >= config.max_events_per_scan {
                        break 'regions;
                    }
                }
            }
            unsafe {
                let _ = CloseHandle(handle);
            }
        }

        self.last_status = format!(
            "renderer processes={} scanned_pids={} regions={} scanned_kb={} events={} bindings={} pending={}",
            process_count,
            scanned_process_count,
            region_count,
            scanned_bytes / 1024,
            events.len(),
            self.scanner.binding_count(),
            self.scanner.pending_count()
        );
        for event in &mut events {
            if let Some(shop) = config.resolve_shop_for_event(event) {
                event.payload.shop_id = shop;
            }
        }
        events
    }
}

/// Non-Windows placeholder so orchestration compiles on development hosts.
#[cfg(not(windows))]
pub struct RendererCollector;

#[cfg(not(windows))]
impl RendererCollector {
    pub fn new(_seen: std::sync::Arc<crate::normalize::dedup::SeenCache>) -> Self {
        Self
    }

    pub fn status(&self) -> &'static str {
        "windows-only"
    }

    pub fn scan_once(
        &mut self,
        _config: &crate::config::CollectorConfig,
    ) -> Vec<csagent_proto::PlatformEvent> {
        Vec::new()
    }
}
