//! Background scanner for AliRender order-card traffic in private memory.

#[cfg(windows)]
use std::collections::{HashMap, HashSet};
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
use super::patterns::{scan_chat_buffer, MESSAGE_PACK_SIGNATURE};
#[cfg(windows)]
use super::regions::{
    open_matching_processes, page_hash, process_cpu_time, process_working_set, regions,
};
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
    last_cpu: HashMap<u32, u64>,
    page_hashes: HashMap<(u32, usize), u64>,
}

#[cfg(windows)]
impl RendererCollector {
    /// Create a renderer collector sharing the bounded deduplication cache.
    pub fn new(seen: Arc<SeenCache>) -> Self {
        Self {
            seen,
            scanner: OrderCardScanner::new(),
            last_status: "starting".to_string(),
            last_cpu: HashMap::new(),
            page_hashes: HashMap::new(),
        }
    }

    /// Last human-readable renderer scan status (counts and sizes only).
    pub fn status(&self) -> &str {
        &self.last_status
    }

    /// Scan only renderer processes that consumed CPU since the previous scan.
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
            self.last_cpu.clear();
            self.last_status = "renderer_not_found".to_string();
            return Vec::new();
        }
        let process_count = targets.len();
        let mut current_pids = HashSet::with_capacity(process_count);
        let mut enriched = Vec::with_capacity(process_count);
        for (handle, process_id) in targets {
            current_pids.insert(process_id);
            let cpu_time = process_cpu_time(&handle);
            let working_set = process_working_set(&handle);
            enriched.push((handle, process_id, cpu_time, working_set));
        }
        self.last_cpu.retain(|pid, _| current_pids.contains(pid));
        self.page_hashes
            .retain(|(pid, _), _| current_pids.contains(pid));
        if self.last_cpu.is_empty() {
            for (handle, process_id, cpu_time, _) in enriched {
                self.last_cpu.insert(process_id, cpu_time);
                unsafe {
                    let _ = CloseHandle(handle);
                }
            }
            self.last_status = format!("renderer processes={process_count} baseline");
            return Vec::new();
        }

        let mut candidates = Vec::with_capacity(enriched.len());
        let mut active_count = 0usize;
        for (handle, process_id, cpu_time, working_set) in enriched {
            let previous = self.last_cpu.entry(process_id).or_insert(cpu_time);
            let delta = cpu_time.saturating_sub(*previous);
            if delta > 0 {
                active_count += 1;
            }
            candidates.push((delta, working_set, process_id, cpu_time, handle));
        }
        candidates.sort_by(|left, right| right.0.cmp(&left.0).then(right.1.cmp(&left.1)));

        let max_processes = config.renderer_max_processes.max(1);
        let mut selected = Vec::new();
        for candidate in candidates {
            if selected.len() < max_processes && candidate.0 > 0 {
                self.last_cpu.insert(candidate.2, candidate.3);
                selected.push(candidate);
            } else {
                unsafe {
                    let _ = CloseHandle(candidate.4);
                }
            }
        }
        if selected.is_empty() {
            self.last_status =
                format!("renderer processes={process_count} active={active_count} idle");
            return Vec::new();
        }

        let mut events = Vec::new();
        let mut scanned_bytes = 0u64;
        let mut region_count = 0usize;
        let mut scanned_process_count = 0usize;
        let chunk_size = config.max_chunk_bytes.max(64 * 1024);
        let mut buffer = vec![0u8; chunk_size];
        let mut chat_config = config.clone();
        for (_, _, process_id, _, handle) in selected {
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
                    let chunk = &buffer[..valid];
                    let hash = page_hash(chunk);
                    let key = (process_id, chunk_base);
                    if self.page_hashes.get(&key) != Some(&hash) {
                        self.page_hashes.insert(key, hash);
                        scan_order_cards(
                            config,
                            &self.seen,
                            chunk,
                            chunk_base as u64,
                            process_id,
                            &mut self.scanner,
                            &mut events,
                        );
                        if might_contain_chat(chunk) {
                            scan_chat_buffer(
                                &mut chat_config,
                                &self.seen,
                                chunk,
                                chunk_base as u64,
                                &mut events,
                            );
                        }
                    }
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
            "renderer processes={} active={} scanned_pids={} regions={} scanned_kb={} events={} bindings={} pending={}",
            process_count,
            active_count,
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

#[cfg(windows)]
fn might_contain_chat(bytes: &[u8]) -> bool {
    memchr::memmem::find(bytes, b"@cntaobao").is_some()
        || memchr::memmem::find(bytes, b".PNM").is_some()
        || memchr::memmem::find(bytes, b".\0P\0N\0M\0").is_some()
        || memchr::memmem::find(bytes, &MESSAGE_PACK_SIGNATURE).is_some()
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
