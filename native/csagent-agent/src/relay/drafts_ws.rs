//! T5 drafts websocket client: receives decision pushes from the server.
//!
//! The client connects to `/v1/overlay/ws`, replays the local sequence gap,
//! caches every decision push into the local store and triggers an overlay
//! refresh when the push belongs to the currently focused session.  Overlay
//! copy/dismiss actions observed by the native window are sent back as
//! `action` messages; delivery failures reconnect with an escalating backoff.

use std::io::ErrorKind;
use std::net::TcpStream;
use std::time::{Duration, Instant};

use serde_json::{json, Value};
use tungstenite::stream::MaybeTlsStream;
use tungstenite::{Message, WebSocket};

use super::RelayContext;

type WsStream = WebSocket<MaybeTlsStream<TcpStream>>;

/// Short non-blocking read poll so focus changes and overlay actions are
/// drained promptly even when the server sends no frames for a long time.
const READ_POLL_MS: u64 = 200;
const PING_INTERVAL_SECS: u64 = 25;
const LONG_LIVED_CONNECTION: Duration = Duration::from_secs(60);
const MAX_BACKOFF_MS: u64 = 30_000;

/// Spawn the drafts websocket client thread.
pub(crate) fn spawn(context: RelayContext) {
    let _ = std::thread::Builder::new()
        .name("csagent-relay-drafts-ws".to_string())
        .spawn(move || connect_loop(context));
}

fn connect_loop(context: RelayContext) {
    let mut backoff_ms = 1_000u64;
    loop {
        match connect_and_serve(&context) {
            Ok(lived) => {
                if lived >= LONG_LIVED_CONNECTION {
                    backoff_ms = 1_000;
                }
            }
            Err(error) => {
                eprintln!("csagent-agent: drafts websocket error={error}");
            }
        }
        std::thread::sleep(Duration::from_millis(backoff_ms));
        backoff_ms = (backoff_ms.saturating_mul(2)).min(MAX_BACKOFF_MS);
    }
}

fn build_ws_request(
    base_url: &str,
    token: &str,
    cursor: u64,
) -> Result<tungstenite::http::Request<()>, String> {
    use tungstenite::client::IntoClientRequest;

    let url = format!("{base_url}/v1/overlay/ws?last_cursor={cursor}");
    let mut request = url
        .as_str()
        .into_client_request()
        .map_err(|error| error.to_string())?;
    if !token.is_empty() {
        let value =
            tungstenite::http::HeaderValue::from_str(token).map_err(|error| error.to_string())?;
        request.headers_mut().insert("x-overlay-token", value);
    }
    Ok(request)
}

fn connect_and_serve(context: &RelayContext) -> Result<Duration, String> {
    let request = build_ws_request(
        &context.ws_base_url,
        &context.overlay_token,
        context.store.last_push_cursor(),
    )?;
    let (mut websocket, _response) =
        tungstenite::connect(request).map_err(|error| error.to_string())?;
    if let MaybeTlsStream::Plain(tcp) = websocket.get_ref() {
        let _ = tcp.set_read_timeout(Some(Duration::from_millis(READ_POLL_MS)));
    }
    send_cache_state(context, &mut websocket)?;
    let started = Instant::now();
    serve(context, &mut websocket)?;
    Ok(started.elapsed())
}

fn serve(context: &RelayContext, websocket: &mut WsStream) -> Result<(), String> {
    let mut last_ping = Instant::now();
    let mut last_focus_key = context.focus_state.current();
    loop {
        drain_pending_action(context, websocket)?;
        drain_focus_change(context, websocket, &mut last_focus_key)?;
        if last_ping.elapsed() >= Duration::from_secs(PING_INTERVAL_SECS) {
            websocket
                .send(Message::Ping(Vec::new()))
                .map_err(|error| error.to_string())?;
            last_ping = Instant::now();
        }
        match websocket.read() {
            Ok(Message::Text(text)) => handle_text(context, websocket, &text)?,
            Ok(Message::Ping(data)) => websocket
                .send(Message::Pong(data))
                .map_err(|error| error.to_string())?,
            Ok(Message::Close(_)) => return Err("server closed the drafts stream".to_string()),
            Ok(Message::Binary(_) | Message::Pong(_) | Message::Frame(_)) => {}
            Err(tungstenite::Error::Io(error))
                if matches!(error.kind(), ErrorKind::WouldBlock | ErrorKind::TimedOut) =>
            {
                // No frame within the poll window: continue draining local changes.
            }
            Err(error) => return Err(error.to_string()),
        }
    }
}

fn send_text(websocket: &mut WsStream, payload: Value) -> Result<(), String> {
    websocket
        .send(Message::Text(payload.to_string()))
        .map_err(|error| error.to_string())
}

fn send_cache_state(context: &RelayContext, websocket: &mut WsStream) -> Result<(), String> {
    let sessions = context
        .store
        .list_sessions(500)
        .map_err(|error| error.to_string())?;
    let entries = sessions
        .iter()
        .filter_map(|session| session.get("session_key").and_then(Value::as_str))
        .map(|session_key| {
            json!({
                "session_key": session_key,
                "last_sequence": context.store.max_push_sequence(Some(session_key)),
                "last_cursor": context.store.last_push_cursor(),
            })
        })
        .collect::<Vec<_>>();
    send_text(
        websocket,
        json!({"type": "cache_state", "sessions": entries}),
    )
}

fn drain_pending_action(context: &RelayContext, websocket: &mut WsStream) -> Result<(), String> {
    let pending = context
        .overlay_state
        .lock()
        .map(|mut state| state.pending_action.take())
        .unwrap_or(None);
    if let Some(action) = pending {
        let payload = json!({
            "type": "action",
            "push_id": action.push_id,
            "action": action.action,
        });
        send_text(websocket, payload)?;
    }
    Ok(())
}

fn drain_focus_change(
    context: &RelayContext,
    websocket: &mut WsStream,
    last_focus_key: &mut Option<String>,
) -> Result<(), String> {
    let current = context.focus_state.current();
    if &current == last_focus_key {
        return Ok(());
    }
    let state = focus_change_state(&current, last_focus_key);
    send_text(
        websocket,
        json!({"type": "focus", "session_key": current, "state": state}),
    )?;
    *last_focus_key = current;
    Ok(())
}

fn focus_change_state(current: &Option<String>, last: &Option<String>) -> &'static str {
    match (current, last) {
        (Some(_), Some(_)) => "session_switch",
        (Some(_), None) => "focus_gained",
        (None, Some(_)) => "focus_cleared",
        (None, None) => "focus_refresh",
    }
}

/// Handle one server frame.  Decision pushes are detected tolerantly: either
/// `type == "decision"` or any frame carrying a `decision` object.
fn handle_text(context: &RelayContext, websocket: &mut WsStream, text: &str) -> Result<(), String> {
    let value: Value = match serde_json::from_str(text) {
        Ok(value) => value,
        Err(_) => return Ok(()),
    };
    let message_type = value.get("type").and_then(Value::as_str);
    if message_type == Some("sync_complete") {
        // If the server still has pushes beyond our local cursor, request a
        // cursor-driven replay instead of relying on the limited cache_state.
        if let Some(max_cursor) = value.get("max_cursor").and_then(Value::as_u64) {
            let local_cursor = context.store.last_push_cursor();
            if max_cursor > local_cursor {
                send_text(
                    websocket,
                    json!({"type": "sync", "last_cursor": local_cursor}),
                )?;
            }
        }
        return Ok(());
    }
    if message_type == Some("focus") {
        let state = value.get("state").and_then(Value::as_str).unwrap_or("");
        let requested = if state == "focus_cleared" {
            None
        } else {
            value
                .get("session_key")
                .and_then(Value::as_str)
                .map(str::to_string)
        };
        if context.focus_state.set_server_focus(requested) {
            crate::focus::render_focus(
                &context.store,
                &context.overlay_state,
                &context.focus_state,
                None,
            );
        }
        return Ok(());
    }
    let is_push = message_type == Some("decision") || value.get("decision").is_some();
    if !is_push {
        // ack / sync_complete / pong and anything unrecognized: nothing to do.
        return Ok(());
    }

    if let Some(cursor) = value.get("cursor").and_then(Value::as_u64) {
        let _ = context.store.advance_push_cursor(cursor);
    }
    let inserted = context.store.upsert_push_value(&value).unwrap_or(false);
    let session_key = value.get("session_key").and_then(Value::as_str);
    if inserted
        && session_key.is_some_and(|key| Some(key) == context.focus_state.current().as_deref())
    {
        crate::focus::render_focus(
            &context.store,
            &context.overlay_state,
            &context.focus_state,
            None,
        );
    }
    if let Some(push_id) = value.get("push_id").and_then(Value::as_str) {
        send_text(websocket, json!({"type": "ack", "push_id": push_id}))?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::{build_ws_request, focus_change_state};

    #[test]
    fn ws_request_uses_header_token_instead_of_query_string() {
        let request =
            build_ws_request("ws://127.0.0.1:8000", "secret token", 42).expect("ws request builds");
        assert_eq!(
            request.uri().to_string(),
            "ws://127.0.0.1:8000/v1/overlay/ws?last_cursor=42"
        );
        assert_eq!(
            request
                .headers()
                .get("x-overlay-token")
                .and_then(|value| value.to_str().ok()),
            Some("secret token")
        );
    }

    #[test]
    fn ws_request_omits_header_when_token_is_empty() {
        let request = build_ws_request("ws://127.0.0.1:8000", "", 0).expect("ws request builds");
        assert!(request.headers().get("x-overlay-token").is_none());
        assert_eq!(
            request.uri().to_string(),
            "ws://127.0.0.1:8000/v1/overlay/ws?last_cursor=0"
        );
    }

    #[test]
    fn focus_change_state_maps_all_transitions() {
        let a = Some("v1/qianniu/1".to_string());
        let b = Some("v1/qianniu/2".to_string());
        assert_eq!(focus_change_state(&a, &None), "focus_gained");
        assert_eq!(focus_change_state(&b, &a), "session_switch");
        assert_eq!(focus_change_state(&None, &a), "focus_cleared");
        assert_eq!(focus_change_state(&None, &None), "focus_refresh");
    }
}
