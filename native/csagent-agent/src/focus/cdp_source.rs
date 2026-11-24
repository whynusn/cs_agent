//! CEF DevTools push channel for conversation-switch observation.
//!
//! Qianniu's chat UI is a CEF web view that exposes no UIA selection events
//! (verified on the current build: clicking a conversation row raises only
//! window-focus events). When Qianniu is started with
//! `--remote-debugging-port`, this source attaches to the page over the
//! DevTools protocol and probes the selected conversation row on a short
//! interval. A changed observation is resolved against the store exactly like
//! a UIA observation and can switch focus ahead of the native log line.
//!
//! Trace markers emitted by this module (so a test run can be attributed to
//! the channel that actually drove each switch):
//! - `cdp_targets`             discovery result (chosen page path / none)
//! - `cdp_attached`            websocket attached, first observation baseline
//! - `cdp_observation_changed` the selected-row signature changed
//! - `cdp_focus_switched`      the observation matched a session and took focus
//! - `cdp_unmatched`           observation changed but no known session matched
//! - `cdp_error`               discovery/attach/protocol error (reconnect follows)
//!
//! Row text is never written to the trace: only class names, DOM attributes
//! and text lengths are logged (customer data stays out of the logs).

use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use csagent_proto::FocusResolveRequest;
use serde_json::{json, Value};
use tungstenite::Message;

use crate::config::AgentConfig;
use crate::overlay::OverlayState;
use crate::store::Store;

use super::render::render_focus_with_reset;
use super::resolve::{extract_buyer_id, extract_conversation_id};
use super::FocusState;

/// Runs until process exit: discover the Qianniu CEF page, attach, probe, and
/// reconnect on any failure. Each attach consumes the page until the websocket
/// dies, so a fresh discovery always follows a detach.
pub(super) fn run_cdp_loop(
    config: AgentConfig,
    store: Arc<Store>,
    focus_state: Arc<FocusState>,
    overlay_state: Arc<Mutex<OverlayState>>,
) {
    let probe_interval = Duration::from_millis(config.focus_cdp_probe_interval_ms.max(100));
    let mut last_status = String::new();
    loop {
        let status = match discover_target(&config.focus_cdp_url) {
            Some((ws_url, page_path)) => {
                focus_state.record_trace("cdp_targets", format!("page={page_path}"));
                match attach_and_probe(
                    &ws_url,
                    probe_interval,
                    &config,
                    &store,
                    &focus_state,
                    &overlay_state,
                ) {
                    Ok(()) => "detached".to_string(),
                    Err(error) => {
                        focus_state.record_trace("cdp_error", &error);
                        format!("error: {error}")
                    }
                }
            }
            None => "no-page-target".to_string(),
        };
        // Only trace status flips; repeated identical failures stay quiet so
        // the bounded trace ring keeps room for switch evidence.
        if status != last_status {
            if !last_status.is_empty() || status != "no-page-target" {
                focus_state.record_trace("cdp_status", format!("from={last_status:?} to={status}"));
            }
            last_status = status;
        }
        std::thread::sleep(Duration::from_secs(2));
    }
}

/// Find the Qianniu CEF page target. Returns the websocket debugger URL and a
/// redacted page path (query strings stripped — they may carry tokens).
fn discover_target(base_url: &str) -> Option<(String, String)> {
    let url = format!("{}/json/list", base_url.trim_end_matches('/'));
    let body = ureq::get(&url)
        .timeout(Duration::from_secs(2))
        .call()
        .ok()?
        .into_string()
        .ok()?;
    let targets = serde_json::from_str::<Vec<Value>>(&body).ok()?;
    let mut fallback: Option<(String, String)> = None;
    for target in &targets {
        if target.get("type").and_then(Value::as_str) != Some("page") {
            continue;
        }
        let Some(ws_url) = target
            .get("webSocketDebuggerUrl")
            .and_then(Value::as_str)
            .map(str::to_string)
        else {
            continue;
        };
        let page_url = target.get("url").and_then(Value::as_str).unwrap_or("");
        let title = target.get("title").and_then(Value::as_str).unwrap_or("");
        let path = page_url.split(['?', '#']).next().unwrap_or("").to_string();
        if page_url.to_ascii_lowercase().contains("aliworkbench") || title.contains("千牛") {
            return Some((ws_url, path));
        }
        if fallback.is_none() {
            fallback = Some((ws_url, path));
        }
    }
    fallback
}

/// Attach to the page and probe the selected-row signature until the socket
/// dies. Returns when the connection is lost; the caller reconnects.
fn attach_and_probe(
    ws_url: &str,
    probe_interval: Duration,
    config: &AgentConfig,
    store: &Arc<Store>,
    focus_state: &Arc<FocusState>,
    overlay_state: &Arc<Mutex<OverlayState>>,
) -> Result<(), String> {
    let (mut socket, _response) =
        tungstenite::client::connect(ws_url).map_err(|error| format!("ws connect: {error}"))?;
    let tcp_stream: &std::net::TcpStream = match socket.get_ref() {
        tungstenite::stream::MaybeTlsStream::Plain(stream) => stream,
        // TLS features are disabled for this crate; unreachable in practice.
        _ => return Err("tls streams are not supported for the CDP channel".to_string()),
    };
    tcp_stream
        .set_read_timeout(Some(Duration::from_millis(50)))
        .map_err(|error| format!("ws read timeout: {error}"))?;
    send_request(&mut socket, 1, &json!({"method": "Runtime.enable"}))?;

    let mut last_signature = String::new();
    let mut last_unmatched = Instant::now() - Duration::from_secs(30);
    let mut request_id = 1u64;
    loop {
        request_id += 1;
        let request = json!({
            "id": request_id,
            "method": "Runtime.evaluate",
            "params": {"expression": PROBE_JS, "returnByValue": true},
        });
        send_request(&mut socket, request_id, &request)?;
        std::thread::sleep(probe_interval);
        loop {
            match socket.read() {
                Ok(Message::Text(text)) => {
                    handle_protocol_message(
                        &text,
                        request_id,
                        &mut last_signature,
                        &mut last_unmatched,
                        config,
                        store,
                        focus_state,
                        overlay_state,
                    );
                }
                Ok(Message::Ping(payload)) => {
                    let _ = socket.send(Message::Pong(payload));
                }
                Ok(Message::Close(_)) => return Err("ws closed by peer".to_string()),
                Ok(_) => {}
                Err(tungstenite::Error::Io(ref error))
                    if error.kind() == std::io::ErrorKind::WouldBlock
                        || error.kind() == std::io::ErrorKind::TimedOut =>
                {
                    break;
                }
                Err(error) => return Err(format!("ws read: {error}")),
            }
        }
    }
}

fn send_request(
    socket: &mut tungstenite::WebSocket<tungstenite::stream::MaybeTlsStream<std::net::TcpStream>>,
    id: u64,
    method_and_params: &Value,
) -> Result<(), String> {
    let mut request = serde_json::Map::new();
    request.insert("id".to_string(), json!(id));
    if let Some(method) = method_and_params.get("method") {
        request.insert("method".to_string(), method.clone());
    }
    if let Some(params) = method_and_params.get("params") {
        request.insert("params".to_string(), params.clone());
    }
    socket
        .send(Message::Text(Value::Object(request).to_string().into()))
        .map_err(|error| format!("ws send: {error}"))
}

fn handle_protocol_message(
    text: &str,
    request_id: u64,
    last_signature: &mut String,
    last_unmatched: &mut Instant,
    config: &AgentConfig,
    store: &Arc<Store>,
    focus_state: &Arc<FocusState>,
    overlay_state: &Arc<Mutex<OverlayState>>,
) {
    let Ok(message) = serde_json::from_str::<Value>(text) else {
        return;
    };
    if message.get("id").and_then(Value::as_u64) != Some(request_id) {
        return;
    }
    let Some(signature) = message
        .pointer("/result/result/value")
        .and_then(Value::as_str)
    else {
        return;
    };
    if signature == *last_signature {
        return;
    }
    let first_observation = last_signature.is_empty();
    *last_signature = signature.to_string();
    let Ok(entries) = serde_json::from_str::<Vec<Value>>(signature) else {
        return;
    };
    // Redacted detail: class names, DOM attributes and text lengths only.
    let safe_detail = entries
        .iter()
        .map(|entry| {
            format!(
                "{}|{}|len={}",
                entry.get("cls").and_then(Value::as_str).unwrap_or(""),
                entry.get("attrs").and_then(Value::as_str).unwrap_or(""),
                entry.get("len").and_then(Value::as_u64).unwrap_or(0)
            )
        })
        .collect::<Vec<_>>()
        .join(" ;; ");
    if first_observation {
        focus_state.record_trace("cdp_attached", safe_detail);
        return;
    }
    focus_state.record_trace("cdp_observation_changed", safe_detail);

    let mut texts = Vec::new();
    for entry in &entries {
        if let Some(text) = entry.get("text").and_then(Value::as_str) {
            texts.push(text.to_string());
        }
        if let Some(attrs) = entry.get("attrs").and_then(Value::as_str) {
            texts.push(attrs.to_string());
        }
    }
    texts.retain(|text| !text.trim().is_empty());
    let request = FocusResolveRequest {
        platform: config.platform.clone(),
        shop_id: config.shop_id.clone(),
        conversation_id: extract_conversation_id(&texts),
        buyer_id: extract_buyer_id(&texts, &config.operator_account),
        account_id: (!config.operator_account.is_empty()).then(|| config.operator_account.clone()),
        hint_text: texts.first().cloned(),
        recent_texts: texts.iter().take(8).cloned().collect(),
    };
    match store.resolve_focus(&request) {
        Ok(response) if response.matched => {
            if let Some(session_key) = response.session_key.clone().filter(|key| !key.is_empty()) {
                let changed = focus_state.set_resolved_cdp_assist(
                    session_key,
                    format!("matched · {}", response.match_reason.join(",")),
                );
                if changed {
                    focus_state.record_trace(
                        "cdp_focus_switched",
                        format!("session_key={:?}", response.session_key),
                    );
                    render_focus_with_reset(store, overlay_state, focus_state, None, true);
                }
            }
        }
        Ok(response) => {
            if last_unmatched.elapsed() >= Duration::from_secs(5) {
                *last_unmatched = Instant::now();
                let reason = if response.candidates.is_empty() {
                    "no_identity_or_session"
                } else {
                    "candidates_only"
                };
                focus_state.record_trace(
                    "cdp_unmatched",
                    format!("reason={reason} candidates={}", response.candidates.len()),
                );
            }
        }
        Err(error) => {
            if last_unmatched.elapsed() >= Duration::from_secs(5) {
                *last_unmatched = Instant::now();
                focus_state.record_trace("cdp_unmatched", format!("resolve_error={error}"));
            }
        }
    }
}

/// Probe the live DOM for the currently selected conversation row. Returns a
/// JSON array of compact signatures (class, identity-ish DOM attributes, row
/// text and its length). Evaluated every probe interval over CDP.
const PROBE_JS: &str = r#"(() => {
  const sig = (el) => {
    if (!el) return null;
    let cls = '';
    if (typeof el.className === 'string') cls = el.className;
    else if (el.className && el.className.baseVal) cls = el.className.baseVal;
    const attrs = [];
    for (let i = 0; i < el.attributes.length && i < 16; i++) {
      const a = el.attributes[i];
      if (a.name.indexOf('data-') === 0 || a.name === 'href' || a.name === 'id') {
        attrs.push(a.name + '=' + a.value);
      }
    }
    const t = (el.innerText || '').replace(/\s+/g, ' ').trim();
    return { cls: String(cls).slice(0, 100), attrs: attrs.join('|').slice(0, 160), text: t.slice(0, 60), len: t.length };
  };
  const sels = ['[aria-selected="true"]', '[class*="selected"]', '[class*="active"]', '[class*="current"]', '[class*="checked"]'];
  const out = [];
  for (const s of sels) {
    let nodes;
    try { nodes = document.querySelectorAll(s); } catch (e) { continue; }
    for (const n of nodes) {
      if (out.length >= 6) break;
      const x = sig(n);
      if (x && !out.some(o => o.cls === x.cls && o.attrs === x.attrs && o.text === x.text)) out.push(x);
    }
    if (out.length >= 6) break;
  }
  return JSON.stringify(out);
})()"#;
