//! Canonical protocol types shared by the native collector and agent.
//!
//! The collector never owns session state.  It only submits observed platform
//! facts.  The agent owns canonical sessions, decisions and overlay pushes.

use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use base64::Engine;
use serde::{Deserialize, Serialize};

pub mod message_text;

pub use message_text::{
    is_platform_notice, is_platform_service_conversation, is_platform_service_text,
    normalize_message_text,
};

/// Protocol version supported by these native processes.
pub const PROTOCOL_VERSION: &str = "1.0";

/// Canonical identity used to group platform observations into one session.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct CanonicalIdentity {
    pub platform: String,
    pub shop_id: String,
    /// Operator account id, never the buyer id.
    pub account_id: String,
    pub conversation_id: String,
}

impl CanonicalIdentity {
    /// Build the stable session key used by both native processes.
    ///
    /// The encoding matches the existing Python backend: URL-safe base64
    /// without padding for every identity component.
    pub fn session_key(&self) -> String {
        format!(
            "v1/{}/{}/{}/{}",
            self.platform,
            URL_SAFE_NO_PAD.encode(self.shop_id.as_bytes()),
            URL_SAFE_NO_PAD.encode(self.account_id.as_bytes()),
            URL_SAFE_NO_PAD.encode(self.conversation_id.as_bytes()),
        )
    }
}

/// Actor participating in a platform message.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Actor {
    #[serde(rename = "type")]
    pub actor_type: String,
    pub id: String,
}

/// Normalized message content carried inside a platform event.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct MessageContent {
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub source_message_id: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub message_type: String,
    #[serde(default)]
    pub text: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub attachments: Option<Vec<serde_json::Value>>,
}

/// Whitelisted, bounded customer profile fields derived from platform facts.
///
/// Contact details, addresses and raw platform responses are never copied here.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct CustomerProfile {
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub buyer_nick: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub nickname: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub sns_nick: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub display_name: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub member_level: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub level: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub order_count: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub total_orders: Option<u64>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub tags: Vec<String>,
}

impl CustomerProfile {
    /// Whether no whitelisted profile field is present.
    pub fn is_empty(&self) -> bool {
        self.buyer_nick.is_empty()
            && self.nickname.is_empty()
            && self.sns_nick.is_empty()
            && self.display_name.is_empty()
            && self.member_level.is_empty()
            && self.level.is_empty()
            && self.order_count.is_none()
            && self.total_orders.is_none()
            && self.tags.is_empty()
    }
}

/// One normalized order line item extracted from an order card.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct OrderItem {
    pub product_id: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub title: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub price: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub quantity: Option<u64>,
}

/// Normalized order fact extracted from a platform response.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct OrderFact {
    pub order_id: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub status: String,
    #[serde(default)]
    pub product_ids: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub amount: Option<f64>,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub pay_time: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub created_at: String,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub items: Vec<OrderItem>,
}

/// One normalized logistics tracking node.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct LogisticsNode {
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub time: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub description: String,
}

/// Normalized logistics fact extracted from a platform response.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct LogisticsFact {
    pub order_id: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub company: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub status: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub mail_no: String,
    #[serde(default)]
    pub nodes: Vec<LogisticsNode>,
}

/// Payload for the subset of platform events handled by the native agent.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct PlatformEventPayload {
    pub platform: String,
    pub shop_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub account_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub buyer_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub customer_profile: Option<CustomerProfile>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub conversation_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub actor: Option<Actor>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub message: Option<MessageContent>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub order: Option<OrderFact>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub logistics: Option<LogisticsFact>,
    /// Preserve collector-specific evidence without making it canonical.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source: Option<serde_json::Value>,
}

/// Canonical platform event accepted by `POST /v1/platform/events/batch`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct PlatformEvent {
    #[serde(rename = "schema_version")]
    pub schema_version: String,
    pub event_id: String,
    pub message_type: String,
    pub producer: String,
    pub producer_instance: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub trace_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub causation_id: Option<String>,
    pub occurred_at: String,
    pub sent_at: String,
    pub sequence: u64,
    pub idempotency_key: String,
    pub payload: PlatformEventPayload,
}

/// Batch request submitted by the collector.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct EventBatchRequest {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub batch_id: Option<String>,
    pub events: Vec<PlatformEvent>,
}

/// Per-event acknowledgement returned by the agent.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct RejectedEvent {
    pub event_id: String,
    pub code: String,
    pub message: String,
}

/// Batch acknowledgement returned by the agent.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct EventBatchResponse {
    pub batch_id: String,
    pub accepted: Vec<String>,
    pub duplicates: Vec<String>,
    pub rejected: Vec<RejectedEvent>,
    pub server_time: String,
}

/// Match-only focus request from the interaction layer.
///
/// A focus observation must never create backend session state.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct FocusResolveRequest {
    pub platform: String,
    pub shop_id: String,
    #[serde(default)]
    pub conversation_id: Option<String>,
    #[serde(default)]
    pub account_id: Option<String>,
    #[serde(default)]
    pub buyer_id: Option<String>,
    #[serde(default)]
    pub hint_text: Option<String>,
    #[serde(default)]
    pub recent_texts: Vec<String>,
}

/// Candidate returned by focus resolution.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct FocusCandidate {
    pub session_id: String,
    pub session_key: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub account_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub conversation_id: Option<String>,
    #[serde(default = "default_state")]
    pub state: String,
    pub latest_push_sequence: u64,
    pub confidence: f32,
    pub match_reason: Vec<String>,
}

fn default_state() -> String {
    "active".to_string()
}

/// Match-only focus response.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct FocusResolveResponse {
    pub matched: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub session_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub session_key: Option<String>,
    #[serde(default)]
    pub latest_push_sequence: u64,
    #[serde(default)]
    pub confidence: f32,
    #[serde(default)]
    pub match_reason: Vec<String>,
    #[serde(default)]
    pub candidates: Vec<FocusCandidate>,
}

/// Decision payload shown by the overlay.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Decision {
    /// `present`, `ask`, or `escalate`.
    pub decision: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reply_draft: Option<String>,
    #[serde(default)]
    pub recommended_action: String,
    #[serde(default)]
    pub context_revision: u64,
}

/// Overlay push generated by the agent.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct OverlayPush {
    /// Wire name is `type`, matching `schemas/v1/overlay_push.schema.json`.
    #[serde(rename = "type")]
    pub push_type: String,
    pub push_id: String,
    pub session_id: String,
    pub session_key: String,
    pub decision_id: Option<String>,
    pub sequence: u64,
    pub expires_at: String,
    pub replace_key: String,
    pub decision: Decision,
}

/// Protocol validation and conversion errors.
#[derive(Debug, thiserror::Error)]
pub enum ProtoError {
    #[error("required field is empty: {0}")]
    EmptyField(&'static str),
    #[error("unsupported schema version: {0}")]
    UnsupportedSchemaVersion(String),
    #[error("unsupported message type: {0}")]
    UnsupportedMessageType(String),
}

impl PlatformEvent {
    /// Validate the fields required by the canonical ingestion path.
    pub fn validate(&self) -> Result<(), ProtoError> {
        if self.schema_version != PROTOCOL_VERSION {
            return Err(ProtoError::UnsupportedSchemaVersion(
                self.schema_version.clone(),
            ));
        }
        if self.event_id.trim().is_empty() {
            return Err(ProtoError::EmptyField("event_id"));
        }
        if self.producer.trim().is_empty() {
            return Err(ProtoError::EmptyField("producer"));
        }
        if self.producer_instance.trim().is_empty() {
            return Err(ProtoError::EmptyField("producer_instance"));
        }
        if self.idempotency_key.trim().is_empty() {
            return Err(ProtoError::EmptyField("idempotency_key"));
        }
        const SUPPORTED: [&str; 5] = [
            "platform.message.created",
            "platform.customer.updated",
            "platform.order.updated",
            "platform.logistics.updated",
            "platform.attachment.created",
        ];
        if !SUPPORTED.contains(&self.message_type.as_str()) {
            return Err(ProtoError::UnsupportedMessageType(
                self.message_type.clone(),
            ));
        }
        if self.payload.platform.trim().is_empty() {
            return Err(ProtoError::EmptyField("payload.platform"));
        }
        if self.payload.shop_id.trim().is_empty() {
            return Err(ProtoError::EmptyField("payload.shop_id"));
        }
        match self.message_type.as_str() {
            "platform.order.updated"
                if self
                    .payload
                    .order
                    .as_ref()
                    .is_none_or(|order| order.order_id.trim().is_empty()) =>
            {
                return Err(ProtoError::EmptyField("payload.order.order_id"));
            }
            "platform.logistics.updated"
                if self
                    .payload
                    .logistics
                    .as_ref()
                    .is_none_or(|logistics| logistics.order_id.trim().is_empty()) =>
            {
                return Err(ProtoError::EmptyField("payload.logistics.order_id"));
            }
            _ => {}
        }
        Ok(())
    }

    /// Return the canonical identity if this event carries enough facts.
    pub fn canonical_identity(&self) -> Option<CanonicalIdentity> {
        let account_id = self.payload.account_id.as_deref()?.trim();
        let conversation_id = self.payload.conversation_id.as_deref()?.trim();
        if account_id.is_empty() || conversation_id.is_empty() {
            return None;
        }
        Some(CanonicalIdentity {
            platform: self.payload.platform.clone(),
            shop_id: self.payload.shop_id.clone(),
            account_id: account_id.to_string(),
            conversation_id: conversation_id.to_string(),
        })
    }

    /// Whether this is an operator reply; operator replies do not trigger drafts.
    pub fn is_operator_message(&self) -> bool {
        self.payload
            .actor
            .as_ref()
            .map(|actor| {
                matches!(
                    actor.actor_type.to_ascii_lowercase().as_str(),
                    "agent" | "operator" | "customer_service"
                )
            })
            .unwrap_or(false)
    }
}

/// Generate a compact unique identifier suitable for local rows.
pub fn new_id(prefix: &str) -> String {
    format!("{prefix}_{}", uuid::Uuid::new_v4().simple())
}

/// Current UTC time formatted as RFC 3339 with second precision.
pub fn now_rfc3339() -> String {
    unix_to_rfc3339(
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|value| value.as_secs())
            .unwrap_or(0),
    )
}

/// Current UTC time plus `seconds`, formatted as RFC 3339 with second precision.
pub fn now_plus_seconds(seconds: u64) -> String {
    unix_to_rfc3339(
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|value| value.as_secs() + seconds)
            .unwrap_or(seconds),
    )
}

/// Convert Unix seconds to a compact RFC 3339 UTC timestamp.
pub fn unix_to_rfc3339(seconds: u64) -> String {
    let days = (seconds / 86_400) as i64;
    let rem = seconds % 86_400;
    let (year, month, day) = civil_from_days(days);
    let hour = rem / 3_600;
    let minute = (rem % 3_600) / 60;
    let second = rem % 60;
    format!("{year:04}-{month:02}-{day:02}T{hour:02}:{minute:02}:{second:02}Z")
}

/// Convert Unix milliseconds to a compact RFC 3339 UTC timestamp.
pub fn unix_millis_to_rfc3339(milliseconds: u64) -> String {
    let seconds = milliseconds / 1_000;
    let millis = milliseconds % 1_000;
    let days = (seconds / 86_400) as i64;
    let rem = seconds % 86_400;
    let (year, month, day) = civil_from_days(days);
    format!(
        "{year:04}-{month:02}-{day:02}T{hour:02}:{minute:02}:{second:02}.{millis:03}Z",
        hour = rem / 3_600,
        minute = (rem % 3_600) / 60,
        second = rem % 60,
    )
}

fn civil_from_days(days: i64) -> (i64, u32, u32) {
    let z = days + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1_460 + doe / 36_524 - doe / 146_096) / 365;
    let year = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let day = (doy - (153 * mp + 2) / 5 + 1) as u32;
    let month = if mp < 10 { mp + 3 } else { mp - 9 } as u32;
    let year = if month <= 2 { year + 1 } else { year };
    (year, month, day)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn event() -> PlatformEvent {
        PlatformEvent {
            schema_version: PROTOCOL_VERSION.to_string(),
            event_id: "evt_1".to_string(),
            message_type: "platform.message.created".to_string(),
            producer: "qianniu-collector".to_string(),
            producer_instance: "vm-1".to_string(),
            trace_id: None,
            causation_id: None,
            occurred_at: "2026-11-15T09:00:00Z".to_string(),
            sent_at: "2026-11-15T09:00:00Z".to_string(),
            sequence: 1,
            idempotency_key: "qn-1".to_string(),
            payload: PlatformEventPayload {
                platform: "taobao".to_string(),
                shop_id: "shop-1".to_string(),
                account_id: Some("op-1".to_string()),
                buyer_id: Some("buyer-1".to_string()),
                customer_profile: None,
                conversation_id: Some("conv-1".to_string()),
                actor: Some(Actor {
                    actor_type: "customer".to_string(),
                    id: "buyer-1".to_string(),
                }),
                message: Some(MessageContent {
                    source_message_id: "mid-1".to_string(),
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

    #[test]
    fn session_key_uses_url_safe_unpadded_identity() {
        let identity = CanonicalIdentity {
            platform: "taobao".to_string(),
            shop_id: "2223047093745".to_string(),
            account_id: "tb940472610424".to_string(),
            conversation_id: "2223047093745.1-2218407736478.1#11001@cntaobao".to_string(),
        };

        assert_eq!(
            identity.session_key(),
            "v1/taobao/MjIyMzA0NzA5Mzc0NQ/dGI5NDA0NzI2MTA0MjQ/MjIyMzA0NzA5Mzc0NS4xLTIyMTg0MDc3MzY0NzguMSMxMTAwMUBjbnRhb2Jhbw"
        );
    }

    #[test]
    fn valid_event_has_identity_and_is_not_operator_message() {
        let event = event();

        assert!(event.validate().is_ok());
        assert!(event.canonical_identity().is_some());
        assert!(!event.is_operator_message());
    }

    #[test]
    fn operator_reply_is_detected() {
        let mut event = event();
        event.payload.actor = Some(Actor {
            actor_type: "agent".to_string(),
            id: "op-1".to_string(),
        });

        assert!(event.is_operator_message());
    }

    #[test]
    fn invalid_schema_version_is_rejected() {
        let mut event = event();
        event.schema_version = "2.0".to_string();

        assert!(matches!(
            event.validate(),
            Err(ProtoError::UnsupportedSchemaVersion(_))
        ));
    }

    #[test]
    fn unix_millis_convert_to_rfc3339() {
        assert_eq!(unix_millis_to_rfc3339(0), "1970-01-01T00:00:00.000Z");
        assert_eq!(
            unix_millis_to_rfc3339(1_794_704_327_469),
            "2026-11-15T00:58:47.469Z"
        );
    }

    #[test]
    fn unix_seconds_convert_to_rfc3339() {
        assert_eq!(unix_to_rfc3339(0), "1970-01-01T00:00:00Z");
        assert_eq!(unix_to_rfc3339(1_700_000_000), "2023-11-14T22:13:20Z");
    }
}
