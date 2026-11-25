//! Minimal localhost HTTP server for the native backend.

use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use csagent_proto::{now_rfc3339, EventBatchRequest, FocusResolveRequest};
use serde::Serialize;
use serde_json::{json, Value};
use tiny_http::{Header, Request, Response, Server};

use crate::config::AgentConfig;
use crate::focus::FocusState;
use crate::overlay::OverlayState;
use crate::relay::RelayHandle;
use crate::store::Store;

/// Shared server state handed to every request worker.
pub(crate) struct AppState {
    config: AgentConfig,
    store: Arc<Store>,
    overlay_state: Arc<Mutex<OverlayState>>,
    focus_state: Arc<FocusState>,
    /// Last heartbeat per collector id (in-memory registry).
    collectors: Mutex<HashMap<String, Value>>,
    /// Relay handle for T4 event forwarding.
    relay: RelayHandle,
}

/// Run the HTTP server until `shutdown` is set.
pub fn serve(
    config: AgentConfig,
    store: Arc<Store>,
    overlay_state: Arc<Mutex<OverlayState>>,
    focus_state: Arc<FocusState>,
    relay: RelayHandle,
    shutdown: Arc<AtomicBool>,
) -> Result<(), String> {
    let address = format!("{}:{}", config.http_host, config.http_port);
    let server = Server::http(address.clone()).map_err(|error| error.to_string())?;
    let server = Arc::new(server);
    let shared = Arc::new(AppState {
        config,
        store,
        overlay_state,
        focus_state,
        collectors: Mutex::new(HashMap::new()),
        relay,
    });

    sync_overlay_state(
        &shared.store,
        &shared.overlay_state,
        &shared.focus_state,
        None,
    );

    let mut workers = Vec::with_capacity(shared.config.worker_threads);
    for _ in 0..shared.config.worker_threads {
        let server = server.clone();
        let shared = shared.clone();
        let shutdown = shutdown.clone();
        workers.push(std::thread::spawn(move || {
            while !shutdown.load(Ordering::Acquire) {
                match server.recv_timeout(Duration::from_millis(200)) {
                    Ok(Some(request)) => handle(request, &shared),
                    Ok(None) => continue,
                    Err(_) => break,
                }
            }
        }));
    }
    for worker in workers {
        let _ = worker.join();
    }
    Ok(())
}

fn sync_overlay_state(
    store: &Store,
    overlay_state: &Arc<Mutex<OverlayState>>,
    focus_state: &FocusState,
    focused_customer_text: Option<&str>,
) {
    crate::focus::render_focus(store, overlay_state, focus_state, focused_customer_text);
}

fn handle(mut request: Request, shared: &Arc<AppState>) {
    let method = request.method().as_str().to_string();
    let raw_url = request.url().to_string();
    let (path, query) = split_url(&raw_url);
    let headers: Vec<(String, String)> = request
        .headers()
        .iter()
        .map(|header| {
            (
                header.field.as_str().to_string().to_ascii_lowercase(),
                header.value.to_string(),
            )
        })
        .collect();
    let mut body = String::new();
    if request.as_reader().read_to_string(&mut body).is_err() {
        respond_json(request, 400, &json!({"error": "invalid request body"}));
        return;
    }

    let result = route(&method, path, query, &headers, &body, shared);
    match result {
        Ok((status, value)) => respond_json(request, status, &value),
        Err(error) => respond_json(request, error.status, &json!({"error": error.message})),
    }
}

fn route(
    method: &str,
    path: &str,
    query: &str,
    headers: &[(String, String)],
    body: &str,
    shared: &AppState,
) -> Result<(u16, Value), HttpError> {
    let AppState {
        config,
        store,
        overlay_state,
        focus_state,
        collectors,
        relay,
    } = shared;

    match (method, path) {
        ("GET", "/healthz") | ("GET", "/health") => Ok((
            200,
            json!({
                "status": "ok",
                "service": "cs-agent-native",
                "protocol": csagent_proto::PROTOCOL_VERSION,
            }),
        )),
        ("POST", "/v1/platform/events/batch") => {
            require_header_token(headers, "x-collector-token", &config.collector_token)?;
            let request: EventBatchRequest = parse_json(body)?;
            let focus_key = focus_state.current();
            let focused_customer_text = request.events.iter().rev().find_map(|event| {
                if event.is_operator_message() {
                    return None;
                }
                let identity = event.canonical_identity()?;
                let text = event
                    .payload
                    .message
                    .as_ref()
                    .map(|message| message.text.clone())
                    .unwrap_or_default();
                (Some(identity.session_key()) == focus_key)
                    .then_some(text)
                    .filter(|text| !text.trim().is_empty())
            });
            let response = store
                .ingest_batch(&request)
                .map_err(|error| HttpError::internal(error.to_string()))?;
            // T4: forward the accepted batch to the decision server.
            relay.enqueue_events(&request);
            sync_overlay_state(
                store,
                overlay_state,
                focus_state,
                focused_customer_text.as_deref(),
            );
            Ok((
                200,
                serde_json::to_value(response).unwrap_or_else(|_| json!({})),
            ))
        }
        ("POST", "/v1/platform/collectors/heartbeat") => {
            require_header_token(headers, "x-collector-token", &config.collector_token)?;
            let payload: Value = parse_json(body)?;
            let collector_id = header_value(headers, "x-collector-id")
                .map(str::to_string)
                .or_else(|| {
                    payload
                        .get("collector_id")
                        .and_then(Value::as_str)
                        .map(str::to_string)
                })
                .unwrap_or_else(|| "unknown".to_string());
            let mut entry = payload;
            if let Some(object) = entry.as_object_mut() {
                object.insert("received_at".to_string(), json!(now_rfc3339()));
            }
            if let Ok(mut registry) = collectors.lock() {
                registry.insert(collector_id.clone(), entry);
            }
            Ok((
                200,
                json!({
                    "status": "ok",
                    "collector_id": collector_id,
                    "server_time": now_rfc3339(),
                }),
            ))
        }
        ("GET", "/v1/platform/collectors") => {
            let items = collectors
                .lock()
                .map(|registry| {
                    let mut items: Vec<Value> = registry.values().cloned().collect();
                    items.sort_by(|left, right| {
                        let left_key = left.get("received_at").and_then(Value::as_str);
                        let right_key = right.get("received_at").and_then(Value::as_str);
                        right_key.cmp(&left_key)
                    });
                    items
                })
                .unwrap_or_default();
            let total = items.len();
            Ok((200, json!({"items": items, "total": total})))
        }
        ("GET", "/v1/sessions") => {
            let limit = query_value(query, "limit")
                .and_then(|value| value.parse::<usize>().ok())
                .unwrap_or(50)
                .clamp(1, 200);
            let sessions = store
                .list_sessions(limit)
                .map_err(|error| HttpError::internal(error.to_string()))?;
            Ok((200, json!({"items": sessions, "total": sessions.len()})))
        }
        ("POST", "/v1/sessions/focus/resolve") => {
            let request: FocusResolveRequest = parse_json(body)?;
            let response = store
                .resolve_focus(&request)
                .map_err(|error| HttpError::internal(error.to_string()))?;
            if response.matched {
                if let Some(session_key) = response.session_key.clone() {
                    let changed = focus_state.set_resolved(
                        Some(session_key),
                        format!("matched · {}", response.match_reason.join(",")),
                    );
                    if changed {
                        if let Ok(mut state) = overlay_state.lock() {
                            *state = OverlayState::default();
                        }
                    }
                    sync_overlay_state(store, overlay_state, focus_state, None);
                }
            }
            Ok((
                200,
                serde_json::to_value(response).unwrap_or_else(|_| json!({})),
            ))
        }
        ("GET", "/v1/overlay/focus") => {
            let snapshot = focus_state.snapshot();
            let source = snapshot.source.map(|source| match source {
                crate::focus::FocusSource::Uia => "uia",
                crate::focus::FocusSource::UiaAssist => "uia-assist",
                crate::focus::FocusSource::CdpAssist => "cdp-assist",
                crate::focus::FocusSource::MemoryBuffer => "memory-buffer",
                crate::focus::FocusSource::NativeLog => "native-log",
            });
            let overlay_refresh = overlay_state.lock().ok().map(|state| {
                let millis = |time: Option<std::time::SystemTime>| {
                    time.map(|value| {
                        value
                            .duration_since(std::time::UNIX_EPOCH)
                            .map(|duration| duration.as_millis() as u64)
                            .unwrap_or(0)
                    })
                };
                json!({
                    "requested_at": millis(state.refresh_requested_at),
                    "handled_at": millis(state.refresh_handled_at),
                    "customer_text": state.customer_text,
                    "draft": state.draft,
                    "status": state.status,
                })
            });
            Ok((
                200,
                json!({
                    "session_key": snapshot.session_key,
                    "status": snapshot.status,
                    "source": source,
                    "native_log_active": focus_state.native_log_active(),
                    "verbose_log": focus_state.verbose_logging(),
                    "updated_at": snapshot.updated_at.map(|value| value.duration_since(std::time::UNIX_EPOCH).map(|duration| duration.as_millis() as u64).unwrap_or(0)),
                    "overlay_refresh": overlay_refresh,
                }),
            ))
        }
        ("GET", "/v1/overlay/focus/history") => {
            let items = focus_state
                .trace()
                .into_iter()
                .map(|entry| {
                    json!({
                        "at_millis": entry.at_millis,
                        "event": entry.event,
                        "detail": entry.detail,
                    })
                })
                .collect::<Vec<_>>();
            Ok((200, json!({"items": items})))
        }
        ("POST", "/v1/overlay/focus/verbose-log") => {
            require_overlay_token(&config.overlay_token, query)?;
            let enabled = query_value(query, "enabled")
                .map(|value| {
                    matches!(
                        value.to_ascii_lowercase().as_str(),
                        "1" | "true" | "on" | "yes"
                    )
                })
                .ok_or_else(|| HttpError {
                    status: 400,
                    message: "enabled query parameter is required".to_string(),
                })?;
            focus_state.set_verbose_logging(enabled);
            focus_state.record_trace("verbose_log_changed", format!("enabled={enabled}"));
            Ok((200, json!({"verbose_log": enabled})))
        }
        ("GET", "/v1/overlay/pushes") => {
            require_overlay_token(&config.overlay_token, query)?;
            let session_key = query_value(query, "session_key").filter(|value| !value.is_empty());
            let after_sequence = query_value(query, "after_sequence")
                .and_then(|value| value.parse::<u64>().ok())
                .unwrap_or(0);
            let limit = query_value(query, "limit")
                .and_then(|value| value.parse::<usize>().ok())
                .unwrap_or(100)
                .clamp(1, 500);
            let (items, last_sequence) = store
                .list_pushes(session_key.as_deref(), after_sequence, limit)
                .map_err(|error| HttpError::internal(error.to_string()))?;
            Ok((200, json!({"items": items, "last_sequence": last_sequence})))
        }
        _ => {
            if let Some(session_id) = path
                .strip_prefix("/v1/sessions/")
                .and_then(|value| value.strip_suffix("/messages"))
            {
                if method == "GET" {
                    let limit = query_value(query, "limit")
                        .and_then(|value| value.parse::<usize>().ok())
                        .unwrap_or(50)
                        .clamp(1, 500);
                    return match store
                        .list_messages(session_id, limit)
                        .map_err(|error| HttpError::internal(error.to_string()))?
                    {
                        Some(items) => Ok((200, json!({"items": items, "total": items.len()}))),
                        None => Err(HttpError::not_found("session not found")),
                    };
                }
            }
            Err(HttpError::not_found("route not found"))
        }
    }
}

#[derive(Debug)]
struct HttpError {
    status: u16,
    message: String,
}

impl HttpError {
    fn not_found(message: &str) -> Self {
        Self {
            status: 404,
            message: message.to_string(),
        }
    }

    fn unauthorized(message: &str) -> Self {
        Self {
            status: 401,
            message: message.to_string(),
        }
    }

    fn internal(message: String) -> Self {
        Self {
            status: 500,
            message,
        }
    }
}

fn require_header_token(
    headers: &[(String, String)],
    name: &str,
    expected: &str,
) -> Result<(), HttpError> {
    if expected.is_empty() {
        return Ok(());
    }
    let supplied = header_value(headers, name).unwrap_or_default();
    if constant_time_eq(supplied.as_bytes(), expected.as_bytes()) {
        Ok(())
    } else {
        Err(HttpError::unauthorized("collector token is invalid"))
    }
}

fn header_value<'a>(headers: &'a [(String, String)], name: &str) -> Option<&'a str> {
    let name = name.to_ascii_lowercase();
    headers
        .iter()
        .find(|(key, _)| *key == name)
        .map(|(_, value)| value.as_str())
}

fn require_overlay_token(expected: &str, query: &str) -> Result<(), HttpError> {
    if expected.is_empty() {
        return Ok(());
    }
    let supplied = query_value(query, "token").unwrap_or_default();
    if constant_time_eq(supplied.as_bytes(), expected.as_bytes()) {
        Ok(())
    } else {
        Err(HttpError::unauthorized("overlay token is invalid"))
    }
}

fn constant_time_eq(left: &[u8], right: &[u8]) -> bool {
    if left.len() != right.len() {
        return false;
    }
    let mut diff = 0u8;
    for (a, b) in left.iter().zip(right.iter()) {
        diff |= a ^ b;
    }
    diff == 0
}

fn parse_json<T: serde::de::DeserializeOwned>(body: &str) -> Result<T, HttpError> {
    serde_json::from_str(body).map_err(|error| HttpError {
        status: 400,
        message: error.to_string(),
    })
}

fn split_url(url: &str) -> (&str, &str) {
    match url.split_once('?') {
        Some((path, query)) => (path, query),
        None => (url, ""),
    }
}

fn query_value(query: &str, name: &str) -> Option<String> {
    for pair in query.split('&') {
        let (key, value) = pair.split_once('=').unwrap_or((pair, ""));
        if key == name {
            return Some(urldecode(value));
        }
    }
    None
}

fn urldecode(value: &str) -> String {
    let bytes = value.as_bytes();
    let mut output = Vec::with_capacity(bytes.len());
    let mut index = 0;
    while index < bytes.len() {
        match bytes[index] {
            b'%' if index + 2 < bytes.len() => {
                let high = (bytes[index + 1] as char).to_digit(16).unwrap_or(0) as u8;
                let low = (bytes[index + 2] as char).to_digit(16).unwrap_or(0) as u8;
                output.push(high * 16 + low);
                index += 3;
            }
            b'+' => {
                output.push(b' ');
                index += 1;
            }
            byte => {
                output.push(byte);
                index += 1;
            }
        }
    }
    String::from_utf8_lossy(&output).to_string()
}

fn respond_json<T: Serialize>(request: Request, status: u16, value: &T) {
    let body = serde_json::to_string(value)
        .unwrap_or_else(|_| "{\"error\":\"serialization\"}".to_string());
    let response = Response::from_string(body)
        .with_status_code(status)
        .with_header(
            Header::from_bytes("Content-Type", "application/json; charset=utf-8")
                .expect("static header is valid"),
        );
    let _ = request.respond(response);
}
