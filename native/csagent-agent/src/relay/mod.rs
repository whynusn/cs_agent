//! Relay trunks to the remote decision server.
//!
//! * T4 ([`uplink`]): forwards accepted collector batches to
//!   `/v1/platform/events/batch` with a crash-safe outbox.
//! * T5 ([`drafts_ws`]): WebSocket client for `/v1/overlay/ws`; server
//!   decision pushes are cached locally and drive overlay refreshes.
//! * T7 ([`focus_report`]): periodically uploads focus transitions to
//!   `/v1/agent/focus-history`.
//!
//! The relay is disabled unless `CS_AGENT_RELAY_URL` is configured.

mod drafts_ws;
mod focus_report;
mod outbox;
mod uplink;

use std::io::Read;
use std::sync::{Arc, Mutex};

use csagent_proto::EventBatchRequest;

use crate::audit::AuditTrail;
use crate::config::AgentConfig;
use crate::focus::FocusState;
use crate::overlay::OverlayState;
use crate::store::Store;

/// Agent identity used on relay calls (same headers as the collector).
#[derive(Debug, Clone)]
pub(crate) struct RelayAuth {
    pub collector_id: String,
    pub shop_id: String,
    pub token: String,
}

/// Shared state for the drafts websocket client.
#[derive(Clone)]
pub(crate) struct RelayContext {
    pub base_url: String,
    pub ws_base_url: String,
    pub auth: RelayAuth,
    pub overlay_token: String,
    pub store: Arc<Store>,
    pub focus_state: Arc<FocusState>,
    pub overlay_state: Arc<Mutex<OverlayState>>,
}

/// Handle used by HTTP ingestion to hand accepted batches to the uplink.
#[derive(Clone, Default)]
pub struct RelayHandle {
    uplink: Option<Arc<uplink::Uplink>>,
}

impl RelayHandle {
    /// Queue an accepted batch for T4 delivery (no-op when relay is off).
    pub fn enqueue_events(&self, request: &EventBatchRequest) {
        if let Some(uplink) = &self.uplink {
            uplink.enqueue_events(request);
        }
    }
}

/// Start relay worker threads. Returns a disabled handle when
/// `CS_AGENT_RELAY_URL` is unset, so local-only deployments stay offline.
pub fn spawn(
    config: &AgentConfig,
    store: Arc<Store>,
    focus_state: Arc<FocusState>,
    overlay_state: Arc<Mutex<OverlayState>>,
    audit: Arc<AuditTrail>,
) -> RelayHandle {
    let Some(base_url) = config
        .relay_url
        .clone()
        .map(|value| value.trim_end_matches('/').to_string())
        .filter(|value| !value.is_empty())
    else {
        return RelayHandle::default();
    };

    let outbox_dir = config.relay_outbox_dir.clone().unwrap_or_else(|| {
        config
            .database_path
            .parent()
            .map(|parent| parent.join("relay-outbox"))
            .unwrap_or_else(|| std::path::PathBuf::from("relay-outbox"))
    });
    let outbox = Arc::new(outbox::RelayOutbox::new(outbox_dir, 10_000));
    let auth = RelayAuth {
        collector_id: "csagent-agent".to_string(),
        shop_id: config.shop_id.clone(),
        token: config.collector_token.clone(),
    };

    let uplink = Arc::new(uplink::Uplink::new(base_url.clone(), auth.clone(), outbox));
    {
        let uplink = uplink.clone();
        let _ = std::thread::Builder::new()
            .name("csagent-relay-uplink".to_string())
            .spawn(move || uplink.run());
    }

    let ws_base_url = to_ws_base_url(&base_url);
    let context = RelayContext {
        base_url: base_url.clone(),
        ws_base_url,
        auth: auth.clone(),
        overlay_token: config.overlay_token.clone(),
        store,
        focus_state,
        overlay_state,
    };
    if config.relay_ws_enabled {
        drafts_ws::spawn(context.clone());
    }

    focus_report::spawn(
        context.base_url,
        context.auth.collector_id,
        context.auth.shop_id,
        context.auth.token,
        audit,
        config.focus_report_interval_ms,
    );

    RelayHandle {
        uplink: Some(uplink),
    }
}

/// POST JSON with the shared relay auth headers.
pub(super) fn post_relay_json(
    client: &ureq::Agent,
    base_url: &str,
    auth: &RelayAuth,
    path: &str,
    body: &[u8],
) -> Result<(u16, Vec<u8>), String> {
    let url = format!("{base_url}{path}");
    let mut request = client
        .post(&url)
        .set("Content-Type", "application/json")
        .set(
            "User-Agent",
            &format!("csagent-agent/{}", auth.collector_id),
        )
        .set("X-Collector-Id", &auth.collector_id)
        .set("X-Shop-Id", &auth.shop_id);
    if !auth.token.is_empty() {
        request = request.set("X-Collector-Token", &auth.token);
    }
    match request.send_bytes(body) {
        Ok(response) => {
            let status = response.status();
            let mut bytes = Vec::new();
            if response.into_reader().read_to_end(&mut bytes).is_err() {
                return Ok((status, Vec::new()));
            }
            Ok((status, bytes))
        }
        Err(ureq::Error::Status(status, response)) => {
            let mut bytes = Vec::new();
            if response.into_reader().read_to_end(&mut bytes).is_err() {
                return Ok((status, Vec::new()));
            }
            Ok((status, bytes))
        }
        Err(error) => Err(error.to_string()),
    }
}

/// Convert an `http(s)://` base URL into a `ws(s)://` base URL.
fn to_ws_base_url(base_url: &str) -> String {
    if let Some(rest) = base_url.strip_prefix("https://") {
        format!("wss://{rest}")
    } else if let Some(rest) = base_url.strip_prefix("http://") {
        format!("ws://{rest}")
    } else {
        base_url.to_string()
    }
}

/// Percent-encode a query-string value.
pub(super) fn percent_encode(value: &str) -> String {
    let mut out = String::with_capacity(value.len());
    for byte in value.as_bytes() {
        match byte {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => {
                out.push(*byte as char)
            }
            _ => out.push_str(&format!("%{byte:02X}")),
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ws_base_url_swaps_scheme() {
        assert_eq!(
            to_ws_base_url("http://127.0.0.1:8000"),
            "ws://127.0.0.1:8000"
        );
        assert_eq!(
            to_ws_base_url("https://relay.example.com"),
            "wss://relay.example.com"
        );
    }

    #[test]
    fn percent_encode_escapes_query_values() {
        assert_eq!(percent_encode("abc123"), "abc123");
        assert_eq!(percent_encode("a b&c=d"), "a%20b%26c%3Dd");
    }
}
