//! Process region enumeration and bounded chunked reads.

use std::collections::HashMap;
use std::sync::Arc;

use csagent_proto::PlatformEvent;

use windows::Win32::Foundation::{CloseHandle, FILETIME, HANDLE};
use windows::Win32::System::Diagnostics::Debug::ReadProcessMemory;
use windows::Win32::System::Diagnostics::ToolHelp::{
    CreateToolhelp32Snapshot, Process32FirstW, Process32NextW, PROCESSENTRY32W, TH32CS_SNAPPROCESS,
};
use windows::Win32::System::Memory::{
    VirtualQueryEx, MEMORY_BASIC_INFORMATION, MEM_COMMIT, MEM_PRIVATE, PAGE_EXECUTE_READ,
    PAGE_EXECUTE_READWRITE, PAGE_PROTECTION_FLAGS, PAGE_READONLY, PAGE_READWRITE, PAGE_WRITECOPY,
};
use windows::Win32::System::ProcessStatus::{GetProcessMemoryInfo, PROCESS_MEMORY_COUNTERS};
use windows::Win32::System::Threading::{
    GetProcessTimes, OpenProcess, PROCESS_QUERY_INFORMATION, PROCESS_VM_READ,
};

use crate::config::CollectorConfig;
use crate::normalize::dedup::SeenCache;

use super::patterns::scan_buffer;

const MIB: usize = 1024 * 1024;
const MAX_RENDERER_REGION_BYTES: usize = 1024 * MIB;
const MAX_MEMORY_REGION_BYTES: usize = 8 * MIB;
/// Real Qianniu chat records live in sub-megabyte private heap regions
/// (measured 184-296 KB on the VM); a 1 MB floor silently skips them.
const MIN_REGION_BYTES: usize = 64 * 1024;

#[derive(Debug, Clone, Copy, Default)]
pub(super) struct RegionHits {
    minimum_address: u64,
    maximum_address: u64,
    pub(super) maximum_sequence: u64,
    pub(super) hits: usize,
}

pub(super) fn open_matching_processes(
    config: &CollectorConfig,
    renderer: bool,
) -> Vec<(HANDLE, u32)> {
    let mut targets: Vec<(HANDLE, u32, u64)> = Vec::new();
    unsafe {
        let Ok(snapshot) = CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0) else {
            return Vec::new();
        };
        let mut entry = PROCESSENTRY32W {
            dwSize: std::mem::size_of::<PROCESSENTRY32W>() as u32,
            ..Default::default()
        };
        if Process32FirstW(snapshot, &mut entry).is_ok() {
            loop {
                let image = String::from_utf16_lossy(
                    entry
                        .szExeFile
                        .split(|value| *value == 0)
                        .next()
                        .unwrap_or(&[]),
                );
                let matches = if renderer {
                    config.matches_renderer_process_name(&image)
                } else {
                    config.matches_process_name(&image)
                };
                if matches && entry.th32ProcessID != 0 {
                    if let Ok(handle) = OpenProcess(
                        PROCESS_QUERY_INFORMATION | PROCESS_VM_READ,
                        false,
                        entry.th32ProcessID,
                    ) {
                        let working_set = process_working_set(&handle);
                        targets.push((handle, entry.th32ProcessID, working_set));
                    }
                }
                if Process32NextW(snapshot, &mut entry).is_err() {
                    break;
                }
            }
        }
        let _ = CloseHandle(snapshot);
    }
    targets.sort_by(|left, right| right.2.cmp(&left.2));
    targets
        .into_iter()
        .map(|(handle, process_id, _)| (handle, process_id))
        .collect()
}

pub(super) fn open_target(config: &CollectorConfig) -> Option<(HANDLE, u32)> {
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

pub(super) fn process_working_set(handle: &HANDLE) -> u64 {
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

pub(super) fn process_cpu_time(handle: &HANDLE) -> u64 {
    let mut creation = FILETIME::default();
    let mut exit = FILETIME::default();
    let mut kernel = FILETIME::default();
    let mut user = FILETIME::default();
    unsafe {
        if GetProcessTimes(*handle, &mut creation, &mut exit, &mut kernel, &mut user).is_ok() {
            let kernel_ticks =
                ((kernel.dwHighDateTime as u64) << 32) | u64::from(kernel.dwLowDateTime);
            let user_ticks = ((user.dwHighDateTime as u64) << 32) | u64::from(user.dwLowDateTime);
            kernel_ticks.saturating_add(user_ticks)
        } else {
            0
        }
    }
}

pub(super) fn regions(handle: &HANDLE) -> Vec<(usize, usize)> {
    regions_with_max(handle, MAX_RENDERER_REGION_BYTES)
}

#[derive(Debug, Clone, Default)]
pub(super) struct RegionEnumeration {
    pub(super) regions: Vec<(usize, usize)>,
    pub(super) skipped_regions: usize,
    pub(super) skipped_bytes: u64,
}

pub(super) fn regions_with_max(handle: &HANDLE, max_region_bytes: usize) -> Vec<(usize, usize)> {
    regions_with_stats(handle, max_region_bytes).regions
}

pub(super) fn regions_with_stats(handle: &HANDLE, max_region_bytes: usize) -> RegionEnumeration {
    let mut result = RegionEnumeration::default();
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
            if is_readable_private(&info) && size >= MIN_REGION_BYTES {
                if size <= max_region_bytes {
                    result.regions.push((base, size));
                } else {
                    result.skipped_regions += 1;
                    result.skipped_bytes = result.skipped_bytes.saturating_add(size as u64);
                }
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

pub(super) fn read_and_scan(
    config: &mut CollectorConfig,
    seen: &Arc<SeenCache>,
    page_hashes: &mut HashMap<usize, u64>,
    handle: &HANDLE,
    base: usize,
    size: usize,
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
        if page_hashes.get(&chunk_key) != Some(&hash) {
            page_hashes.insert(chunk_key, hash);
            if might_contain_scan_data(&buffer[..valid], &config.signature_text) {
                let before_events = events.len();
                let scan_started = std::time::Instant::now();
                scan_buffer(config, seen, &buffer[..valid], chunk_key as u64, events);
                let elapsed_ms = scan_started.elapsed().as_millis() as u64;
                if elapsed_ms >= 1_000 {
                    crate::logging::warn(
                        "memory.slow_chunk_scan",
                        &[
                            ("address", &format!("{chunk_key:016x}")),
                            ("bytes", &valid.to_string()),
                            ("elapsed_ms", &elapsed_ms.to_string()),
                            ("new_events", &(events.len() - before_events).to_string()),
                        ],
                    );
                }
                scanned = true;
            }
        }
        let advance = valid.saturating_sub(overlap);
        offset += advance;
        if advance == 0 || valid < read_size {
            break;
        }
    }
    scanned
}

fn might_contain_scan_data(buffer: &[u8], signature: &str) -> bool {
    let signature = signature.trim();
    if !signature.is_empty() && memchr::memmem::find(buffer, signature.as_bytes()).is_some() {
        return true;
    }
    const MARKERS: [&[u8]; 10] = [
        b".PNM",
        b".\0P\0N\0M\0",
        b"@cntaobao",
        br#""mid""#,
        br#""orderId""#,
        b"tradeSimpleList",
        b"longNick",
        b"qn_login_records",
        b"sender_nick",
        b"receiver_nick",
    ];
    MARKERS
        .iter()
        .any(|marker| memchr::memmem::find(buffer, marker).is_some())
        || memchr::memmem::find(buffer, &super::patterns::MESSAGE_PACK_SIGNATURE).is_some()
}

pub(super) fn region_hits(events: &[PlatformEvent], region_base: u64) -> Option<RegionHits> {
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

pub(super) fn hot_window(
    base: usize,
    size: usize,
    hits: &RegionHits,
    config: &CollectorConfig,
) -> Option<(usize, usize)> {
    const PAGE: usize = 64 * 1024;
    const PADDING: usize = 256 * 1024;
    let max_window = config.max_hot_window_bytes.max(PAGE);
    if hits.hits == 0 {
        let length = size.min(max_window);
        return (length > 0).then_some((base, length));
    }
    let relative_minimum = hits.minimum_address.saturating_sub(base as u64) as usize;
    let relative_maximum = hits
        .maximum_address
        .saturating_sub(base as u64)
        .min(size.saturating_sub(1) as u64) as usize;
    let mut start = relative_minimum.saturating_sub(PADDING);
    let mut end = relative_maximum.saturating_add(PADDING).min(size);
    if end.saturating_sub(start) > max_window {
        let center = relative_minimum + (relative_maximum - relative_minimum) / 2;
        start = center.saturating_sub(max_window / 2);
        end = start.saturating_add(max_window).min(size);
        start = end.saturating_sub(max_window);
    }
    start = (start / PAGE) * PAGE;
    end = end.div_ceil(PAGE) * PAGE;
    end = end.min(size);
    if end.saturating_sub(start) > max_window {
        end = (start + max_window).min(size);
    }
    if end <= start {
        start = relative_minimum.saturating_sub(PADDING);
        end = (start + max_window).min(size);
    }
    if end <= start {
        return None;
    }
    Some((base + start, end - start))
}

pub(super) fn page_hash(bytes: &[u8]) -> u64 {
    let mut hash = 0xcbf2_9ce4_8422_2325u64;
    for byte in bytes {
        hash ^= u64::from(*byte);
        hash = hash.wrapping_mul(0x0000_0100_0000_01b3);
    }
    hash
}
