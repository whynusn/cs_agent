//! Local named-mutex guard preventing overlapping collector instances.

/// Owned single-instance lock. Dropping it releases the system mutex.
#[cfg(windows)]
pub struct SingleInstance {
    handle: Option<windows::Win32::Foundation::HANDLE>,
}

#[cfg(windows)]
impl SingleInstance {
    /// Try to acquire `Local\CsAgentQianniuCollector-{id}`.
    pub fn acquire(collector_id: &str) -> Option<Self> {
        use std::os::windows::ffi::OsStrExt;
        use windows::core::PCWSTR;
        use windows::Win32::Foundation::{CloseHandle, WAIT_ABANDONED, WAIT_OBJECT_0};
        use windows::Win32::System::Threading::{CreateMutexW, WaitForSingleObject};

        let name =
            std::ffi::OsString::from(format!("Local\\CsAgentQianniuCollector-{collector_id}"));
        let mut wide: Vec<u16> = name.encode_wide().collect();
        wide.push(0);
        let handle = unsafe { CreateMutexW(None, false, PCWSTR::from_raw(wide.as_ptr())).ok()? };
        let wait = unsafe { WaitForSingleObject(handle, 0) };
        if wait == WAIT_OBJECT_0 || wait == WAIT_ABANDONED {
            Some(Self {
                handle: Some(handle),
            })
        } else {
            unsafe {
                let _ = CloseHandle(handle);
            }
            crate::logging::warn(
                "single_instance.already_running",
                &[("mutex", &name.to_string_lossy())],
            );
            None
        }
    }

    /// Explicitly release before drop, mainly for shutdown logging.
    pub fn release(&mut self) {
        if let Some(handle) = self.handle.take() {
            unsafe {
                let _ = windows::Win32::System::Threading::ReleaseMutex(handle);
                let _ = windows::Win32::Foundation::CloseHandle(handle);
            }
        }
    }
}

#[cfg(windows)]
impl Drop for SingleInstance {
    fn drop(&mut self) {
        self.release();
    }
}

/// Non-Windows placeholder; the production collector is Windows-only.
#[cfg(not(windows))]
pub struct SingleInstance;

#[cfg(not(windows))]
impl SingleInstance {
    /// Always succeed outside Windows.
    pub fn acquire(_collector_id: &str) -> Option<Self> {
        Some(Self)
    }

    /// No system lock to release outside Windows.
    pub fn release(&mut self) {}
}

#[cfg(test)]
mod tests {
    #[cfg(windows)]
    use super::SingleInstance;

    #[cfg(windows)]
    #[test]
    fn acquires_and_releases_a_local_mutex() {
        // Windows named mutexes are recursive for the owning thread, so verify
        // exclusion by probing from a separate thread while `first` is held.
        let id = format!("mutex-test-{}", std::process::id());
        let probe_id = id.clone();
        let mut first = SingleInstance::acquire(&id).expect("first instance");
        let contended = std::thread::spawn(move || SingleInstance::acquire(&probe_id).is_none())
            .join()
            .expect("join mutex probe thread");
        assert!(contended);
        first.release();
        assert!(SingleInstance::acquire(&id).is_some());
    }
}
