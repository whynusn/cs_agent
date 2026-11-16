//! Activity triggers that wake the bounded memory scanner early.

mod file;
mod udp;
mod uia;

pub use file::FileWatcher;
pub use udp::UdpWatcher;
pub use uia::UiaWatcher;

use std::sync::atomic::Ordering;
use std::sync::{Condvar, Mutex};
use std::time::{Duration, Instant};

#[derive(Debug, Default)]
pub struct TriggerSignal {
    signaled: Mutex<bool>,
    condition: Condvar,
    count: std::sync::atomic::AtomicU64,
}

impl TriggerSignal {
    /// Signal that activity was observed.
    pub fn signal(&self, _source: &str) {
        self.count.fetch_add(1, Ordering::Relaxed);
        let mut signaled = self
            .signaled
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        *signaled = true;
        self.condition.notify_one();
    }

    /// Wait up to `milliseconds`; return true when a signal was observed.
    pub fn wait(&self, milliseconds: u64) -> bool {
        let deadline = Instant::now() + Duration::from_millis(milliseconds);
        let mut signaled = self
            .signaled
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        loop {
            if *signaled {
                *signaled = false;
                return true;
            }
            let now = Instant::now();
            if now >= deadline {
                return false;
            }
            let (guard, _) = self
                .condition
                .wait_timeout(signaled, deadline - now)
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            signaled = guard;
        }
    }

    /// Total signals observed since startup, for diagnostics.
    pub fn count(&self) -> u64 {
        self.count.load(Ordering::Relaxed)
    }
}

#[cfg(test)]
mod tests {
    use super::file::expand_environment;
    use super::*;

    #[test]
    fn trigger_wait_returns_true_once_after_signal() {
        let signal = TriggerSignal::default();
        signal.signal("test");

        assert!(signal.wait(0));
        assert!(!signal.wait(0));
        assert_eq!(signal.count(), 1);
    }

    #[test]
    fn expands_windows_environment_variables() {
        std::env::set_var("CS_AGENT_TEST_PATH", "/tmp/cs-agent");
        assert_eq!(
            expand_environment("%CS_AGENT_TEST_PATH%/x"),
            "/tmp/cs-agent/x"
        );
        assert_eq!(
            expand_environment("%CS_AGENT_UNKNOWN_VAR%"),
            "%CS_AGENT_UNKNOWN_VAR%"
        );
    }
}
