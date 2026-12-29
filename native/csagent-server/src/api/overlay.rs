use std::collections::HashMap;
use std::io::{self, Cursor, Read, Write};
use std::net::TcpStream;
use std::sync::mpsc::{self, Receiver, Sender, TryRecvError};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use csagent_proto::now_rfc3339;
use serde_json::{json, Value};
use tungstenite::handshake::server::{
    ErrorResponse as WsErrorResponse, Request as WsRequest, Response as WsResponse,
};
use tungstenite::{Message, WebSocket};

use crate::api::{AppState, RequestContext};

const READ_POLL_MS: u64 = 50;
const REPLAY_BATCH: usize = 200;
const REPLAY_MAX_BATCHES: usize = 10;
const SESSION_SYNC_BATCH: usize = 100;
const SESSION_SYNC_MAX_BATCHES: usize = 5;

#[derive(Debug, Clone)]
struct HubClient {
    session_key: Option<String>,
    sender: Sender<Value>,
}

#[derive(Debug, Default)]
struct HubInner {
    next_id: u64,
    clients: HashMap<u64, HubClient>,
    focused_session_key: Option<String>,
}

#[derive(Debug, Clone, Default)]
pub struct OverlayHub {
    inner: Arc<Mutex<HubInner>>,
}

impl OverlayHub {
    pub fn connect(&self, session_key: Option<String>) -> (u64, Receiver<Value>) {
        let (sender, receiver) = mpsc::channel();
        let mut inner = self.inner.lock().unwrap_or_else(PoisonError::into_inner);
        inner.next_id += 1;
        let id = inner.next_id;
        inner.clients.insert(
            id,
            HubClient {
                session_key,
                sender,
            },
        );
        (id, receiver)
    }

    pub fn disconnect(&self, id: u64) {
        let mut inner = self.inner.lock().unwrap_or_else(PoisonError::into_inner);
        inner.clients.remove(&id);
    }

    pub fn publish_push(&self, push: &Value) -> usize {
        let session_key = push.get("session_key").and_then(Value::as_str);
        let mut inner = self.inner.lock().unwrap_or_else(PoisonError::into_inner);
        let mut delivered = 0usize;
        let mut dead = Vec::new();
        for (id, client) in &inner.clients {
            let target_matches = match client.session_key.as_deref() {
                None | Some("*") => true,
                Some(key) => Some(key) == session_key,
            };
            if !target_matches {
                continue;
            }
            if client.sender.send(push.clone()).is_ok() {
                delivered += 1;
            } else {
                dead.push(*id);
            }
        }
        for id in dead {
            inner.clients.remove(&id);
        }
        delivered
    }

    pub fn publish_focus(&self, session_key: Option<String>, source: &str) -> usize {
        let message = json!({
            "type": "focus",
            "session_key": session_key,
            "state": if session_key.is_some() { "focus_gained" } else { "focus_cleared" },
            "source": source,
            "server_time": now_rfc3339(),
        });
        let mut inner = self.inner.lock().unwrap_or_else(PoisonError::into_inner);
        inner.focused_session_key = session_key;
        let mut delivered = 0usize;
        let mut dead = Vec::new();
        for (id, client) in &inner.clients {
            if client.sender.send(message.clone()).is_ok() {
                delivered += 1;
            } else {
                dead.push(*id);
            }
        }
        for id in dead {
            inner.clients.remove(&id);
        }
        delivered
    }

    pub fn focused_session_key(&self) -> Option<String> {
        self.inner
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .focused_session_key
            .clone()
    }

    pub fn set_focused_session_key(&self, session_key: Option<String>) {
        self.inner
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .focused_session_key = session_key;
    }

    pub fn connection_count(&self) -> usize {
        self.inner
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clients
            .len()
    }

    pub fn snapshot(&self) -> Value {
        let inner = self.inner.lock().unwrap_or_else(PoisonError::into_inner);
        let mut sessions: HashMap<String, usize> = HashMap::new();
        for client in inner.clients.values() {
            let key = client
                .session_key
                .clone()
                .unwrap_or_else(|| "*".to_string());
            *sessions.entry(key).or_insert(0) += 1;
        }
        json!({
            "total": inner.clients.len(),
            "wildcard": inner.clients.values().filter(|client| client.session_key.is_none() || client.session_key.as_deref() == Some("*")).count(),
            "focused_session_key": inner.focused_session_key,
            "sessions": sessions,
        })
    }
}

/// Stream used for the WebSocket handshake: replays the HTTP request bytes we
/// already consumed while parsing the route, then reads/writes the TCP socket.
pub struct PrefixedStream {
    prefix: Cursor<Vec<u8>>,
    inner: TcpStream,
}

impl PrefixedStream {
    pub fn new(prefix: Vec<u8>, inner: TcpStream) -> Self {
        Self {
            prefix: Cursor::new(prefix),
            inner,
        }
    }
}

impl Read for PrefixedStream {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        let read = self.prefix.read(buf)?;
        if read > 0 {
            return Ok(read);
        }
        self.inner.read(buf)
    }
}

impl Write for PrefixedStream {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        self.inner.write(buf)
    }

    fn flush(&mut self) -> io::Result<()> {
        self.inner.flush()
    }
}

type WsSocket = WebSocket<PrefixedStream>;

#[allow(clippy::result_large_err)]
pub fn serve_ws(stream: TcpStream, prefix: Vec<u8>, ctx: RequestContext, state: Arc<AppState>) {
    let _ = stream.set_read_timeout(Some(Duration::from_secs(5)));
    let _ = stream.set_write_timeout(Some(Duration::from_secs(5)));
    let callback = |_request: &WsRequest,
                    response: WsResponse|
     -> Result<WsResponse, WsErrorResponse> { Ok(response) };
    let mut websocket = match tungstenite::accept_hdr(PrefixedStream::new(prefix, stream), callback)
    {
        Ok(websocket) => websocket,
        Err(error) => {
            eprintln!("csagent-server: websocket handshake failed: {error}");
            return;
        }
    };
    let _ = websocket
        .get_mut()
        .inner
        .set_read_timeout(Some(Duration::from_millis(READ_POLL_MS)));
    let _ = websocket
        .get_mut()
        .inner
        .set_write_timeout(Some(Duration::from_secs(5)));

    let session_key = ctx
        .query
        .get("session_key")
        .map(|value| value.trim().to_string())
        .filter(|value| !value.is_empty());
    let last_sequence = ctx
        .query
        .get("last_sequence")
        .and_then(|value| value.parse::<u64>().ok())
        .unwrap_or(0);
    let last_cursor = ctx
        .query
        .get("last_cursor")
        .and_then(|value| value.parse::<u64>().ok())
        .unwrap_or(0);

    let (client_id, receiver) = state.hub.connect(session_key.clone());
    let result = serve_ws_loop(
        &mut websocket,
        &state,
        client_id,
        receiver,
        session_key,
        last_sequence,
        last_cursor,
    );
    state.hub.disconnect(client_id);
    if let Err(error) = result {
        eprintln!("csagent-server: websocket client disconnected: {error}");
    }
}

#[allow(clippy::too_many_arguments)]
fn serve_ws_loop(
    websocket: &mut WsSocket,
    state: &Arc<AppState>,
    client_id: u64,
    receiver: Receiver<Value>,
    session_key: Option<String>,
    last_sequence: u64,
    last_cursor: u64,
) -> Result<(), String> {
    if last_cursor > 0 {
        let _ = replay_after_cursor(websocket, state, last_cursor)?;
    } else {
        let items = state
            .store
            .list_overlay_pushes(session_key.as_deref(), last_sequence, 100)
            .map_err(|error| error.to_string())?;
        for item in items {
            send_value(websocket, &item)?;
        }
    }
    loop {
        loop {
            match receiver.try_recv() {
                Ok(value) => send_value(websocket, &value)?,
                Err(TryRecvError::Empty) => break,
                Err(TryRecvError::Disconnected) => return Ok(()),
            }
        }
        match websocket.read() {
            Ok(Message::Text(text)) => {
                handle_text(websocket, state, client_id, &text)?;
            }
            Ok(Message::Ping(data)) => {
                websocket
                    .send(Message::Pong(data))
                    .map_err(|error| error.to_string())?;
                websocket.flush().map_err(|error| error.to_string())?;
            }
            Ok(Message::Pong(_) | Message::Binary(_) | Message::Frame(_)) => {}
            Ok(Message::Close(_)) => return Ok(()),
            Err(tungstenite::Error::Io(error))
                if matches!(
                    error.kind(),
                    io::ErrorKind::WouldBlock
                        | io::ErrorKind::TimedOut
                        | io::ErrorKind::Interrupted
                ) => {}
            Err(tungstenite::Error::ConnectionClosed | tungstenite::Error::AlreadyClosed) => {
                return Ok(());
            }
            Err(error) => return Err(error.to_string()),
        }
    }
}

fn send_value(websocket: &mut WsSocket, value: &Value) -> Result<(), String> {
    websocket
        .send(Message::Text(value.to_string()))
        .map_err(|error| error.to_string())?;
    websocket.flush().map_err(|error| error.to_string())
}

fn handle_text(
    websocket: &mut WsSocket,
    state: &Arc<AppState>,
    client_id: u64,
    text: &str,
) -> Result<(), String> {
    let value: Value = match serde_json::from_str(text) {
        Ok(value) => value,
        Err(_) => return Ok(()),
    };
    let message_type = value.get("type").and_then(Value::as_str).unwrap_or("");
    match message_type {
        "ack" | "action" => {
            let push_id = value.get("push_id").and_then(Value::as_str).unwrap_or("");
            if push_id.is_empty() {
                return Ok(());
            }
            let action = if message_type == "action" {
                value
                    .get("action")
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|value| !value.is_empty())
            } else {
                None
            };
            let _ = state.store.acknowledge_overlay_push(push_id, action);
            let _ = state.store.add_audit(
                "overlay",
                &format!("overlay.{}", action.unwrap_or("ack")),
                "overlay_push",
                push_id,
                &json!({"transport": "ws"}),
            );
            send_value(
                websocket,
                &json!({"type": "ack", "push_id": push_id, "action": action}),
            )?;
        }
        "focus" => {
            let focus_state = value
                .get("state")
                .and_then(Value::as_str)
                .unwrap_or("")
                .trim()
                .to_lowercase();
            let focused = value.get("focused").and_then(Value::as_bool);
            let mut requested = value
                .get("session_key")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|value| !value.is_empty())
                .map(str::to_string);
            if focused == Some(false)
                || matches!(
                    focus_state.as_str(),
                    "focus_cleared" | "closed" | "blur" | "inactive"
                )
            {
                requested = None;
            }
            let _ = state.hub.publish_focus(requested.clone(), "ws");
            let _ = state.store.add_audit(
                "overlay",
                "overlay.focus",
                "session",
                requested.as_deref().unwrap_or("none"),
                &json!({"source": "ws", "state": focus_state}),
            );
            send_value(
                websocket,
                &json!({"type": "focus_ack", "session_key": requested, "state": focus_state}),
            )?;
        }
        "cache_state" | "sync" => {
            let requested = value.get("sessions").and_then(Value::as_array);
            let mut requested_sessions = 0usize;
            let mut sent_pushes = 0usize;
            if let Some(entries) = requested {
                let bounded = entries.iter().take(500);
                for entry in bounded {
                    requested_sessions += 1;
                    let Some(entry_key) = entry
                        .get("session_key")
                        .and_then(Value::as_str)
                        .map(str::trim)
                        .filter(|value| !value.is_empty())
                    else {
                        continue;
                    };
                    let last_seq = entry
                        .get("last_sequence")
                        .and_then(|raw| {
                            raw.as_u64()
                                .or_else(|| raw.as_str().and_then(|text| text.parse::<u64>().ok()))
                        })
                        .unwrap_or(0);
                    sent_pushes += sync_session(websocket, state, entry_key, last_seq)?;
                }
            } else if message_type == "sync" {
                let sync_cursor = value
                    .get("last_cursor")
                    .and_then(Value::as_u64)
                    .unwrap_or(0);
                if sync_cursor > 0 {
                    let (_, sent) = replay_after_cursor(websocket, state, sync_cursor)?;
                    sent_pushes += sent;
                }
            }
            let max_cursor = state
                .store
                .max_push_cursor()
                .map_err(|error| error.to_string())?;
            send_value(
                websocket,
                &json!({
                    "type": "sync_complete",
                    "requested_sessions": requested_sessions,
                    "sent_pushes": sent_pushes,
                    "max_cursor": max_cursor,
                    "focus_session_key": state.hub.focused_session_key(),
                    "server_time": now_rfc3339(),
                }),
            )?;
        }
        "ping" => {
            let max_cursor = state
                .store
                .max_push_cursor()
                .map_err(|error| error.to_string())?;
            send_value(
                websocket,
                &json!({
                    "type": "pong",
                    "focus_session_key": state.hub.focused_session_key(),
                    "max_cursor": max_cursor,
                    "server_time": now_rfc3339(),
                }),
            )?;
        }
        _ => {
            let _ = client_id;
        }
    }
    Ok(())
}

fn replay_after_cursor(
    websocket: &mut WsSocket,
    state: &Arc<AppState>,
    cursor: u64,
) -> Result<(u64, usize), String> {
    let mut cursor = cursor;
    let mut sent = 0usize;
    for _ in 0..REPLAY_MAX_BATCHES {
        let batch = state
            .store
            .list_overlay_pushes_after_cursor(cursor, REPLAY_BATCH)
            .map_err(|error| error.to_string())?;
        if batch.is_empty() {
            break;
        }
        for item in &batch {
            send_value(websocket, item)?;
            sent += 1;
        }
        cursor = batch
            .last()
            .and_then(|item| item.get("cursor"))
            .and_then(Value::as_u64)
            .unwrap_or(cursor);
        if batch.len() < REPLAY_BATCH {
            break;
        }
    }
    Ok((cursor, sent))
}

fn sync_session(
    websocket: &mut WsSocket,
    state: &Arc<AppState>,
    session_key: &str,
    last_sequence: u64,
) -> Result<usize, String> {
    if last_sequence == 0 {
        let items = state
            .store
            .list_latest_overlay_pushes(session_key, 5)
            .map_err(|error| error.to_string())?;
        for item in &items {
            send_value(websocket, item)?;
        }
        return Ok(items.len());
    }
    let mut sent = 0usize;
    let mut sequence = last_sequence;
    for _ in 0..SESSION_SYNC_MAX_BATCHES {
        let batch = state
            .store
            .list_overlay_pushes(Some(session_key), sequence, SESSION_SYNC_BATCH)
            .map_err(|error| error.to_string())?;
        if batch.is_empty() {
            break;
        }
        for item in &batch {
            send_value(websocket, item)?;
            sent += 1;
        }
        sequence = batch
            .last()
            .and_then(|item| item.get("sequence"))
            .and_then(Value::as_u64)
            .unwrap_or(sequence);
        if batch.len() < SESSION_SYNC_BATCH {
            break;
        }
    }
    Ok(sent)
}
