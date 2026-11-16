//! UDP activity watcher: any datagram on the configured port wakes the scanner.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use crate::config::CollectorConfig;

use super::TriggerSignal;

/// Optional UDP activity watcher; available on every platform.
pub struct UdpWatcher {
    port: u16,
    enabled: bool,
    trigger: Arc<TriggerSignal>,
    running: Arc<AtomicBool>,
    worker: Option<std::thread::JoinHandle<()>>,
}

impl UdpWatcher {
    /// Create a disabled-but-ready watcher.
    pub fn new(config: Arc<Mutex<CollectorConfig>>, trigger: Arc<TriggerSignal>) -> Self {
        let (enabled, port) = {
            let config = config
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            (config.udp_enabled, config.udp_port)
        };
        Self {
            port,
            enabled,
            trigger,
            running: Arc::new(AtomicBool::new(false)),
            worker: None,
        }
    }

    /// Bind the configured UDP port and wake the scanner on any datagram.
    pub fn start(&mut self) {
        if !self.enabled || self.port == 0 || self.worker.is_some() {
            return;
        }
        let socket = match std::net::UdpSocket::bind(("0.0.0.0", self.port)) {
            Ok(socket) => socket,
            Err(error) => {
                crate::logging::warn(
                    "udp.watch_failed",
                    &[
                        ("port", &self.port.to_string()),
                        ("error", &error.to_string()),
                    ],
                );
                return;
            }
        };
        let _ = socket.set_read_timeout(Some(Duration::from_secs(1)));
        self.running.store(true, Ordering::SeqCst);
        let trigger = self.trigger.clone();
        let running = self.running.clone();
        self.worker = Some(
            std::thread::Builder::new()
                .name("csagent-collector-udp".to_string())
                .spawn(move || {
                    let mut buffer = [0u8; 1024];
                    while running.load(Ordering::SeqCst) {
                        match socket.recv_from(&mut buffer) {
                            Ok((length, _)) if length > 0 => trigger.signal("udp"),
                            Ok(_) => {}
                            Err(error)
                                if error.kind() == std::io::ErrorKind::WouldBlock
                                    || error.kind() == std::io::ErrorKind::TimedOut => {}
                            Err(_) => break,
                        }
                    }
                })
                .expect("spawn UDP watcher"),
        );
    }

    /// Stop the UDP watcher.
    pub fn stop(&mut self) {
        self.running.store(false, Ordering::SeqCst);
        if self.port != 0 {
            let _ = std::net::UdpSocket::bind("127.0.0.1:0").and_then(|socket| {
                socket.send_to(&[0], ("127.0.0.1", self.port))?;
                Ok(())
            });
        }
        if let Some(worker) = self.worker.take() {
            let _ = worker.join();
        }
    }
}

impl Drop for UdpWatcher {
    fn drop(&mut self) {
        self.stop();
    }
}
