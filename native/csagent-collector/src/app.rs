//! Collector orchestration: trigger-driven scanning, bounded delivery and heartbeat.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use serde_json::json;

use crate::config::{machine_name, CollectorConfig};
use crate::logging;
use crate::memory::{MemoryCollector, RendererCollector};
use crate::metrics;
use crate::normalize::dedup::SeenCache;
use crate::outbox::Sender;
use crate::outbox::{EventQueue, OutboxStore};
use crate::single_instance::SingleInstance;
use crate::triggers::{FileWatcher, TriggerSignal, UdpWatcher, UiaWatcher};

/// Long-running native collector application.
pub struct CollectorApp {
    config: Arc<Mutex<CollectorConfig>>,
    trigger: Arc<TriggerSignal>,
    seen: Arc<SeenCache>,
    outbox: Arc<OutboxStore>,
    queue: Arc<EventQueue>,
    memory: Arc<Mutex<MemoryCollector>>,
    renderer: Arc<Mutex<RendererCollector>>,
    uia_status: Arc<Mutex<String>>,
    uia: Option<UiaWatcher>,
    file: Option<FileWatcher>,
    udp: Option<UdpWatcher>,
    single_instance: Option<SingleInstance>,
    running: Arc<AtomicBool>,
    workers: Vec<std::thread::JoinHandle<()>>,
}

impl CollectorApp {
    /// Build application state without starting workers.
    pub fn new(config: CollectorConfig) -> Self {
        logging::initialize(&config.log_directory);
        let outbox = Arc::new(OutboxStore::new(
            &config.outbox_directory,
            config.max_outbox_files,
            config.max_outbox_bytes,
        ));
        let seen = Arc::new(SeenCache::new(config.max_seen_events));
        let queue = Arc::new(EventQueue::new(outbox.clone()));
        let memory = Arc::new(Mutex::new(MemoryCollector::new(seen.clone())));
        let renderer = Arc::new(Mutex::new(RendererCollector::new(seen.clone())));
        let trigger = Arc::new(TriggerSignal::default());
        let shared_config = Arc::new(Mutex::new(config.clone()));
        let uia = UiaWatcher::new(shared_config.clone(), trigger.clone());
        let uia_status = uia.status_handle();
        let uia = Some(uia);
        let file = Some(FileWatcher::new(shared_config.clone(), trigger.clone()));
        let udp = Some(UdpWatcher::new(shared_config.clone(), trigger.clone()));

        Self {
            config: shared_config.clone(),
            trigger,
            seen,
            outbox,
            queue,
            memory,
            renderer,
            uia_status,
            uia,
            file,
            udp,
            single_instance: None,
            running: Arc::new(AtomicBool::new(false)),
            workers: Vec::new(),
        }
    }

    /// Try to acquire the local single-instance mutex.
    pub fn try_acquire_single_instance(&mut self) -> bool {
        let collector_id = self
            .config
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .collector_id
            .clone();
        match SingleInstance::acquire(&collector_id) {
            Some(instance) => {
                logging::info(
                    "single_instance.acquired",
                    &[("collector_id", &collector_id)],
                );
                self.single_instance = Some(instance);
                true
            }
            None => false,
        }
    }

    /// Reload persisted events from a previous process.
    pub fn load_persisted_events(&self) -> usize {
        let mut loaded = 0;
        for event in self.outbox.load() {
            if self.seen.try_add(&event.event_id) {
                self.queue.enqueue_memory(event);
                loaded += 1;
            }
        }
        if loaded > 0 {
            logging::info("outbox.loaded", &[("count", &loaded.to_string())]);
        }
        loaded
    }

    /// Shared shutdown flag for platform signal handlers.
    pub fn shutdown_flag(&self) -> Arc<AtomicBool> {
        self.running.clone()
    }

    /// Start trigger watchers and worker threads.
    pub fn start(&mut self) {
        if self.running.load(Ordering::SeqCst) {
            return;
        }
        let config = self.config_snapshot();
        logging::info(
            "collector.start",
            &[
                ("version", env!("CARGO_PKG_VERSION")),
                ("collector_id", &config.collector_id),
                ("shop_id", &config.shop_id),
                ("server", &config.server_url),
                ("config", &config.config_path),
            ],
        );
        self.running.store(true, Ordering::SeqCst);
        if let Some(uia) = self.uia.as_mut() {
            uia.start();
        }
        if let Some(file) = self.file.as_mut() {
            file.start();
        }
        if let Some(udp) = self.udp.as_mut() {
            udp.start();
        }

        let scan_config = self.config.clone();
        let scan_memory = self.memory.clone();
        let scan_queue = self.queue.clone();
        let scan_trigger = self.trigger.clone();
        let scan_running = self.running.clone();
        self.workers.push(
            std::thread::Builder::new()
                .name("csagent-collector-scan".to_string())
                .spawn(move || {
                    scan_loop(
                        scan_config,
                        scan_memory,
                        scan_queue,
                        scan_trigger,
                        scan_running,
                    )
                })
                .expect("spawn scan loop"),
        );

        let post_config = self.config_snapshot();
        let post_queue = self.queue.clone();
        let post_outbox = self.outbox.clone();
        let post_running = self.running.clone();
        let post_sender = Sender::new(post_config, post_outbox);
        self.workers.push(
            std::thread::Builder::new()
                .name("csagent-collector-post".to_string())
                .spawn(move || post_loop(post_queue, post_sender, post_running))
                .expect("spawn post loop"),
        );

        let renderer_config = self.config.clone();
        let renderer_collector = self.renderer.clone();
        let renderer_queue = self.queue.clone();
        let renderer_running = self.running.clone();
        self.workers.push(
            std::thread::Builder::new()
                .name("csagent-collector-renderer".to_string())
                .spawn(move || {
                    renderer_loop(
                        renderer_config,
                        renderer_collector,
                        renderer_queue,
                        renderer_running,
                    )
                })
                .expect("spawn renderer loop"),
        );

        let heartbeat_config = self.config.clone();
        let heartbeat_memory = self.memory.clone();
        let heartbeat_renderer = self.renderer.clone();
        let heartbeat_queue = self.queue.clone();
        let heartbeat_outbox = self.outbox.clone();
        let heartbeat_uia = self.uia_status.clone();
        let heartbeat_running = self.running.clone();
        let heartbeat_sender = Sender::new(self.config_snapshot(), self.outbox.clone());
        self.workers.push(
            std::thread::Builder::new()
                .name("csagent-collector-heartbeat".to_string())
                .spawn(move || {
                    heartbeat_loop(
                        heartbeat_config,
                        heartbeat_memory,
                        heartbeat_renderer,
                        heartbeat_queue,
                        heartbeat_outbox,
                        heartbeat_uia,
                        heartbeat_sender,
                        heartbeat_running,
                    )
                })
                .expect("spawn heartbeat loop"),
        );
    }

    /// Run until `stop` is called from another thread or signal handler.
    pub fn run(&mut self) {
        self.start();
        while self.running.load(Ordering::SeqCst) {
            std::thread::sleep(Duration::from_millis(250));
        }
        self.stop();
    }

    /// Request shutdown and join workers.
    pub fn stop(&mut self) {
        if !self.running.swap(false, Ordering::SeqCst) {
            return;
        }
        self.trigger.signal("stop");
        if let Some(uia) = self.uia.as_mut() {
            uia.stop();
        }
        if let Some(file) = self.file.as_mut() {
            file.stop();
        }
        if let Some(udp) = self.udp.as_mut() {
            udp.stop();
        }
        for worker in self.workers.drain(..) {
            let _ = worker.join();
        }
        if let Some(instance) = self.single_instance.as_mut() {
            instance.release();
        }
        logging::info(
            "collector.stop",
            &[("queue", &self.queue.len().to_string())],
        );
    }

    fn config_snapshot(&self) -> CollectorConfig {
        self.config
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone()
    }
}

fn scan_loop(
    config: Arc<Mutex<CollectorConfig>>,
    memory: Arc<Mutex<MemoryCollector>>,
    queue: Arc<EventQueue>,
    trigger: Arc<TriggerSignal>,
    running: Arc<AtomicBool>,
) {
    let initial_fast = config
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .fast_interval_ms;
    let mut interval = initial_fast;
    let mut fast_until: Option<Instant> = None;
    let mut last_throttle_log = Instant::now() - Duration::from_secs(10);

    while running.load(Ordering::SeqCst) {
        let mut snapshot = config
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone();
        let queue_length = queue.len();
        metrics::global().record_queue_length(queue_length);
        if !snapshot.memory_enabled {
            if sleep_interruptible(&running, snapshot.slow_interval_ms) {
                return;
            }
            continue;
        }
        if queue_length >= snapshot.max_pending_events {
            metrics::global().record_throttled_scan();
            if last_throttle_log.elapsed() >= Duration::from_secs(10) {
                last_throttle_log = Instant::now();
                let outbox_files = queue.stats().files;
                logging::warn(
                    "scan.throttled_queue_full",
                    &[
                        ("queue", &queue_length.to_string()),
                        (
                            "max_pending_events",
                            &snapshot.max_pending_events.to_string(),
                        ),
                        ("outbox_files", &outbox_files.to_string()),
                    ],
                );
            }
            if sleep_interruptible(&running, 1_000) {
                return;
            }
            continue;
        }

        let started = Instant::now();
        let force_full = memory
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .should_force_full(snapshot.full_scan_interval_ms);
        let events = memory
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .scan_once(&mut snapshot, force_full);

        // Identity discovery mutates the scan snapshot; promote it to the shared
        // configuration so heartbeat and later events use the latest account/UID.
        {
            let mut shared = config
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if shared.operator_account != snapshot.operator_account {
                shared.operator_account = snapshot.operator_account.clone();
            }
            if shared.operator_user_id != snapshot.operator_user_id {
                shared.operator_user_id = snapshot.operator_user_id.clone();
            }
        }

        if !events.is_empty() {
            for event in events {
                metrics::global().record_event_enqueued();
                queue.enqueue_persisted(event);
            }
            interval = snapshot.fast_interval_ms;
            fast_until = Some(Instant::now() + Duration::from_millis(snapshot.fast_hold_ms));
        } else if fast_until
            .map(|deadline| Instant::now() >= deadline)
            .unwrap_or(true)
        {
            interval = snapshot.slow_interval_ms.min(interval.saturating_mul(2));
        }

        let elapsed_ms = started.elapsed().as_millis() as u64;
        let sleep_ms = snapshot
            .fast_interval_ms
            .max(interval.saturating_sub(elapsed_ms));
        if trigger.wait(sleep_ms) {
            interval = snapshot.fast_interval_ms;
            fast_until = Some(Instant::now() + Duration::from_millis(snapshot.fast_hold_ms));
        }
    }
}

fn renderer_loop(
    config: Arc<Mutex<CollectorConfig>>,
    renderer: Arc<Mutex<RendererCollector>>,
    queue: Arc<EventQueue>,
    running: Arc<AtomicBool>,
) {
    let mut last_throttle_log = Instant::now() - Duration::from_secs(10);
    while running.load(Ordering::SeqCst) {
        let snapshot = config
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone();
        if !snapshot.memory_enabled || !snapshot.renderer_enabled {
            if sleep_interruptible(&running, 1_000) {
                return;
            }
            continue;
        }
        if queue.len() >= snapshot.max_pending_events {
            if last_throttle_log.elapsed() >= Duration::from_secs(10) {
                last_throttle_log = Instant::now();
                logging::warn(
                    "renderer.throttled_queue_full",
                    &[
                        ("queue", &queue.len().to_string()),
                        (
                            "max_pending_events",
                            &snapshot.max_pending_events.to_string(),
                        ),
                    ],
                );
            }
            if sleep_interruptible(&running, 1_000) {
                return;
            }
            continue;
        }

        let started = Instant::now();
        let events = renderer
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .scan_once(&snapshot);
        if !events.is_empty() {
            let count = events.len();
            for event in events {
                metrics::global().record_event_enqueued();
                queue.enqueue_persisted(event);
            }
            logging::info("renderer.events", &[("count", &count.to_string())]);
        }
        let elapsed_ms = started.elapsed().as_millis() as u64;
        let sleep_ms = snapshot
            .renderer_scan_interval_ms
            .max(250)
            .saturating_sub(elapsed_ms)
            .max(250);
        if sleep_interruptible(&running, sleep_ms) {
            return;
        }
    }
}

fn post_loop(queue: Arc<EventQueue>, sender: Sender, running: Arc<AtomicBool>) {
    while running.load(Ordering::SeqCst) {
        let Some(event) = queue.try_dequeue() else {
            if sleep_interruptible(&running, 100) {
                return;
            }
            continue;
        };
        let source = event_source(&event);
        match sender.send(std::slice::from_ref(&event)) {
            Ok(_) => {
                queue.delete(&event.event_id);
                logging::info(
                    "event.posted",
                    &[("event_id", &event.event_id), ("source", &source)],
                );
            }
            Err(error) => {
                metrics::global().record_post_retry();
                logging::warn(
                    "event.post_failed",
                    &[
                        ("event_id", &event.event_id),
                        ("source", &source),
                        ("error", &error.to_string()),
                    ],
                );
                queue.requeue(event);
                if sleep_interruptible(&running, sender.retry_delay_ms()) {
                    return;
                }
            }
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn heartbeat_loop(
    config: Arc<Mutex<CollectorConfig>>,
    memory: Arc<Mutex<MemoryCollector>>,
    renderer: Arc<Mutex<RendererCollector>>,
    queue: Arc<EventQueue>,
    outbox: Arc<OutboxStore>,
    uia_status: Arc<Mutex<String>>,
    sender: Sender,
    running: Arc<AtomicBool>,
) {
    while running.load(Ordering::SeqCst) {
        let snapshot = config
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone();
        let memory_status = memory
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .status()
            .to_string();
        let renderer_status = renderer
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .status()
            .to_string();
        let uia = uia_status
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone();
        let outbox_stats = outbox.stats();
        let body = json!({
            "collector_id": snapshot.collector_id,
            "shop_id": snapshot.shop_id,
            "operator_account": snapshot.operator_account,
            "version": env!("CARGO_PKG_VERSION"),
            "pid": std::process::id(),
            "hostname": machine_name(),
            "queue_length": queue.len(),
            "max_pending_events": snapshot.max_pending_events,
            "memory_status": memory_status,
            "renderer_status": renderer_status,
            "uia_status": uia,
            "outbox_files": outbox_stats.files,
            "outbox_bytes": outbox_stats.bytes,
            "metrics": metrics::global().snapshot(),
            "occurred_at": csagent_proto::unix_millis_to_rfc3339(crate::logging::now_millis()),
        });
        match sender.send_heartbeat(&body) {
            Ok(()) => logging::info(
                "heartbeat.sent",
                &[
                    ("queue", &queue.len().to_string()),
                    ("outbox_files", &outbox_stats.files.to_string()),
                    ("outbox_bytes", &outbox_stats.bytes.to_string()),
                ],
            ),
            Err(error) => logging::warn("heartbeat.failed", &[("error", &error.to_string())]),
        }
        if sleep_interruptible(&running, snapshot.heartbeat_interval_ms) {
            return;
        }
    }
}

fn sleep_interruptible(running: &Arc<AtomicBool>, milliseconds: u64) -> bool {
    let deadline = Instant::now() + Duration::from_millis(milliseconds);
    while running.load(Ordering::SeqCst) {
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            return false;
        }
        std::thread::sleep(Duration::from_millis(remaining.as_millis().min(100) as u64));
    }
    true
}

fn event_source(event: &csagent_proto::PlatformEvent) -> String {
    event
        .payload
        .source
        .as_ref()
        .and_then(|source| source.get("detection_source"))
        .and_then(|value| value.as_str())
        .unwrap_or("unknown")
        .to_string()
}
