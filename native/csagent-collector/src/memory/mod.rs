//! Windows process-memory collector.
//!
//! The collector reads bounded chunks, drops buffers immediately after parsing,
//! and keeps only event IDs for deduplication. Every matching Qianniu process
//! keeps its own hot windows, page hashes, and discovered identity so multiple
//! accounts/shops do not overwrite each other. A full scan establishes a
//! bounded hot window; later scans read only that window and skip unchanged
//! pages.

pub(crate) mod patterns;
#[cfg(windows)]
mod regions;
mod renderer;

pub use renderer::RendererCollector;

use std::sync::Arc;

use csagent_proto::PlatformEvent;
use serde::Serialize;

use crate::config::CollectorConfig;
use crate::normalize::dedup::SeenCache;

#[cfg(windows)]
use crate::config::seller_id_from_conversation_id;
#[cfg(windows)]
use crate::metrics;
#[cfg(windows)]
use regions::{
    hot_window, open_matching_processes, read_and_scan, region_hits, regions_with_stats, RegionHits,
};
#[cfg(windows)]
use std::collections::{HashMap, HashSet};
#[cfg(windows)]
use std::time::Instant;
#[cfg(windows)]
use windows::Win32::Foundation::CloseHandle;

/// Safe, bounded summary of one matching Qianniu process for heartbeats.
#[derive(Debug, Clone, Serialize, Default)]
pub struct ProcessSnapshot {
    pub pid: u32,
    pub operator_account: String,
    pub operator_user_id: String,
    pub seller_id: String,
    pub shop_id: String,
    pub status: String,
    pub regions: usize,
    pub hot_windows: usize,
    pub warm_windows: usize,
    pub scanned_bytes: u64,
    pub skipped_regions: usize,
    pub skipped_bytes: u64,
    pub events: usize,
}

/// Hot windows watched between full scans. Chat messages span several small
/// heap regions, so one window is not enough; keep the strongest few.
#[cfg(windows)]
const MAX_HOT_REGIONS: usize = 6;
#[cfg(windows)]
const MAX_WARM_REGIONS: usize = 12;
#[cfg(windows)]
const MAX_MEMORY_REGION_BYTES: usize = 8 * 1024 * 1024;
#[cfg(windows)]
const WARM_SCANS_PER_CYCLE: usize = 2;
#[cfg(windows)]
const REGION_CHECK_INTERVAL_MS: u64 = 1_000;

#[cfg(windows)]
#[derive(Clone, Copy, PartialEq, Eq)]
enum ScanKind {
    Full,
    Hot,
    Warm,
    Fresh,
}

#[cfg(windows)]
struct ProcessState {
    config: CollectorConfig,
    page_hashes: HashMap<usize, u64>,
    known_regions: HashMap<usize, usize>,
    last_region_check: Instant,
    last_full_scan: Instant,
    hot_regions: Vec<(usize, usize)>,
    warm_regions: Vec<(usize, usize)>,
    warm_cursor: usize,
    last_status: String,
    last_regions: usize,
    last_scanned_bytes: u64,
    last_skipped_regions: usize,
    last_skipped_bytes: u64,
    last_events: usize,
}

#[cfg(windows)]
impl ProcessState {
    fn new(config: CollectorConfig) -> Self {
        Self {
            config,
            page_hashes: HashMap::new(),
            known_regions: HashMap::new(),
            last_region_check: Instant::now() - std::time::Duration::from_secs(60),
            last_full_scan: Instant::now() - std::time::Duration::from_secs(3600),
            hot_regions: Vec::new(),
            warm_regions: Vec::new(),
            warm_cursor: 0,
            last_status: "starting".to_string(),
            last_regions: 0,
            last_scanned_bytes: 0,
            last_skipped_regions: 0,
            last_skipped_bytes: 0,
            last_events: 0,
        }
    }

    fn should_force_full(&self, full_scan_interval_ms: u64) -> bool {
        self.hot_regions.is_empty()
            || self.last_full_scan.elapsed().as_millis() as u64 >= full_scan_interval_ms
    }

    fn refresh_regions(&mut self, region_list: &[(usize, usize)]) -> Vec<(usize, usize)> {
        let mut fresh = Vec::new();
        let mut seen = HashMap::with_capacity(region_list.len());
        for &(base, size) in region_list {
            seen.insert(base, size);
            match self.known_regions.get(&base) {
                Some(&known) if known == size => {}
                _ => fresh.push((base, size)),
            }
        }
        self.known_regions = seen;
        fresh
    }

    fn add_warm_region(&mut self, window: (usize, usize)) {
        if self.hot_regions.contains(&window) || self.warm_regions.contains(&window) {
            return;
        }
        if self.warm_regions.len() >= MAX_WARM_REGIONS {
            self.warm_regions.remove(0);
        }
        self.warm_regions.push(window);
    }

    fn promote_hot_region(&mut self, window: (usize, usize)) {
        self.warm_regions.retain(|candidate| candidate != &window);
        if self.hot_regions.contains(&window) {
            return;
        }
        if self.hot_regions.len() >= MAX_HOT_REGIONS {
            if let Some(evicted) = self.hot_regions.pop() {
                self.add_warm_region(evicted);
            }
        }
        self.hot_regions.insert(0, window);
    }

    fn apply_identity_mapping(&mut self, base: &CollectorConfig) {
        if let Some(shop) =
            base.resolve_shop_for_identity(&self.config.operator_account, &self.config.seller_id)
        {
            self.config.shop_id = shop;
        } else if self.config.configured_shop_id().is_none() {
            self.config.shop_id = base
                .configured_shop_id()
                .unwrap_or("unknown-shop")
                .to_string();
        }
    }

    fn apply_event_shop_mapping(&mut self, base: &CollectorConfig, events: &mut [PlatformEvent]) {
        if self.config.seller_id.trim().is_empty() {
            if let Some(seller) = events
                .iter()
                .filter_map(|event| event.payload.conversation_id.as_deref())
                .find_map(seller_id_from_conversation_id)
            {
                self.config.seller_id = seller;
            }
        }
        self.apply_identity_mapping(base);
        if let Some(shop) =
            base.resolve_shop_for_identity(&self.config.operator_account, &self.config.seller_id)
        {
            self.config.shop_id = shop.clone();
            for event in events.iter_mut() {
                event.payload.shop_id = shop.clone();
            }
        } else {
            let fallback = self
                .config
                .configured_shop_id()
                .or_else(|| base.configured_shop_id())
                .unwrap_or("unknown-shop")
                .to_string();
            self.config.shop_id = fallback.clone();
            for event in events.iter_mut() {
                if event.payload.shop_id.trim().is_empty()
                    || event.payload.shop_id.eq_ignore_ascii_case("unknown-shop")
                {
                    event.payload.shop_id = fallback.clone();
                }
            }
        }
        for event in events.iter_mut() {
            if let Some(shop) = base.resolve_shop_for_event(event) {
                event.payload.shop_id = shop;
            }
        }
    }
}

/// Active process states and scan bookkeeping.
#[cfg(windows)]
pub struct MemoryCollector {
    seen: Arc<SeenCache>,
    processes: HashMap<u32, ProcessState>,
    last_status: String,
}

#[cfg(windows)]
impl MemoryCollector {
    /// Create a collector sharing the process-wide bounded deduplication cache.
    pub fn new(seen: Arc<SeenCache>) -> Self {
        Self {
            seen,
            processes: HashMap::new(),
            last_status: "starting".to_string(),
        }
    }

    /// Last human-readable scan status.
    pub fn status(&self) -> String {
        self.last_status.clone()
    }

    /// Per-process identity/shop/scan summaries for heartbeats.
    pub fn snapshots(&self) -> Vec<ProcessSnapshot> {
        let mut snapshots = self
            .processes
            .iter()
            .map(|(pid, state)| ProcessSnapshot {
                pid: *pid,
                operator_account: state.config.operator_account.clone(),
                operator_user_id: state.config.operator_user_id.clone(),
                seller_id: state.config.seller_id.clone(),
                shop_id: state.config.shop_id.clone(),
                status: state.last_status.clone(),
                regions: state.last_regions,
                hot_windows: state.hot_regions.len(),
                warm_windows: state.warm_regions.len(),
                scanned_bytes: state.last_scanned_bytes,
                skipped_regions: state.last_skipped_regions,
                skipped_bytes: state.last_skipped_bytes,
                events: state.last_events,
            })
            .collect::<Vec<_>>();
        snapshots.sort_by_key(|item| item.pid);
        snapshots
    }

    /// Whether any tracked process needs a full recovery scan.
    pub fn should_force_full(&self, full_scan_interval_ms: u64) -> bool {
        self.processes.is_empty()
            || self
                .processes
                .values()
                .any(|state| state.should_force_full(full_scan_interval_ms))
    }

    /// Scan every matching Qianniu process once.
    pub fn scan_once(&mut self, base: &CollectorConfig, force_full: bool) -> Vec<PlatformEvent> {
        if !base.memory_enabled {
            self.last_status = "memory_disabled".to_string();
            return Vec::new();
        }
        let mut targets = open_matching_processes(base, false);
        if targets.len() > base.memory_max_processes {
            for (handle, _) in targets.drain(base.memory_max_processes..) {
                unsafe {
                    let _ = CloseHandle(handle);
                }
            }
        }
        if targets.is_empty() {
            self.processes.clear();
            self.last_status = "target_not_found".to_string();
            return Vec::new();
        }
        let active_pids: HashSet<u32> = targets.iter().map(|(_, pid)| *pid).collect();
        self.processes.retain(|pid, _| active_pids.contains(pid));
        patterns::reset_stats();
        let scan_started = Instant::now();

        let mut all_events = Vec::new();
        let mut status_parts = Vec::new();
        let mut any_full_scan = false;
        for (handle, process_id) in targets {
            let state = self
                .processes
                .entry(process_id)
                .or_insert_with(|| ProcessState::new(base.clone()));
            state.apply_identity_mapping(base);
            let full_scan = force_full || state.should_force_full(base.full_scan_interval_ms);
            any_full_scan |= full_scan;

            let (region_list, fresh_regions) = if full_scan {
                let enumerated = regions_with_stats(&handle, MAX_MEMORY_REGION_BYTES);
                state.last_skipped_regions = enumerated.skipped_regions;
                state.last_skipped_bytes = enumerated.skipped_bytes;
                let _ = state.refresh_regions(&enumerated.regions);
                state.last_region_check = Instant::now();
                (enumerated.regions, Vec::new())
            } else if state.last_region_check.elapsed().as_millis() as u64
                >= REGION_CHECK_INTERVAL_MS
            {
                let enumerated = regions_with_stats(&handle, MAX_MEMORY_REGION_BYTES);
                state.last_skipped_regions = enumerated.skipped_regions;
                state.last_skipped_bytes = enumerated.skipped_bytes;
                let fresh = state.refresh_regions(&enumerated.regions);
                state.last_region_check = Instant::now();
                (Vec::new(), fresh)
            } else {
                (Vec::new(), Vec::new())
            };

            let mut scan_entries: Vec<(usize, usize, ScanKind)> = Vec::new();
            if full_scan {
                for &(base_address, size) in &region_list {
                    scan_entries.push((base_address, size, ScanKind::Full));
                }
            } else {
                for &(base_address, size) in &state.hot_regions {
                    scan_entries.push((base_address, size, ScanKind::Hot));
                }
                if !state.warm_regions.is_empty() {
                    let count = state.warm_regions.len().min(WARM_SCANS_PER_CYCLE);
                    let total = state.warm_regions.len();
                    for offset in 0..count {
                        let index = (state.warm_cursor + offset) % total;
                        let (base_address, size) = state.warm_regions[index];
                        if !scan_entries
                            .iter()
                            .any(|(candidate_base, candidate_size, _)| {
                                *candidate_base == base_address && *candidate_size == size
                            })
                        {
                            scan_entries.push((base_address, size, ScanKind::Warm));
                        }
                    }
                    state.warm_cursor = (state.warm_cursor + count) % total.max(1);
                }
                for &(base_address, size) in &fresh_regions {
                    if !scan_entries
                        .iter()
                        .any(|(candidate_base, candidate_size, _)| {
                            *candidate_base == base_address && *candidate_size == size
                        })
                    {
                        scan_entries.push((base_address, size, ScanKind::Fresh));
                    }
                }
            }

            let mut process_events = Vec::new();
            let mut scanned_bytes = 0u64;
            let mut candidates: Vec<(usize, usize, RegionHits)> = Vec::new();
            let mut promoted_candidates: Vec<(usize, usize, RegionHits)> = Vec::new();
            let mut first_scanned: Option<(usize, usize)> = None;
            for &(base_address, size, kind) in &scan_entries {
                let before = process_events.len();
                let scanned = read_and_scan(
                    &mut state.config,
                    &self.seen,
                    &mut state.page_hashes,
                    &handle,
                    base_address,
                    size,
                    &mut process_events,
                    &mut scanned_bytes,
                );
                if let Some(hits) = region_hits(&process_events[before..], base_address as u64) {
                    match kind {
                        ScanKind::Full => candidates.push((base_address, size, hits)),
                        ScanKind::Warm | ScanKind::Fresh => {
                            promoted_candidates.push((base_address, size, hits))
                        }
                        ScanKind::Hot => {}
                    }
                }
                if scanned && first_scanned.is_none() {
                    first_scanned = Some((base_address, size));
                }
                if process_events.len() >= base.max_events_per_scan {
                    break;
                }
            }

            if full_scan {
                candidates.sort_by(|left, right| {
                    right
                        .2
                        .maximum_sequence
                        .cmp(&left.2.maximum_sequence)
                        .then(right.2.hits.cmp(&left.2.hits))
                        .then(right.1.cmp(&left.1))
                });
                let mut hot_windows: Vec<(usize, usize)> = Vec::new();
                let mut warm_windows: Vec<(usize, usize)> = Vec::new();
                for (base_address, size, hits) in &candidates {
                    if let Some(window) = hot_window(*base_address, *size, hits, &state.config) {
                        if hot_windows.len() < MAX_HOT_REGIONS && !hot_windows.contains(&window) {
                            hot_windows.push(window);
                        } else if hot_windows.len() >= MAX_HOT_REGIONS
                            && !warm_windows.contains(&window)
                            && warm_windows.len() < MAX_WARM_REGIONS
                        {
                            warm_windows.push(window);
                        }
                    }
                }
                if hot_windows.is_empty() {
                    hot_windows = state.hot_regions.clone();
                    if hot_windows.is_empty() {
                        if let Some((base_address, size)) = first_scanned {
                            if let Some(window) = hot_window(
                                base_address,
                                size,
                                &RegionHits::default(),
                                &state.config,
                            ) {
                                hot_windows.push(window);
                            }
                        }
                    }
                } else {
                    for window in state.hot_regions.clone() {
                        if hot_windows.len() >= MAX_HOT_REGIONS {
                            break;
                        }
                        if !hot_windows.contains(&window) {
                            hot_windows.push(window);
                        }
                    }
                }
                for window in state.hot_regions.clone() {
                    if !hot_windows.contains(&window)
                        && !warm_windows.contains(&window)
                        && warm_windows.len() < MAX_WARM_REGIONS
                    {
                        warm_windows.push(window);
                    }
                }
                for window in state.warm_regions.clone() {
                    if !hot_windows.contains(&window)
                        && !warm_windows.contains(&window)
                        && warm_windows.len() < MAX_WARM_REGIONS
                    {
                        warm_windows.push(window);
                    }
                }
                state.hot_regions = hot_windows;
                state.warm_regions = warm_windows;
                state.warm_cursor = 0;
                state.last_full_scan = Instant::now();
            } else {
                promoted_candidates.sort_by(|left, right| {
                    right
                        .2
                        .maximum_sequence
                        .cmp(&left.2.maximum_sequence)
                        .then(right.2.hits.cmp(&left.2.hits))
                        .then(right.1.cmp(&left.1))
                });
                for (base_address, size, hits) in promoted_candidates {
                    if let Some(window) = hot_window(base_address, size, &hits, &state.config) {
                        state.promote_hot_region(window);
                    }
                }
            }

            state.apply_event_shop_mapping(base, &mut process_events);
            state.last_regions = scan_entries.len();
            state.last_scanned_bytes = scanned_bytes;
            state.last_events = process_events.len();
            state.last_status = format!(
                "{} pid={} regions={} scanned_kb={} skipped_regions={} skipped_mb={} hot_windows={} warm_windows={} events={} shop={} account={}",
                if full_scan { "full" } else { "hot" },
                process_id,
                state.last_regions,
                scanned_bytes / 1024,
                state.last_skipped_regions,
                state.last_skipped_bytes / (1024 * 1024),
                state.hot_regions.len(),
                state.warm_regions.len(),
                process_events.len(),
                state.config.shop_id,
                state.config.operator_account
            );
            status_parts.push(state.last_status.clone());
            all_events.extend(process_events);
            unsafe {
                let _ = CloseHandle(handle);
            }
        }

        self.last_status = format!(
            "processes={} {}",
            status_parts.len(),
            status_parts.join(" | ")
        );
        metrics::global().record_scan(any_full_scan);
        metrics::global()
            .record_scan_duration(any_full_scan, scan_started.elapsed().as_millis() as u64);
        all_events
    }
}

/// Non-Windows placeholder so the orchestration code remains testable.
#[cfg(not(windows))]
pub struct MemoryCollector;

#[cfg(not(windows))]
impl MemoryCollector {
    /// Create a collector sharing the process-wide bounded deduplication cache.
    pub fn new(_seen: Arc<SeenCache>) -> Self {
        Self
    }

    pub fn status(&self) -> String {
        "windows-only".to_string()
    }

    pub fn snapshots(&self) -> Vec<ProcessSnapshot> {
        Vec::new()
    }

    pub fn should_force_full(&self, _full_scan_interval_ms: u64) -> bool {
        false
    }

    pub fn scan_once(
        &mut self,
        _config: &CollectorConfig,
        _force_full: bool,
    ) -> Vec<PlatformEvent> {
        Vec::new()
    }
}
