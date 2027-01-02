//! Windows process-memory collector.
//!
//! The collector reads bounded chunks, drops buffers immediately after parsing,
//! and keeps only event IDs for deduplication. Every matching Qianniu process
//! keeps its own hot windows, page hashes, and discovered identity so multiple
//! accounts/shops do not overwrite each other. A full scan establishes a
//! bounded hot window; later scans read only that window and skip unchanged
//! pages.

mod patterns;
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
    hot_window, open_matching_processes, read_and_scan, region_hits, regions, RegionHits,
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
    pub scanned_bytes: u64,
    pub events: usize,
}

/// Hot windows watched between full scans. Chat messages span several small
/// heap regions, so one window is not enough; keep the strongest few.
#[cfg(windows)]
const MAX_HOT_REGIONS: usize = 6;

#[cfg(windows)]
struct ProcessState {
    config: CollectorConfig,
    page_hashes: HashMap<usize, u64>,
    last_full_scan: Instant,
    hot_regions: Vec<(usize, usize)>,
    last_status: String,
    last_regions: usize,
    last_scanned_bytes: u64,
    last_events: usize,
}

#[cfg(windows)]
impl ProcessState {
    fn new(config: CollectorConfig) -> Self {
        Self {
            config,
            page_hashes: HashMap::new(),
            last_full_scan: Instant::now() - std::time::Duration::from_secs(3600),
            hot_regions: Vec::new(),
            last_status: "starting".to_string(),
            last_regions: 0,
            last_scanned_bytes: 0,
            last_events: 0,
        }
    }

    fn should_force_full(&self, full_scan_interval_ms: u64) -> bool {
        self.hot_regions.is_empty()
            || self.last_full_scan.elapsed().as_millis() as u64 >= full_scan_interval_ms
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
                scanned_bytes: state.last_scanned_bytes,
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
        let targets = open_matching_processes(base, false);
        if targets.is_empty() {
            self.processes.clear();
            self.last_status = "target_not_found".to_string();
            return Vec::new();
        }
        let active_pids: HashSet<u32> = targets.iter().map(|(_, pid)| *pid).collect();
        self.processes.retain(|pid, _| active_pids.contains(pid));
        patterns::reset_stats();

        let mut all_events = Vec::new();
        let mut status_parts = Vec::new();
        for (handle, process_id) in targets {
            let state = self
                .processes
                .entry(process_id)
                .or_insert_with(|| ProcessState::new(base.clone()));
            state.apply_identity_mapping(base);
            let full_scan = force_full || state.should_force_full(base.full_scan_interval_ms);
            if full_scan {
                state.page_hashes.clear();
            }
            let region_list = if full_scan {
                regions(&handle)
            } else {
                state.hot_regions.clone()
            };

            let mut process_events = Vec::new();
            let mut scanned_bytes = 0u64;
            let mut candidates: Vec<(usize, usize, RegionHits)> = Vec::new();
            let mut first_scanned: Option<(usize, usize)> = None;
            for &(base_address, size) in &region_list {
                let before = process_events.len();
                let scanned = read_and_scan(
                    &mut state.config,
                    &self.seen,
                    &mut state.page_hashes,
                    &handle,
                    base_address,
                    size,
                    full_scan,
                    &mut process_events,
                    &mut scanned_bytes,
                );
                if let Some(hits) = region_hits(&process_events[before..], base_address as u64) {
                    candidates.push((base_address, size, hits));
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
                let mut windows: Vec<(usize, usize)> = Vec::new();
                for (base_address, size, hits) in candidates.iter().take(MAX_HOT_REGIONS) {
                    if let Some(window) = hot_window(*base_address, *size, hits, &state.config) {
                        if !windows.contains(&window) {
                            windows.push(window);
                        }
                    }
                }
                if windows.is_empty() {
                    windows = state.hot_regions.clone();
                    if windows.is_empty() {
                        if let Some((base_address, size)) = first_scanned {
                            if let Some(window) = hot_window(
                                base_address,
                                size,
                                &RegionHits::default(),
                                &state.config,
                            ) {
                                windows.push(window);
                            }
                        }
                    }
                } else {
                    for window in state.hot_regions.clone() {
                        if windows.len() >= MAX_HOT_REGIONS {
                            break;
                        }
                        if !windows.contains(&window) {
                            windows.push(window);
                        }
                    }
                }
                state.hot_regions = windows;
                state.last_full_scan = Instant::now();
            }

            state.apply_event_shop_mapping(base, &mut process_events);
            state.last_regions = region_list.len();
            state.last_scanned_bytes = scanned_bytes;
            state.last_events = process_events.len();
            state.last_status = format!(
                "{} pid={} regions={} scanned_kb={} hot_windows={} events={} shop={} account={}",
                if full_scan { "full" } else { "hot" },
                process_id,
                state.last_regions,
                scanned_bytes / 1024,
                state.hot_regions.len(),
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
        metrics::global().record_scan(force_full);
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
