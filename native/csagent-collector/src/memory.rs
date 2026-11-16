//! Windows process-memory collector.
//!
//! The collector reads bounded chunks, drops buffers immediately after parsing,
//! and keeps only event IDs for deduplication. A full scan establishes a bounded
//! hot window; later scans read only that window and skip unchanged pages.

use std::collections::HashMap;
use std::sync::Arc;
use std::time::Instant;

use csagent_proto::PlatformEvent;
use windows::Win32::Foundation::{CloseHandle, HANDLE};
use windows::Win32::System::Diagnostics::Debug::ReadProcessMemory;
use windows::Win32::System::Diagnostics::ToolHelp::{
    CreateToolhelp32Snapshot, Process32FirstW, Process32NextW, PROCESSENTRY32W, TH32CS_SNAPPROCESS,
};
use windows::Win32::System::Memory::{
    VirtualQueryEx, MEMORY_BASIC_INFORMATION, MEM_COMMIT, MEM_PRIVATE, PAGE_EXECUTE_READ,
    PAGE_EXECUTE_READWRITE, PAGE_PROTECTION_FLAGS, PAGE_READONLY, PAGE_READWRITE, PAGE_WRITECOPY,
};
use windows::Win32::System::ProcessStatus::{GetProcessMemoryInfo, PROCESS_MEMORY_COUNTERS};
use windows::Win32::System::Threading::{OpenProcess, PROCESS_QUERY_INFORMATION, PROCESS_VM_READ};

use crate::config::CollectorConfig;
use crate::metrics;
use crate::scan::scan_buffer;
use crate::seen::SeenCache;

const MIB: usize = 1024 * 1024;
const MAX_REGION_BYTES: usize = 1024 * MIB;

/// Active process handle and scan bookkeeping.
pub struct MemoryCollector {
    seen: Arc<SeenCache>,
    page_hashes: HashMap<usize, u64>,
    last_full_scan: Instant,
    hot_region: Option<(usize, usize)>,
    last_status: String,
    last_regions: usize,
    last_scanned_bytes: u64,
}

#[derive(Debug, Clone, Copy, Default)]
struct RegionHits {
    minimum_address: u64,
    maximum_address: u64,
    maximum_sequence: u64,
    hits: usize,
}

impl MemoryCollector {
    /// Create a collector sharing the process-wide bounded deduplication cache.
    pub fn new(seen: Arc<SeenCache>) -> Self {
        Self {
            seen,
            page_hashes: HashMap::new(),
            last_full_scan: Instant::now() - std::time::Duration::from_secs(3600),
            hot_region: None,
            last_status: "starting".to_string(),
            last_regions: 0,
            last_scanned_bytes: 0,
        }
    }

    /// Last human-readable scan status.
    pub fn status(&self) -> &str {
        &self.last_status
    }

    /// Whether enough time has passed for a full recovery scan.
    pub fn should_force_full(&self, full_scan_interval_ms: u64) -> bool {
        self.hot_region.is_none()
            || self.last_full_scan.elapsed().as_millis() as u64 >= full_scan_interval_ms
    }

    /// Scan once.  A full scan is forced on the first call and periodically.
    pub fn scan_once(
        &mut self,
        config: &mut CollectorConfig,
        force_full: bool,
    ) -> Vec<PlatformEvent> {
        if !config.memory_enabled {
            self.last_status = "memory_disabled".to_string();
            return Vec::new();
        }
        let full_scan = force_full
            || self.last_full_scan.elapsed().as_millis() as u64 >= config.full_scan_interval_ms;
        let Some((handle, process_id)) = open_target(config) else {
            self.reset_state("target_not_found");
            return Vec::new();
        };

        if full_scan {
            self.last_full_scan = Instant::now();
            self.page_hashes.clear();
            self.hot_region = None;
        }
        let region_list = if full_scan {
            regions(&handle)
        } else {
            self.hot_region
                .map(|region| vec![region])
                .unwrap_or_default()
        };

        let mut events = Vec::new();
        let mut scanned_bytes = 0u64;
        let mut candidate: Option<(usize, usize, RegionHits)> = None;
        crate::scan::reset_stats();

        for &(base, size) in &region_list {
            let before = events.len();
            let scanned = read_and_scan(
                config,
                &mut self.seen,
                &mut self.page_hashes,
                &handle,
                base,
                size,
                full_scan,
                &mut events,
                &mut scanned_bytes,
            );
            if let Some(hits) = region_hits(&events[before..], base as u64) {
                let replace = candidate.as_ref().map_or(true, |(_, old_size, old_hits)| {
                    hits.maximum_sequence > old_hits.maximum_sequence
                        || (hits.maximum_sequence == old_hits.maximum_sequence && size > *old_size)
                });
                if replace {
                    candidate = Some((base, size, hits));
                }
            }
            if scanned && candidate.is_none() {
                // Even without accepted events, a region with fresh page changes is
                // preferable to having no hot window at all.
                candidate = Some((base, size, RegionHits::default()));
            }
            if events.len() >= config.max_events_per_scan {
                break;
            }
        }

        if full_scan {
            self.hot_region = candidate
                .as_ref()
                .and_then(|(base, size, hits)| hot_window(*base, *size, hits, config));
        }
        self.last_regions = region_list.len();
        self.last_scanned_bytes = scanned_bytes;
        let stats = crate::scan::stats();
        self.last_status = format!(
            "{} pid={} regions={} scanned_kb={} hot={} events={} msg_candidates={} msg_events={} json_candidates={} json_events={} sig_candidates={} sig_events={}",
            if full_scan { "full" } else { "hot" },
            process_id,
            self.last_regions,
            scanned_bytes / 1024,
            self.hot_region.is_some(),
            events.len(),
            stats.msgpack_candidates,
            stats.msgpack_events,
            stats.json_candidates,
            stats.json_events,
            stats.signature_candidates,
            stats.signature_events
        );
        metrics::global().record_scan(full_scan);

        unsafe {
            let _ = CloseHandle(handle);
        }
        events
    }

    fn reset_state(&mut self, reason: &str) {
        self.page_hashes.clear();
        self.hot_region = None;
        self.last_regions = 0;
        self.last_scanned_bytes = 0;
        self.last_status = reason.to_string();
    }
}

fn open_target(config: &CollectorConfig) -> Option<(HANDLE, u32)> {
    unsafe {
        let snapshot = CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0).ok()?;
        let mut entry = PROCESSENTRY32W {
            dwSize: std::mem::size_of::<PROCESSENTRY32W>() as u32,
            ..Default::default()
        };
        let mut best: Option<(HANDLE, u32, u64)> = None;
        if Process32FirstW(snapshot, &mut entry).is_ok() {
            loop {
                let image = String::from_utf16_lossy(
                    entry
                        .szExeFile
                        .split(|value| *value == 0)
                        .next()
                        .unwrap_or(&[]),
                );
                if config.matches_process_name(&image) {
                    if let Ok(handle) = OpenProcess(
                        PROCESS_QUERY_INFORMATION | PROCESS_VM_READ,
                        false,
                        entry.th32ProcessID,
                    ) {
                        let working_set = process_working_set(&handle);
                        let replace = best
                            .as_ref()
                            .map(|(_, _, old_size)| working_set > *old_size)
                            .unwrap_or(true);
                        if replace {
                            if let Some((old_handle, _, _)) = best.take() {
                                let _ = CloseHandle(old_handle);
                            }
                            best = Some((handle, entry.th32ProcessID, working_set));
                        } else {
                            let _ = CloseHandle(handle);
                        }
                    }
                }
                if Process32NextW(snapshot, &mut entry).is_err() {
                    break;
                }
            }
        }
        let _ = CloseHandle(snapshot);
        best.map(|(handle, process_id, _)| (handle, process_id))
    }
}

fn process_working_set(handle: &HANDLE) -> u64 {
    let mut counters = PROCESS_MEMORY_COUNTERS::default();
    counters.cb = std::mem::size_of::<PROCESS_MEMORY_COUNTERS>() as u32;
    unsafe {
        if GetProcessMemoryInfo(*handle, &mut counters, counters.cb).is_ok() {
            counters.WorkingSetSize as u64
        } else {
            0
        }
    }
}

fn regions(handle: &HANDLE) -> Vec<(usize, usize)> {
    let mut result = Vec::new();
    let mut address = 0x10000usize;
    unsafe {
        while address < 0x0000_7fff_ffff_ffff {
            let mut info = MEMORY_BASIC_INFORMATION::default();
            let written = VirtualQueryEx(
                *handle,
                Some(address as *const core::ffi::c_void),
                &mut info,
                std::mem::size_of::<MEMORY_BASIC_INFORMATION>(),
            );
            if written == 0 {
                break;
            }
            let base = info.BaseAddress as usize;
            let size = info.RegionSize as usize;
            if size == 0 {
                break;
            }
            if is_readable_private(&info) && size >= MIB && size <= MAX_REGION_BYTES {
                result.push((base, size));
            }
            address = base.saturating_add(size);
            if address <= 0x10000 {
                break;
            }
        }
    }
    result
}

fn is_readable_private(info: &MEMORY_BASIC_INFORMATION) -> bool {
    let committed = (info.State & MEM_COMMIT) == MEM_COMMIT;
    let private = (info.Type & MEM_PRIVATE) == MEM_PRIVATE;
    let protect = info.Protect & !PAGE_PROTECTION_FLAGS(0x100);
    let readable = [
        PAGE_READONLY.0,
        PAGE_READWRITE.0,
        PAGE_WRITECOPY.0,
        PAGE_EXECUTE_READ.0,
        PAGE_EXECUTE_READWRITE.0,
    ]
    .contains(&protect.0);
    committed && private && readable
}

fn read_and_scan(
    config: &mut CollectorConfig,
    seen: &Arc<SeenCache>,
    page_hashes: &mut HashMap<usize, u64>,
    handle: &HANDLE,
    base: usize,
    size: usize,
    full_scan: bool,
    events: &mut Vec<PlatformEvent>,
    scanned_bytes: &mut u64,
) -> bool {
    let chunk_size = config.max_chunk_bytes.max(64 * 1024);
    let overlap = 64 * 1024;
    let mut scanned = false;
    let mut offset = 0usize;
    let mut buffer = vec![0u8; chunk_size.min(size.max(1))];

    while offset < size && events.len() < config.max_events_per_scan {
        let read_size = chunk_size.min(size - offset);
        let mut bytes_read = 0usize;
        unsafe {
            let ok = ReadProcessMemory(
                *handle,
                (base + offset) as *const core::ffi::c_void,
                buffer.as_mut_ptr().cast(),
                read_size,
                Some(&mut bytes_read),
            );
            if ok.is_err() || bytes_read == 0 {
                break;
            }
        }
        let valid = bytes_read as usize;
        *scanned_bytes += valid as u64;
        let chunk_key = base + offset;
        let hash = page_hash(&buffer[..valid]);
        if full_scan || page_hashes.get(&chunk_key) != Some(&hash) {
            page_hashes.insert(chunk_key, hash);
            scan_buffer(config, seen, &buffer[..valid], chunk_key as u64, events);
            scanned = true;
        }
        let advance = valid.saturating_sub(overlap);
        offset += advance;
        if advance == 0 || valid < read_size {
            break;
        }
    }
    scanned
}

fn region_hits(events: &[PlatformEvent], region_base: u64) -> Option<RegionHits> {
    let mut hits = None;
    for event in events {
        let Some(source) = event.payload.source.as_ref() else {
            continue;
        };
        let Some(address_text) = source
            .get("memory_address")
            .and_then(|value| value.as_str())
        else {
            continue;
        };
        let Ok(address) = u64::from_str_radix(address_text, 16) else {
            continue;
        };
        if address < region_base {
            continue;
        }
        let entry = hits.get_or_insert(RegionHits {
            minimum_address: address,
            maximum_address: address,
            maximum_sequence: event.sequence,
            hits: 1,
        });
        entry.minimum_address = entry.minimum_address.min(address);
        entry.maximum_address = entry.maximum_address.max(address);
        entry.maximum_sequence = entry.maximum_sequence.max(event.sequence);
        entry.hits += 1;
    }
    hits
}

fn hot_window(
    base: usize,
    size: usize,
    hits: &RegionHits,
    config: &CollectorConfig,
) -> Option<(usize, usize)> {
    if hits.hits == 0 {
        return Some((base, size.min(config.max_hot_window_bytes)));
    }
    let relative_minimum = hits.minimum_address.saturating_sub(base as u64) as usize;
    let relative_maximum = hits.maximum_address.saturating_sub(base as u64) as usize;
    let mut start = (relative_minimum / MIB).saturating_sub(1) * MIB;
    let mut end = ((relative_maximum / MIB) + 2).saturating_mul(MIB).min(size);
    if end <= start {
        start = 0;
        end = size.min(config.max_hot_window_bytes);
    }
    if end.saturating_sub(start) > config.max_hot_window_bytes {
        end = start + config.max_hot_window_bytes;
    }
    if end <= start {
        return None;
    }
    Some((base + start, end - start))
}

fn page_hash(bytes: &[u8]) -> u64 {
    let mut hash = 0xcbf2_9ce4_8422_2325u64;
    for byte in bytes {
        hash ^= u64::from(*byte);
        hash = hash.wrapping_mul(0x0000_0100_0000_01b3);
    }
    hash
}
