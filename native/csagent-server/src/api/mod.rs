//! Minimal HTTP surface: health, knowledge listing, decision execution/audit.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::Duration;

use serde::Serialize;
use serde_json::{json, Value};
use tiny_http::{Header, Request, Response, Server};

use crate::infra::SqliteStore;
use crate::knowledge::KnowledgePack;
use crate::workflow::types::DecisionRequest;
use crate::workflow::DecisionWorkflow;

pub struct AppState {
    pub workflow: Arc<DecisionWorkflow>,
    pub store: SqliteStore,
    pub pack: Arc<KnowledgePack>,
    pub llm_configured: bool,
}

fn error_response(status: u16, message: &str) -> (u16, Value) {
    (status, json!({"error": message}))
}

pub fn dispatch(method: &str, path: &str, body: &str, state: &AppState) -> (u16, Value) {
    match (method, path) {
        ("GET", "/health") | ("GET", "/healthz") => {
            let units = state.pack.published_units().len();
            let decisions = state.store.decision_count().unwrap_or(0);
            (
                200,
                json!({
                    "status": "ok",
                    "service": "cs-agent-server",
                    "protocol": "v1",
                    "knowledge_units": units,
                    "pack_version": state.pack.pack_version,
                    "decisions": decisions,
                    "llm_configured": state.llm_configured,
                }),
            )
        }
        ("GET", "/v1/knowledge") => {
            let units: Vec<Value> = state
                .pack
                .published_units()
                .into_iter()
                .map(|unit| {
                    json!({
                        "knowledge_id": unit.knowledge_id,
                        "title": unit.title,
                        "kind": unit.kind,
                        "intent": unit.intent,
                        "application_mode": unit.application_mode,
                        "template_mode": unit.template_mode,
                        "priority": unit.priority,
                        "version": unit.version,
                    })
                })
                .collect();
            (
                200,
                json!({
                    "pack_version": state.pack.pack_version,
                    "total": units.len(),
                    "items": units,
                }),
            )
        }
        ("POST", "/v1/decisions") => {
            let request: DecisionRequest = match serde_json::from_str(body) {
                Ok(value) => value,
                Err(error) => {
                    return error_response(400, &format!("invalid decision request: {error}"))
                }
            };
            if request.message.trim().is_empty() {
                return error_response(400, "message is required");
            }
            match state.workflow.run(request) {
                Ok(response) => match serde_json::to_value(response) {
                    Ok(value) => (200, value),
                    Err(error) => error_response(500, &format!("serialization error: {error}")),
                },
                Err(error) => error_response(500, &error.to_string()),
            }
        }
        ("GET", path) if path.starts_with("/v1/decisions/") => {
            let decision_id = &path["/v1/decisions/".len()..];
            if decision_id.is_empty() || decision_id.contains('/') {
                return error_response(404, "decision not found");
            }
            match state.store.get_decision_response(decision_id) {
                Ok(Some(value)) => (200, value),
                Ok(None) => error_response(404, "decision not found"),
                Err(error) => error_response(500, &format!("store error: {error}")),
            }
        }
        _ => error_response(404, "route not found"),
    }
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

fn handle(mut request: Request, state: &Arc<AppState>) {
    let method = request.method().as_str().to_string();
    let path = request.url().split('?').next().unwrap_or("/").to_string();
    let mut body = String::new();
    if request.as_reader().read_to_string(&mut body).is_err() {
        respond_json(request, 400, &json!({"error": "invalid request body"}));
        return;
    }
    let (status, value) = dispatch(&method, &path, &body, state);
    respond_json(request, status, &value);
}

pub fn serve_server(
    server: Server,
    state: Arc<AppState>,
    workers: usize,
    shutdown: Arc<AtomicBool>,
) -> Result<(), String> {
    let server = Arc::new(server);
    let mut handles = Vec::with_capacity(workers.max(1));
    for _ in 0..workers.max(1) {
        let server = Arc::clone(&server);
        let state = Arc::clone(&state);
        let shutdown = Arc::clone(&shutdown);
        handles.push(std::thread::spawn(move || {
            while !shutdown.load(Ordering::Acquire) {
                match server.recv_timeout(Duration::from_millis(200)) {
                    Ok(Some(request)) => handle(request, &state),
                    Ok(None) => continue,
                    Err(_) => break,
                }
            }
        }));
    }
    for handle in handles {
        let _ = handle.join();
    }
    Ok(())
}

pub fn serve(
    address: &str,
    state: Arc<AppState>,
    workers: usize,
    shutdown: Arc<AtomicBool>,
) -> Result<(), String> {
    let server = Server::http(address).map_err(|error| error.to_string())?;
    serve_server(server, state, workers, shutdown)
}
