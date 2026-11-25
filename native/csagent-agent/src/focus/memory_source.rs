//! Pending-log-buffer focus probe.
//!
//! Qianniu composes app.log lines in private heap buffers that only reach the
//! file on a later flush (seconds in quiet periods). Those buffers stay
//! readable through `ReadProcessMemory`, and a freshly composed
//! `SetActiveCid cid=...` line shows up there within ~70-120ms of a real
//! conversation switch (validated against 接待-page switches; the app.log
//! flush needed 134-191ms even during the switch burst). This source polls
//! the buffer regions, extracts the canonical conversation id and feeds the
//! same resolve path as the native log channel.
//!
//! Threading: a discovery thread rebuilds the candidate-region map (a full
//! private-memory walk that would otherwise stall the poll cadence), and a
//! high-priority poll thread sweeps only the candidate regions.
//!
//! Privacy: traces carry only the conversation id, the log line's uptime and
//! region metadata — never the raw bytes around a hit.

#[cfg(windows)]
use std::collections::HashSet;
#[cfg(windows)]
use std::sync::{Arc, Mutex};

#[cfg(windows)]
use windows::Win32::Foundation::{CloseHandle, HANDLE};
#[cfg(windows)]
use windows::Win32::System::Diagnostics::Debug::ReadProcessMemory;
#[cfg(windows)]
use windows::Win32::System::Memory::{
    VirtualQueryEx, MEMORY_BASIC_INFORMATION, MEM_COMMIT, MEM_PRIVATE, PAGE_EXECUTE_READ,
    PAGE_EXECUTE_READWRITE, PAGE_PROTECTION_FLAGS, PAGE_READONLY, PAGE_READWRITE, PAGE_WRITECOPY,
};
#[cfg(windows)]
use windows::Win32::System::SystemInformation::GetTickCount64;
#[cfg(windows)]
use windows::Win32::System::Threading::{OpenProcess, PROCESS_QUERY_INFORMATION, PROCESS_VM_READ};

#[cfg(windows)]
use super::log_source::is_complete_conversation_id;
#[cfg(windows)]
use super::orchestrator::FocusContext;
#[cfg(windows)]
use super::resolve::resolve_conversation_id;
#[cfg(windows)]
use super::uia_source::target_pids;
#[cfg(windows)]
use super::{set_current_thread_priority_highest, FocusSource};

#[cfg(windows)]
const CID_MARKER: &[u8] = b"SetActiveCid cid=";
/// Heartbeat marker: Qianniu writes a `RecycleDXWebControl` line every ~10s
/// into the live composition buffer, so a region holding a fresh heartbeat
/// line is the live buffer where switch lines appear within ~100ms.
#[cfg(windows)]
const HEARTBEAT_MARKER: &[u8] = b"RecycleDXWebControl";
/// Discovery skips huge reservations; the logger buffers live in ordinary
/// private heap segments far below this cap.
#[cfg(windows)]
const MAX_DISCOVERY_REGION_BYTES: usize = 256 * 1024 * 1024;
/// Per-read cap when polling one candidate region (largest validated buffer
/// region was ~8MB; the cap only guards against pathological growth).
#[cfg(windows)]
const MAX_POLL_REGION_BYTES: usize = 32 * 1024 * 1024;
/// Walk-back limit when recovering the `[MM-dd ...]` line start around a hit.
#[cfg(windows)]
const LINE_WALKBACK: usize = 500;
/// Candidate regions churn; the discovery thread re-walks at this cadence.
#[cfg(windows)]
const REDISCOVER_AFTER: std::time::Duration = std::time::Duration::from_secs(30);
/// When no process yields candidates (Qianniu down/restarting), retry sooner.
#[cfg(windows)]
const REDISCOVER_EMPTY_AFTER: std::time::Duration = std::time::Duration::from_secs(5);
/// A candidate region must hold a log line at most this old. Qianniu keeps
/// stale `SetActiveCid` copies in archive buffers for a long time, while the
/// live composition buffer always carries a line seconds old (the RecycleDX
/// heartbeat alone refreshes it every ~10s). Freshness is what keeps the
/// live buffer — where a switch line appears within ~100ms — in the set.
#[cfg(windows)]
const FRESH_REGION_WINDOW_MS: u64 = 60_000;
/// Dedup ceiling; a switch is keyed by (uptime, cid) so stale entries can
/// only re-fire while their buffer copies still exist (recent lines).
#[cfg(windows)]
const SEEN_CAP: usize = 8192;

#[cfg(windows)]
pub(super) struct MemoryReader {
    enabled: bool,
    started: bool,
}

#[cfg(windows)]
impl MemoryReader {
    pub(super) fn new(enabled: bool) -> Self {
        Self {
            enabled,
            started: false,
        }
    }

    /// Start the buffer poller exactly once; later calls are no-ops. The
    /// poller owns resolution, mirroring how `LogReader` owns the app.log
    /// tail; a separate discovery thread keeps the region map fresh without
    /// stalling the poll cadence.
    pub(super) fn scan_hot(&mut self, context: &FocusContext) {
        if !self.enabled {
            if !self.started {
                self.started = true;
                context
                    .focus_state
                    .record_trace("memory_probe_disabled", "reason=focus-memory-assist-off");
            }
            return;
        }
        if self.started {
            return;
        }
        self.started = true;
        let shared: Arc<Mutex<Vec<ProbeTarget>>> = Arc::new(Mutex::new(Vec::new()));
        let discovery_context = context.clone();
        let discovery_targets = Arc::clone(&shared);
        let discovery = std::thread::Builder::new()
            .name("csagent-mem-discover".to_string())
            .spawn(move || discovery_loop(discovery_context, discovery_targets));
        let poll_context = context.clone();
        let poll_targets = Arc::clone(&shared);
        let poll = std::thread::Builder::new()
            .name("csagent-mem-focus".to_string())
            .spawn(move || memory_focus_loop(poll_context, poll_targets));
        if discovery.is_err() || poll.is_err() {
            eprintln!("csagent-agent: memory focus poller spawn failed");
        }
    }
}

/// One process under watch: its handle plus the private regions that
/// currently contain the focus marker.
/// Kernel process handles are process-wide and usable from any thread; the
/// windows crate's `HANDLE` is `!Send` only because it wraps a raw pointer.
#[cfg(windows)]
struct SendHandle(HANDLE);
#[cfg(windows)]
unsafe impl Send for SendHandle {}

#[cfg(windows)]
struct ProbeTarget {
    pid: u32,
    handle: SendHandle,
    regions: Vec<(usize, usize)>,
    buffer: Vec<u8>,
}

#[cfg(windows)]
struct MemoryEvent {
    uptime: u64,
    conversation_id: String,
}

/// Background discovery: walk the candidate processes' memory, swap the
/// fresh region map in under the lock and release the replaced handles only
/// after the poll thread can no longer see them.
#[cfg(windows)]
fn discovery_loop(context: FocusContext, shared: Arc<Mutex<Vec<ProbeTarget>>>) {
    let mut last_status = String::new();
    loop {
        let (fresh, status) = discover_targets(&context);
        if status != last_status {
            last_status = status.clone();
            context
                .focus_state
                .record_trace("memory_probe_targets", status);
        }
        let empty = fresh.is_empty();
        let replaced = match shared.lock() {
            Ok(mut guard) => std::mem::replace(&mut *guard, fresh),
            Err(_) => Vec::new(),
        };
        close_targets(&replaced);
        std::thread::sleep(if empty {
            REDISCOVER_EMPTY_AFTER
        } else {
            REDISCOVER_AFTER
        });
    }
}

/// High-priority poll loop: sweep candidate regions every cycle, resolve
/// newly observed switches in ascending uptime order.
#[cfg(windows)]
fn memory_focus_loop(context: FocusContext, shared: Arc<Mutex<Vec<ProbeTarget>>>) {
    set_current_thread_priority_highest();
    let poll_interval =
        std::time::Duration::from_millis(context.config.focus_memory_poll_interval_ms);
    let mut seen: HashSet<(u64, String)> = HashSet::new();
    context
        .focus_state
        .record_trace("memory_probe_started", "pending-log-buffer-watch");

    loop {
        let cycle = std::time::Instant::now();
        let mut events: Vec<MemoryEvent> = Vec::new();
        if let Ok(mut guard) = shared.lock() {
            guard.retain_mut(|target| {
                let alive = poll_target(target, &mut events);
                if !alive {
                    context
                        .focus_state
                        .record_trace("memory_probe_target_lost", format!("pid={}", target.pid));
                }
                alive
            });
        }
        if !events.is_empty() {
            // Ascending uptime order: bootstrap replays history oldest-first
            // so the newest buffered switch decides the initial focus.
            events.sort_by_key(|event| event.uptime);
            for event in events {
                emit_memory_event(&context, &mut seen, event);
            }
        }
        let worked = cycle.elapsed();
        if worked < poll_interval {
            std::thread::sleep(poll_interval - worked);
        }
    }
}

/// Poll every candidate region of one process. Returns `false` when the
/// process is gone (all reads failed); dead regions are dropped in place.
#[cfg(windows)]
fn poll_target(target: &mut ProbeTarget, events: &mut Vec<MemoryEvent>) -> bool {
    let mut survived = Vec::new();
    for &(base, size) in &target.regions {
        let want = size.min(MAX_POLL_REGION_BYTES);
        if target.buffer.len() < want {
            target.buffer.resize(want, 0);
        }
        let mut read = 0usize;
        let ok = unsafe {
            ReadProcessMemory(
                target.handle.0,
                base as *const core::ffi::c_void,
                target.buffer.as_mut_ptr().cast(),
                want,
                Some(&mut read),
            )
        }
        .is_ok()
            && read >= CID_MARKER.len();
        if ok {
            survived.push((base, size));
            scan_buffer_for_events(&target.buffer[..read], events);
        }
    }
    if survived.is_empty() {
        return false;
    }
    target.regions = survived;
    true
}

/// Collect new `SetActiveCid` events from one buffer snapshot.
#[cfg(windows)]
fn scan_buffer_for_events(buffer: &[u8], events: &mut Vec<MemoryEvent>) {
    let mut cursor = 0usize;
    while let Some(relative) = find_marker(buffer, cursor, CID_MARKER) {
        cursor = relative + 1;
        let Some(line_start) = line_start_before(buffer, relative) else {
            continue;
        };
        let uptime = parse_line_uptime(&buffer[line_start..]).max(0) as u64;
        let Some(conversation_id) = extract_cid(buffer, relative) else {
            continue;
        };
        if !is_complete_conversation_id(&conversation_id) {
            continue;
        }
        events.push(MemoryEvent {
            uptime,
            conversation_id,
        });
    }
}

/// First occurrence of `needle` in `haystack` at or after `start`.
#[cfg(windows)]
fn find_marker(haystack: &[u8], start: usize, needle: &[u8]) -> Option<usize> {
    if haystack.len() < needle.len() {
        return None;
    }
    let first = needle[0];
    let limit = haystack.len() - needle.len();
    let mut index = start;
    while index <= limit {
        if haystack[index] == first && &haystack[index..index + needle.len()] == needle {
            return Some(index);
        }
        index += 1;
    }
    None
}

/// Walk back to the `[` + digit that opens the log line containing `hit`.
#[cfg(windows)]
fn line_start_before(buffer: &[u8], hit: usize) -> Option<usize> {
    let floor = hit.saturating_sub(LINE_WALKBACK);
    let mut index = hit;
    while index > floor {
        index -= 1;
        if buffer[index] == b'[' && index + 1 < buffer.len() && buffer[index + 1].is_ascii_digit() {
            return Some(index);
        }
    }
    None
}

/// Parse the uptime-ms field of `[MM-dd HH:mm:ss <uptime> <pid> <tid> ...]`.
#[cfg(windows)]
fn parse_line_uptime(line: &[u8]) -> i64 {
    let mut index = 1usize; // skip '['
    let mut spaces = 0usize;
    while index < line.len() && spaces < 2 {
        if line[index] == b' ' {
            spaces += 1;
        }
        index += 1;
    }
    if spaces < 2 {
        return -1;
    }
    let mut value: i64 = 0;
    let mut digits = 0usize;
    while index < line.len() && line[index].is_ascii_digit() {
        value = value * 10 + i64::from(line[index] - b'0');
        index += 1;
        digits += 1;
    }
    if digits >= 6 {
        value
    } else {
        -1
    }
}

/// Read the conversation id that follows the marker, using the same
/// terminator set as the app.log line parser.
#[cfg(windows)]
fn extract_cid(buffer: &[u8], hit: usize) -> Option<String> {
    let start = hit + CID_MARKER.len();
    if start > buffer.len() {
        return None;
    }
    let mut end = start;
    while end < buffer.len() {
        let byte = buffer[end];
        if byte < 0x21 || matches!(byte, b'"' | b',' | b']' | b'}' | b';') {
            break;
        }
        end += 1;
    }
    if end == start {
        return None;
    }
    Some(String::from_utf8_lossy(&buffer[start..end]).into_owned())
}

/// Trace + resolve one newly observed buffered switch.
#[cfg(windows)]
fn emit_memory_event(
    context: &FocusContext,
    seen: &mut HashSet<(u64, String)>,
    event: MemoryEvent,
) {
    if seen.len() >= SEEN_CAP {
        seen.clear();
    }
    if !seen.insert((event.uptime, event.conversation_id.clone())) {
        return;
    }
    // The log uptime field shares the GetTickCount64 epoch, so the age is the
    // composition-to-detection latency of this channel.
    let age_ms = unsafe { GetTickCount64() }.saturating_sub(event.uptime);
    context.focus_state.record_trace(
        "memory_event",
        format!(
            "marker=SetActiveCid conversation_id={} uptime={} age_ms={age_ms}",
            event.conversation_id, event.uptime
        ),
    );
    resolve_conversation_id(
        &context.config,
        &context.store,
        &context.focus_state,
        &context.overlay_state,
        &event.conversation_id,
        FocusSource::MemoryBuffer,
    );
}

/// Open every matching process and map the regions that hold the marker.
#[cfg(windows)]
fn discover_targets(context: &FocusContext) -> (Vec<ProbeTarget>, String) {
    let mut targets = Vec::new();
    let pids = target_pids(&context.config.focus_process_names);
    let mut matched = 0usize;
    for pid in pids {
        matched += 1;
        let opened =
            unsafe { OpenProcess(PROCESS_QUERY_INFORMATION | PROCESS_VM_READ, false, pid) };
        let Ok(handle) = opened else {
            continue;
        };
        let regions = discover_regions(&handle);
        if regions.is_empty() {
            unsafe {
                let _ = CloseHandle(handle);
            }
            continue;
        }
        let max_region = regions.iter().map(|(_, size)| *size).max().unwrap_or(0);
        targets.push(ProbeTarget {
            pid,
            handle: SendHandle(handle),
            regions,
            buffer: Vec::with_capacity(max_region.min(MAX_POLL_REGION_BYTES)),
        });
    }
    let status = format!(
        "matched={matched} watching={} regions={}",
        targets.len(),
        targets
            .iter()
            .map(|target| target.regions.len())
            .sum::<usize>()
    );
    (targets, status)
}

/// Walk the address space and keep private committed regions that hold
/// recent focus-marker lines.
#[cfg(windows)]
fn discover_regions(handle: &HANDLE) -> Vec<(usize, usize)> {
    let mut regions = Vec::new();
    let mut address = 0x1000usize;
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
            let size = info.RegionSize;
            if size == 0 {
                break;
            }
            if is_readable_private(&info)
                && size >= CID_MARKER.len()
                && size <= MAX_DISCOVERY_REGION_BYTES
                && region_is_fresh_candidate(handle, base, size)
            {
                regions.push((base, size));
            }
            let next = base.saturating_add(size);
            if next <= address {
                break;
            }
            address = next;
        }
    }
    regions
}

#[cfg(windows)]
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

#[cfg(windows)]
fn region_is_fresh_candidate(handle: &HANDLE, base: usize, size: usize) -> bool {
    let mut buffer = vec![0u8; size];
    let mut read = 0usize;
    let ok = unsafe {
        ReadProcessMemory(
            *handle,
            base as *const core::ffi::c_void,
            buffer.as_mut_ptr().cast(),
            size,
            Some(&mut read),
        )
    }
    .is_ok();
    if !ok {
        return false;
    }
    let data = &buffer[..read];
    let mut newest: i64 = -1;
    for marker in [CID_MARKER, HEARTBEAT_MARKER] {
        let mut cursor = 0usize;
        while let Some(relative) = find_marker(data, cursor, marker) {
            cursor = relative + 1;
            let Some(line_start) = line_start_before(data, relative) else {
                continue;
            };
            let uptime = parse_line_uptime(&data[line_start..]);
            if uptime > newest {
                newest = uptime;
            }
        }
    }
    newest > 0
        && unsafe { GetTickCount64() }.saturating_sub(newest as u64) <= FRESH_REGION_WINDOW_MS
}

#[cfg(windows)]
fn close_targets(targets: &[ProbeTarget]) {
    for target in targets {
        unsafe {
            let _ = CloseHandle(target.handle.0);
        }
    }
}
