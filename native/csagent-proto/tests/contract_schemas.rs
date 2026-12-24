//! Three-way contract alignment: Rust serde types ↔ `schemas/v1` ↔ fixture.
//!
//! The JSON Schemas and the Qianniu fixture live at the repository root and
//! are shared with the Python test-suite (`tests/test_contract_schemas.py`).
//! These tests pin the native serialization to the published contract so a
//! schema or struct edit that breaks either side fails here first.

use serde_json::Value;

use csagent_proto::{
    Decision, EventBatchResponse, OverlayPush, PlatformEvent, ProtoError, RejectedEvent,
    PROTOCOL_VERSION,
};

const PLATFORM_EVENT_SCHEMA: &str = include_str!("../../../schemas/v1/platform_event.schema.json");
const EVENT_BATCH_RESPONSE_SCHEMA: &str =
    include_str!("../../../schemas/v1/event_batch_response.schema.json");
const OVERLAY_PUSH_SCHEMA: &str = include_str!("../../../schemas/v1/overlay_push.schema.json");
const SESSION_RESOLVE_SCHEMA: &str =
    include_str!("../../../schemas/v1/session_resolve.schema.json");
const QIANNIU_FIXTURE: &str = include_str!("../../../tests/fixtures/qianniu_events.jsonl");

/// Message types accepted by the v1 protocol (schema enum and server set).
const PROTOCOL_MESSAGE_TYPES: [&str; 5] = [
    "platform.message.created",
    "platform.customer.updated",
    "platform.order.updated",
    "platform.logistics.updated",
    "platform.attachment.created",
];

fn schema(name: &str) -> Value {
    serde_json::from_str(name).expect("schema parses as JSON")
}

fn required_fields(name: &str) -> Vec<String> {
    schema(name)
        .get("required")
        .and_then(Value::as_array)
        .expect("schema declares required fields")
        .iter()
        .map(|field| {
            field
                .as_str()
                .expect("required entry is a string")
                .to_string()
        })
        .collect()
}

fn fixture_events() -> Vec<PlatformEvent> {
    QIANNIU_FIXTURE
        .lines()
        .filter(|line| !line.trim().is_empty())
        .map(|line| {
            serde_json::from_str(line).expect("fixture line deserializes into PlatformEvent")
        })
        .collect()
}

#[test]
fn fixture_events_deserialize_and_validate() {
    let events = fixture_events();
    assert!(
        events.len() >= 3,
        "fixture should contain several events, got {}",
        events.len()
    );
    for event in &events {
        assert_eq!(event.schema_version, PROTOCOL_VERSION);
        if event.message_type == "platform.message.created"
            || event.message_type == "platform.order.updated"
            || event.message_type == "platform.logistics.updated"
        {
            event
                .validate()
                .expect("supported fixture event is protocol-valid");
            assert!(
                event.canonical_identity().is_some(),
                "fixture event {} carries full identity",
                event.event_id
            );
        } else {
            assert!(matches!(
                event.validate(),
                Err(ProtoError::UnsupportedMessageType(_))
            ));
        }
    }
}

#[test]
fn platform_event_serialization_covers_schema_required_fields() {
    let event = &fixture_events()[0];
    let value = serde_json::to_value(event).expect("PlatformEvent serializes");
    for field in required_fields(PLATFORM_EVENT_SCHEMA) {
        assert!(
            value.get(&field).is_some(),
            "serialized PlatformEvent misses schema-required field `{field}`"
        );
    }
    let payload_required = schema(PLATFORM_EVENT_SCHEMA)
        .pointer("/properties/payload/required")
        .and_then(Value::as_array)
        .expect("payload schema declares required fields")
        .iter()
        .map(|field| field.as_str().unwrap().to_string())
        .collect::<Vec<_>>();
    for field in payload_required {
        assert!(
            value
                .pointer("/payload")
                .and_then(|payload| payload.get(&field))
                .is_some(),
            "serialized payload misses schema-required field `{field}`"
        );
    }
}

#[test]
fn platform_event_schema_message_type_enum_matches_protocol() {
    let schema = schema(PLATFORM_EVENT_SCHEMA);
    let allowed = schema
        .pointer("/properties/message_type/enum")
        .and_then(Value::as_array)
        .expect("schema enumerates message_type values")
        .iter()
        .map(|value| value.as_str().expect("enum entry is a string").to_string())
        .collect::<Vec<_>>();
    assert_eq!(allowed, PROTOCOL_MESSAGE_TYPES);
}

#[test]
fn order_and_logistics_facts_round_trip_without_raw_payloads() {
    let events = fixture_events();
    let order = events
        .iter()
        .find(|event| event.message_type == "platform.order.updated")
        .expect("order fixture");
    let logistics = events
        .iter()
        .find(|event| event.message_type == "platform.logistics.updated")
        .expect("logistics fixture");
    assert_eq!(order.payload.order.as_ref().unwrap().order_id, "order-1001");
    assert_eq!(
        logistics.payload.logistics.as_ref().unwrap().order_id,
        "order-1002"
    );
    let serialized = serde_json::to_value(order).expect("order serializes");
    assert!(serialized.pointer("/payload/order/order_id").is_some());
}

#[test]
fn event_batch_response_serialization_covers_schema_required_fields() {
    let response = EventBatchResponse {
        batch_id: "batch_1".to_string(),
        accepted: vec!["evt_1".to_string()],
        duplicates: vec![],
        rejected: vec![RejectedEvent {
            event_id: "evt_2".to_string(),
            code: "SCHEMA_INVALID".to_string(),
            message: "event_id is required".to_string(),
        }],
        server_time: csagent_proto::now_rfc3339(),
    };
    let value = serde_json::to_value(&response).expect("EventBatchResponse serializes");
    for field in required_fields(EVENT_BATCH_RESPONSE_SCHEMA) {
        assert!(
            value.get(&field).is_some(),
            "serialized EventBatchResponse misses schema-required field `{field}`"
        );
    }
}

#[test]
fn overlay_push_serializes_with_schema_field_names() {
    let push = OverlayPush {
        push_type: "decision".to_string(),
        push_id: "push_1".to_string(),
        session_id: "sess_1".to_string(),
        session_key: "v1/taobao/c2hvcA/YWdlbnQ/Y29udg".to_string(),
        decision_id: Some("decision_1".to_string()),
        sequence: 1,
        expires_at: csagent_proto::now_plus_seconds(30),
        replace_key: "sess_1:1".to_string(),
        decision: Decision {
            decision: "present".to_string(),
            reply_draft: Some("您好，正在处理。".to_string()),
            recommended_action: "reply_with_review".to_string(),
            context_revision: 1,
        },
    };
    let value = serde_json::to_value(&push).expect("OverlayPush serializes");
    for field in required_fields(OVERLAY_PUSH_SCHEMA) {
        assert!(
            value.get(&field).is_some(),
            "serialized OverlayPush misses schema-required field `{field}`"
        );
    }
    // The wire name for the discriminant is `type`, never `push_type`.
    assert_eq!(value.get("type").and_then(Value::as_str), Some("decision"));
    assert!(
        value.get("push_type").is_none(),
        "internal field name must not leak to the wire"
    );
}

#[test]
fn session_resolve_schema_matches_native_response_shape() {
    let schema = schema(SESSION_RESOLVE_SCHEMA);
    let required = schema
        .get("required")
        .and_then(Value::as_array)
        .expect("session_resolve schema declares required fields")
        .iter()
        .map(|field| field.as_str().unwrap())
        .collect::<Vec<_>>();
    // Both native implementations (Rust FocusResolveResponse and the Python
    // SessionFocusResolveResponse model) emit exactly these top-level fields.
    assert_eq!(
        required,
        vec!["matched", "confidence", "match_reason", "candidates"]
    );
    let properties = schema
        .get("properties")
        .and_then(Value::as_object)
        .expect("session_resolve schema declares properties");
    for field in ["session_id", "session_key", "latest_push_sequence"] {
        assert!(
            properties.contains_key(field),
            "session_resolve schema should document optional field `{field}`"
        );
    }
}
