//! Best-effort memory reader assist for the focus pipeline.

#[cfg(windows)]
use super::*;

#[cfg(windows)]
pub(super) struct MemoryReader {
    enabled: bool,
    warned: bool,
}

#[cfg(windows)]
impl MemoryReader {
    pub(super) fn new(enabled: bool) -> Self {
        Self {
            enabled,
            warned: false,
        }
    }

    pub(super) fn scan_hot(&mut self, context: &FocusContext) {
        if !self.enabled {
            if !self.warned {
                self.warned = true;
                context.focus_state.record_trace(
                    "memory_probe_disabled",
                    "reason=no-validated-focus-signature",
                );
            }
            return;
        }
        // The route is intentionally conservative: an unvalidated full-process
        // scan could switch focus on stale historical conversation ids.
        context.focus_state.record_trace(
            "memory_probe_skipped",
            "reason=focus-signature-not-validated",
        );
    }
}
