//! Collector orchestration: trigger-driven scanning, bounded delivery and heartbeat.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use serde_json::json;

use crate::config::{machine_name, CollectorConfig};
use crate::logging;
use crate::memory::{MemoryCollector, ProcessSnapshot, RendererCollector};
use crate::metrics;
use crate::normalize::dedup::SeenCache;
use crate::outbox::Sender;
use crate::outbox::{EventQueue, OutboxStore};
use crate::single_instance::SingleInstance;
use crate::triggers::{FileWatcher, TriggerSignal, UdpWatcher, UiaWatcher};

#[derive(Default)]
struct MemoryTelemetry {
    status: String,
    snapshots: Vec<ProcessSnapshot>,
}

/// Long-running native collector application.
pub struct CollectorApp {
    config: Arc<Mutex<CollectorConfig>>,
    trigger: Arc<TriggerSignal>,
    seen: Arc<SeenCache>,
    outbox: Arc<OutboxStore>,
    queue: Arc<EventQueue>,
    memory: Arc<Mutex<MemoryCollector>>,
    memory_telemetry: Arc<Mutex<MemoryTelemetry>>,
    renderer: Arc<Mutex<RendererCollector>>,
    renderer_status_cache: Arc<Mutex<String>>,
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
        let memory_telemetry = Arc::new(Mutex::new(MemoryTelemetry {
            status: "starting".to_string(),
            snapshots: Vec::new(),
        }));
        let renderer = Arc::new(Mutex::new(RendererCollector::new(seen.clone())));
        let renderer_status_cache = Arc::new(Mutex::new("starting".to_string()));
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
            memory_telemetry,
            renderer,
            renderer_status_cache,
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
        let scan_telemetry = self.memory_telemetry.clone();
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
                        scan_telemetry,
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
        let renderer_status = self.renderer_status_cache.clone();
        let renderer_queue = self.queue.clone();
        let renderer_running = self.running.clone();
        self.workers.push(
            std::thread::Builder::new()
                .name("csagent-collector-renderer".to_string())
                .spawn(move || {
                    renderer_loop(
                        renderer_config,
                        renderer_collector,
                        renderer_status,
                        renderer_queue,
                        renderer_running,
                    )
                })
                .expect("spawn renderer loop"),
        );

        let heartbeat_config = self.config.clone();
        let heartbeat_memory_telemetry = self.memory_telemetry.clone();
        let heartbeat_renderer_status = self.renderer_status_cache.clone();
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
                        heartbeat_memory_telemetry,
                        heartbeat_renderer_status,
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
    telemetry: Arc<Mutex<MemoryTelemetry>>,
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
        let snapshot = config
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
        if let Ok(mut current) = telemetry.lock() {
            current.status = "scanning".to_string();
        }
        let (events, status, snapshots) = {
            let mut collector = memory
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            let events = collector.scan_once(&snapshot, force_full);
            (events, collector.status(), collector.snapshots())
        };
        if let Ok(mut current) = telemetry.lock() {
            current.status = status;
            current.snapshots = snapshots;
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
    status_cache: Arc<Mutex<String>>,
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
        if let Ok(mut current) = status_cache.lock() {
            current.clear();
            current.push_str("scanning");
        }
        let (events, renderer_status) = {
            let mut collector = renderer
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            let events = collector.scan_once(&snapshot);
            (events, collector.status().to_string())
        };
        if let Ok(mut current) = status_cache.lock() {
            current.clear();
            current.push_str(&renderer_status);
        }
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
        let Some(first) = queue.try_dequeue() else {
            if sleep_interruptible(&running, 100) {
                return;
            }
            continue;
        };
        let max_events = sender.batch_max_events();
        let mut batch = vec![first];
        if max_events > 1 {
            let deadline = Instant::now() + Duration::from_millis(sender.batch_max_wait_ms());
            loop {
                let more = queue.try_dequeue_batch(max_events - batch.len());
                if !more.is_empty() {
                    batch.extend(more);
                    if batch.len() >= max_events {
                        break;
                    }
                    continue;
                }
                if Instant::now() >= deadline || sleep_interruptible(&running, 2) {
                    break;
                }
            }
        }
        match sender.send_batch(&batch) {
            Ok(response) => {
                let rejected_ids: std::collections::HashSet<&str> = response
                    .rejected
                    .iter()
                    .map(|item| item.event_id.as_str())
                    .collect();
                for event in &batch {
                    if rejected_ids.contains(event.event_id.as_str()) {
                        logging::warn(
                            "event.rejected",
                            &[
                                ("event_id", &event.event_id),
                                ("source", &event_source(event)),
                                ("batch_size", &batch.len().to_string()),
                            ],
                        );
                        continue;
                    }
                    queue.delete(&event.event_id);
                    logging::info(
                        "event.posted",
                        &[
                            ("event_id", &event.event_id),
                            ("source", &event_source(event)),
                            ("batch_size", &batch.len().to_string()),
                        ],
                    );
                }
            }
            Err(error) => {
                metrics::global().record_post_retry();
                for event in &batch {
                    logging::warn(
                        "event.post_failed",
                        &[
                            ("event_id", &event.event_id),
                            ("source", &event_source(event)),
                            ("batch_size", &batch.len().to_string()),
                            ("error", &error.to_string()),
                        ],
                    );
                }
                for event in batch {
                    queue.requeue(event);
                }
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
    memory_telemetry: Arc<Mutex<MemoryTelemetry>>,
    renderer_status_cache: Arc<Mutex<String>>,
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
        let (memory_status, processes) = match memory_telemetry.lock() {
            Ok(guard) => (guard.status.clone(), guard.snapshots.clone()),
            Err(_) => ("unavailable".to_string(), Vec::new()),
        };
        let renderer_status = renderer_status_cache
            .lock()
            .map(|status| status.clone())
            .unwrap_or_else(|_| "unavailable".to_string());
        let uia = uia_status
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone();
        let outbox_stats = outbox.stats();
        let mut operator_accounts: Vec<String> = processes
            .iter()
            .map(|process| process.operator_account.trim().to_string())
            .filter(|account| !account.is_empty())
            .collect();
        operator_accounts.sort();
        operator_accounts.dedup();
        let mut shop_ids: Vec<String> = processes
            .iter()
            .map(|process| process.shop_id.trim().to_string())
            .filter(|shop| !shop.is_empty() && !shop.eq_ignore_ascii_case("unknown-shop"))
            .collect();
        shop_ids.sort();
        shop_ids.dedup();
        let primary_shop = if shop_ids.len() == 1 {
            shop_ids[0].clone()
        } else {
            snapshot.shop_id.clone()
        };
        let primary_account = if operator_accounts.len() == 1 {
            operator_accounts[0].clone()
        } else {
            snapshot.operator_account.clone()
        };
        let body = json!({
            "collector_id": snapshot.collector_id,
            "shop_id": primary_shop,
            "shop_ids": shop_ids,
            "operator_account": primary_account,
            "operator_accounts": operator_accounts,
            "process_count": processes.len(),
            "processes": processes,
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

#[cfg(test)]
mod tests {
    use super::*;
    use csagent_proto::{
        Actor, EventBatchRequest, EventBatchResponse, MessageContent, PlatformEvent,
        PlatformEventPayload,
    };
    use std::io::{Read, Write};
    use std::net::TcpListener;
    use std::sync::mpsc;

    fn event(id: &str) -> PlatformEvent {
        PlatformEvent {
            schema_version: csagent_proto::PROTOCOL_VERSION.to_string(),
            event_id: id.to_string(),
            message_type: "platform.message.created".to_string(),
            producer: "csagent-native-collector".to_string(),
            producer_instance: "test".to_string(),
            trace_id: None,
            causation_id: None,
            occurred_at: "2026-01-01T00:00:00.000Z".to_string(),
            sent_at: "2026-01-01T00:00:00.000Z".to_string(),
            sequence: 1,
            idempotency_key: id.to_string(),
            payload: PlatformEventPayload {
                platform: "taobao".to_string(),
                shop_id: "shop-1".to_string(),
                account_id: Some("op-1".to_string()),
                buyer_id: None,
                customer_profile: None,
                conversation_id: Some("conv-1".to_string()),
                actor: Some(Actor {
                    actor_type: "customer".to_string(),
                    id: "buyer-1".to_string(),
                }),
                message: Some(MessageContent {
                    source_message_id: id.to_string(),
                    message_type: "text".to_string(),
                    text: "hello".to_string(),
                    attachments: None,
                }),
                order: None,
                logistics: None,
                source: None,
            },
        }
    }

    fn read_request(stream: &mut std::net::TcpStream) -> Vec<u8> {
        let mut raw = Vec::new();
        let mut buffer = [0u8; 4096];
        let header_end = loop {
            let read = stream.read(&mut buffer).expect("read request");
            assert!(read > 0, "connection closed before headers");
            raw.extend_from_slice(&buffer[..read]);
            if let Some(index) = raw.windows(4).position(|window| window == b"\r\n\r\n") {
                break index + 4;
            }
        };
        let headers = String::from_utf8_lossy(&raw[..header_end]).to_lowercase();
        let content_length = headers
            .lines()
            .find_map(|line| line.strip_prefix("content-length:"))
            .and_then(|value| value.trim().parse::<usize>().ok())
            .unwrap_or(0);
        while raw.len() < header_end + content_length {
            let read = stream.read(&mut buffer).expect("read body");
            assert!(read > 0, "connection closed before body");
            raw.extend_from_slice(&buffer[..read]);
        }
        raw[header_end..header_end + content_length].to_vec()
    }

    fn temp_dir(name: &str) -> std::path::PathBuf {
        let path = std::env::temp_dir().join(format!(
            "csagent-app-{name}-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap_or_default()
                .as_nanos()
        ));
        let _ = std::fs::remove_dir_all(&path);
        path
    }

    #[test]
    fn post_loop_sends_queued_events_as_one_batch_request() {
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind mock server");
        let address = listener.local_addr().expect("local addr");
        let (batch_tx, batch_rx) = mpsc::channel();
        let server = std::thread::spawn(move || {
            let (mut stream, _) = listener.accept().expect("accept request");
            let body = read_request(&mut stream);
            let request: EventBatchRequest = serde_json::from_slice(&body).expect("batch request");
            let accepted: Vec<String> = request
                .events
                .iter()
                .map(|item| item.event_id.clone())
                .collect();
            let response = EventBatchResponse {
                batch_id: "batch-test".to_string(),
                accepted,
                duplicates: Vec::new(),
                rejected: Vec::new(),
                server_time: "2026-01-01T00:00:00.000Z".to_string(),
            };
            let response_body = serde_json::to_vec(&response).expect("response serializes");
            write!(
                stream,
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                response_body.len()
            )
            .expect("write headers");
            stream.write_all(&response_body).expect("write body");
            batch_tx.send(request).expect("send parsed batch");
        });

        let root = temp_dir("batch-post");
        let outbox = Arc::new(OutboxStore::new(&root, 10, 1024 * 1024));
        let queue = Arc::new(EventQueue::new(outbox.clone()));
        for id in ["evt-1", "evt-2", "evt-3"] {
            queue.enqueue_persisted(event(id));
        }
        let mut config = CollectorConfig::load(&[]);
        config.server_url = format!("http://{address}");
        config.collector_token = "test-token".to_string();
        config.shop_id = "shop-1".to_string();
        config.http_timeout_ms = 2_000;
        config.post_batch_max_events = 50;
        config.post_batch_max_wait_ms = 0;
        let sender = Sender::new(config, outbox.clone());
        let running = Arc::new(AtomicBool::new(true));
        let post_running = running.clone();
        let post_queue = queue.clone();
        let worker = std::thread::spawn(move || post_loop(post_queue, sender, post_running));

        let batch = batch_rx
            .recv_timeout(Duration::from_secs(5))
            .expect("batch reaches mock server");
        assert_eq!(
            batch
                .events
                .iter()
                .map(|item| item.event_id.as_str())
                .collect::<Vec<_>>(),
            vec!["evt-1", "evt-2", "evt-3"]
        );
        server.join().expect("mock server exits");
        running.store(false, Ordering::SeqCst);
        worker.join().expect("post loop exits");
        assert_eq!(outbox.stats().files, 0);
        let _ = std::fs::remove_dir_all(&root);
    }
}
