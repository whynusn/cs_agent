//! Windows process-memory collector.
//!
//! The collector reads bounded chunks, drops buffers immediately after parsing,
//! and keeps only event IDs for deduplication. A full scan establishes a bounded
//! hot window; later scans read only that window and skip unchanged pages.

mod patterns;
#[cfg(windows)]
mod regions;
mod renderer;

pub use renderer::RendererCollector;

use std::sync::Arc;

use csagent_proto::PlatformEvent;

use crate::config::CollectorConfig;
use crate::normalize::dedup::SeenCache;

#[cfg(windows)]
use crate::metrics;
#[cfg(windows)]
use regions::{hot_window, open_target, read_and_scan, region_hits, regions, RegionHits};
#[cfg(windows)]
use std::collections::HashMap;
#[cfg(windows)]
use std::time::Instant;
#[cfg(windows)]
use windows::Win32::Foundation::CloseHandle;

/// Hot windows watched between full scans. Chat messages span several small
/// heap regions, so one window is not enough; keep the strongest few.
#[cfg(windows)]
const MAX_HOT_REGIONS: usize = 6;

/// Active process handle and scan bookkeeping.
#[cfg(windows)]
pub struct MemoryCollector {
    seen: Arc<SeenCache>,
    page_hashes: HashMap<usize, u64>,
    last_full_scan: Instant,
    hot_regions: Vec<(usize, usize)>,
    last_status: String,
    last_regions: usize,
    last_scanned_bytes: u64,
}

#[cfg(windows)]
impl MemoryCollector {
    /// Create a collector sharing the process-wide bounded deduplication cache.
    pub fn new(seen: Arc<SeenCache>) -> Self {
        Self {
            seen,
            page_hashes: HashMap::new(),
            last_full_scan: Instant::now() - std::time::Duration::from_secs(3600),
            hot_regions: Vec::new(),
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
        self.hot_regions.is_empty()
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
        }
        let region_list = if full_scan {
            regions(&handle)
        } else {
            self.hot_regions.clone()
        };

        let mut events = Vec::new();
        let mut scanned_bytes = 0u64;
        let mut candidates: Vec<(usize, usize, RegionHits)> = Vec::new();
        let mut first_scanned: Option<(usize, usize)> = None;
        patterns::reset_stats();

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
                candidates.push((base, size, hits));
            }
            if scanned && first_scanned.is_none() {
                // Even without accepted events, a region with fresh page changes is
                // preferable to having no hot window at all.
                first_scanned = Some((base, size));
            }
            if events.len() >= config.max_events_per_scan {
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
            for (base, size, hits) in candidates.iter().take(MAX_HOT_REGIONS) {
                if let Some(window) = hot_window(*base, *size, hits, config) {
                    if !windows.contains(&window) {
                        windows.push(window);
                    }
                }
            }
            if windows.is_empty() {
                // No fresh evidence this pass: keep watching the previous
                // windows, or bootstrap from the first readable region.
                windows = self.hot_regions.clone();
                if windows.is_empty() {
                    if let Some((base, size)) = first_scanned {
                        if let Some(window) = hot_window(base, size, &RegionHits::default(), config)
                        {
                            windows.push(window);
                        }
                    }
                }
            } else {
                // Keep previously watched regions in the remaining slots so a
                // conversation region does not lose coverage just because its
                // older messages are already deduplicated.
                for window in self.hot_regions.clone() {
                    if windows.len() >= MAX_HOT_REGIONS {
                        break;
                    }
                    if !windows.contains(&window) {
                        windows.push(window);
                    }
                }
            }
            self.hot_regions = windows;
        }
        self.last_regions = region_list.len();
        self.last_scanned_bytes = scanned_bytes;
        let stats = patterns::stats();
        self.last_status = format!(
            "{} pid={} regions={} scanned_kb={} hot_windows={} events={} msg_candidates={} msg_events={} json_candidates={} json_events={} sig_candidates={} sig_events={}",
            if full_scan { "full" } else { "hot" },
            process_id,
            self.last_regions,
            scanned_bytes / 1024,
            self.hot_regions.len(),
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
        self.hot_regions.clear();
        self.last_regions = 0;
        self.last_scanned_bytes = 0;
        self.last_status = reason.to_string();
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
