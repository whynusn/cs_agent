//! Full-stack API tests: ingestion, sessions, negotiation, overlay HTTP/WS,
//! knowledge workflow, SSE, auth and persistence.

use std::net::TcpListener;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::thread::{self, JoinHandle};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use csagent_server::api::{serve_listener, AppState};
use csagent_server::infra::{AuthConfig, CollectorTokenBinding, SqliteStore};
use csagent_server::knowledge::KnowledgePack;
use csagent_server::workflow::ports::DecisionPublisher;
use csagent_server::workflow::DecisionWorkflow;
use serde_json::{json, Value};
use tungstenite::client::IntoClientRequest;
use tungstenite::stream::MaybeTlsStream;
use tungstenite::{Message, WebSocket};

const EXCEL_PACK: &str = include_str!("fixtures/excel_knowledge_pack.json");

type WsClient = WebSocket<MaybeTlsStream<std::net::TcpStream>>;

fn pack() -> Arc<KnowledgePack> {
    Arc::new(KnowledgePack::from_json_str(EXCEL_PACK).expect("excel pack parses"))
}

fn temp_dir(name: &str) -> PathBuf {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_nanos();
    let path = std::env::temp_dir().join(format!(
        "csagent-server-full-{name}-{}-{nanos}",
        std::process::id()
    ));
    let _ = std::fs::remove_dir_all(&path);
    std::fs::create_dir_all(&path).expect("temp dir");
    path
}

struct TestServer {
    addr: String,
    shutdown: Arc<AtomicBool>,
    handle: Option<JoinHandle<()>>,
    state: Arc<AppState>,
    dir: PathBuf,
    cleanup: bool,
}

impl TestServer {
    fn start(name: &str, auth: AuthConfig) -> Self {
        let dir = temp_dir(name);
        Self::start_at(dir, auth, 30)
    }

    fn start_at(dir: PathBuf, auth: AuthConfig, push_ttl_secs: u64) -> Self {
        let db_path = dir.join("cs_agent.sqlite3");
        let store = SqliteStore::open(&db_path).expect("open store");
        let workflow = Arc::new(DecisionWorkflow::new(
            pack(),
            Arc::new(store.clone()) as Arc<dyn DecisionPublisher>,
            None,
        ));
        let state = Arc::new(
            AppState::with_options(workflow, store, pack(), false, auth, push_ttl_secs)
                .expect("app state"),
        );
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind");
        let addr = listener.local_addr().expect("local addr").to_string();
        let shutdown = Arc::new(AtomicBool::new(false));
        let state_for_server = Arc::clone(&state);
        let shutdown_for_server = Arc::clone(&shutdown);
        let handle = thread::spawn(move || {
            let _ = serve_listener(listener, state_for_server, 4, shutdown_for_server);
        });
        Self {
            addr,
            shutdown,
            handle: Some(handle),
            state,
            dir,
            cleanup: true,
        }
    }

    fn preserve_dir(&mut self) {
        self.cleanup = false;
    }

    fn url(&self, path: &str) -> String {
        format!("http://{}{}", self.addr, path)
    }

    fn ws_url(&self, path: &str) -> String {
        format!("ws://{}{}", self.addr, path)
    }
}

impl Drop for TestServer {
    fn drop(&mut self) {
        self.shutdown.store(true, Ordering::Release);
        if let Some(handle) = self.handle.take() {
            let _ = handle.join();
        }
        let _ = &self.state;
        if self.cleanup {
            let _ = std::fs::remove_dir_all(&self.dir);
        }
    }
}

fn http_request(
    server: &TestServer,
    method: &str,
    path: &str,
    body: Option<&Value>,
    headers: &[(&str, &str)],
) -> (u16, Value) {
    let agent = ureq::AgentBuilder::new()
        .timeout(Duration::from_secs(10))
        .build();
    let mut request = agent.request(method, &server.url(path));
    for (name, value) in headers {
        request = request.set(name, value);
    }
    let response = match body {
        Some(body) => request.send_json(body.clone()),
        None => request.call(),
    };
    let response = match response {
        Ok(response) => response,
        Err(ureq::Error::Status(_, response)) => response,
        Err(error) => panic!("http {method} {path} failed: {error}"),
    };
    let status = response.status();
    let text = response.into_string().unwrap_or_default();
    let value = serde_json::from_str(&text).unwrap_or_else(|_| json!({"_raw": text}));
    (status, value)
}

fn http_login(server: &TestServer, username: &str, password: &str) -> (u16, Value, String) {
    let agent = ureq::AgentBuilder::new()
        .timeout(Duration::from_secs(10))
        .build();
    let response = match agent
        .post(&server.url("/v1/auth/login"))
        .send_json(json!({"username": username, "password": password}))
    {
        Ok(response) => response,
        Err(ureq::Error::Status(_, response)) => response,
        Err(error) => panic!("login failed: {error}"),
    };
    let status = response.status();
    let cookie = response.header("set-cookie").unwrap_or("").to_string();
    let text = response.into_string().unwrap_or_default();
    let value = serde_json::from_str(&text).unwrap_or_else(|_| json!({"_raw": text}));
    (status, value, cookie)
}

fn http_text(
    server: &TestServer,
    method: &str,
    path: &str,
    body: Option<&Value>,
    headers: &[(&str, &str)],
) -> (u16, String, String) {
    let agent = ureq::AgentBuilder::new()
        .timeout(Duration::from_secs(10))
        .build();
    let mut request = agent.request(method, &server.url(path));
    for (name, value) in headers {
        request = request.set(name, value);
    }
    let response = match body {
        Some(body) => request.send_json(body.clone()),
        None => request.call(),
    };
    let response = match response {
        Ok(response) => response,
        Err(ureq::Error::Status(_, response)) => response,
        Err(error) => panic!("http {method} {path} failed: {error}"),
    };
    let status = response.status();
    let content_type = response.header("content-type").unwrap_or("").to_string();
    let text = response.into_string().unwrap_or_default();
    (status, content_type, text)
}

fn connect_ws(server: &TestServer, path: &str, token: Option<&str>) -> WsClient {
    let mut request = server
        .ws_url(path)
        .as_str()
        .into_client_request()
        .expect("ws request");
    if let Some(token) = token {
        request.headers_mut().insert(
            "x-overlay-token",
            tungstenite::http::HeaderValue::from_str(token).expect("header"),
        );
    }
    let (mut websocket, _) = tungstenite::connect(request).expect("ws connect");
    if let MaybeTlsStream::Plain(tcp) = websocket.get_mut() {
        tcp.set_read_timeout(Some(Duration::from_secs(5)))
            .expect("read timeout");
    }
    websocket
}

fn ws_send(websocket: &mut WsClient, value: Value) {
    websocket
        .send(Message::Text(value.to_string()))
        .expect("ws send");
    websocket.flush().expect("ws flush");
}

fn ws_read(websocket: &mut WsClient) -> Value {
    loop {
        match websocket.read() {
            Ok(Message::Text(text)) => {
                return serde_json::from_str(&text).expect("ws json");
            }
            Ok(Message::Ping(data)) => {
                websocket.send(Message::Pong(data)).expect("ws pong");
            }
            Ok(Message::Close(_)) => panic!("websocket closed by server"),
            Ok(_) => {}
            Err(error) => panic!("websocket read failed: {error}"),
        }
    }
}

fn ws_read_type(websocket: &mut WsClient, expected: &str) -> Value {
    for _ in 0..50 {
        let value = ws_read(websocket);
        if value.get("type").and_then(Value::as_str) == Some(expected) {
            return value;
        }
    }
    panic!("did not receive websocket frame type {expected}");
}

fn message_event(
    event_id: &str,
    idempotency_key: &str,
    conversation_id: &str,
    text: &str,
    actor_type: &str,
) -> Value {
    json!({
        "schema_version": "1.0",
        "event_id": event_id,
        "message_type": "platform.message.created",
        "producer": "csagent-native-collector",
        "producer_instance": "collector-test",
        "occurred_at": "2026-12-30T01:00:00Z",
        "sent_at": "2026-12-30T01:00:00Z",
        "sequence": 1,
        "idempotency_key": idempotency_key,
        "payload": {
            "platform": "taobao",
            "shop_id": "shop-1",
            "account_id": "op-1",
            "buyer_id": "buyer-1",
            "conversation_id": conversation_id,
            "actor": {"type": actor_type, "id": if actor_type == "customer" { "buyer-1" } else { "op-1" }},
            "message": {
                "source_message_id": event_id,
                "message_type": "text",
                "text": text
            }
        }
    })
}

fn fact_event(event_id: &str, message_type: &str, conversation_id: &str, extra: Value) -> Value {
    let mut payload = json!({
        "platform": "taobao",
        "shop_id": "shop-1",
        "account_id": "op-1",
        "buyer_id": "buyer-1",
        "conversation_id": conversation_id
    });
    if let (Some(payload_object), Some(extra_object)) = (payload.as_object_mut(), extra.as_object())
    {
        for (key, value) in extra_object {
            payload_object.insert(key.clone(), value.clone());
        }
    }
    json!({
        "schema_version": "1.0",
        "event_id": event_id,
        "message_type": message_type,
        "producer": "csagent-native-collector",
        "producer_instance": "collector-test",
        "occurred_at": "2026-12-30T01:01:00Z",
        "sent_at": "2026-12-30T01:01:00Z",
        "sequence": 2,
        "idempotency_key": event_id,
        "payload": payload
    })
}

fn post_batch(server: &TestServer, events: Vec<Value>) -> (u16, Value) {
    http_request(
        server,
        "POST",
        "/v1/platform/events/batch",
        Some(&json!({"batch_id": "batch-test", "events": events})),
        &[],
    )
}

fn connect_and_prime(server: &TestServer) -> WsClient {
    let mut ws = connect_ws(server, "/v1/overlay/ws?last_cursor=0", None);
    ws_send(&mut ws, json!({"type": "cache_state", "sessions": []}));
    let sync = ws_read_type(&mut ws, "sync_complete");
    assert_eq!(sync["max_cursor"], json!(0));
    ws
}

#[test]
fn ingestion_batch_dedup_facts_sessions_auto_push_and_overlay_actions() {
    let server = TestServer::start("ingestion", AuthConfig::default());
    let mut ws = connect_and_prime(&server);

    let event = message_event(
        "evt-1",
        "idem-1",
        "conv-1",
        "收到床有小划痕 掉漆了",
        "customer",
    );
    let (status, response) = post_batch(&server, vec![event.clone()]);
    assert_eq!(status, 200, "{response}");
    assert_eq!(response["accepted"], json!(["evt-1"]));
    assert_eq!(response["duplicates"], json!([]));
    assert_eq!(response["rejected"], json!([]));
    assert_eq!(response["batch_id"], json!("batch-test"));

    let push = ws_read_type(&mut ws, "decision");
    let native_push: csagent_proto::OverlayPush =
        serde_json::from_value(push.clone()).expect("push matches native protocol envelope");
    assert_eq!(native_push.push_type, "decision");
    assert_eq!(native_push.sequence, 1);
    assert_eq!(native_push.decision.context_revision, 1);
    assert!(native_push.decision.reply_draft.is_some());
    assert_eq!(push["type"], json!("decision"));
    assert_eq!(
        push["session_key"],
        json!("v1/taobao/c2hvcC0x/b3AtMQ/Y29udi0x")
    );
    assert_eq!(push["decision"]["decision"], json!("present"));
    assert_eq!(push["decision"]["context_revision"], json!(1));
    assert_eq!(push["sequence"], json!(1));
    assert_eq!(push["cursor"], json!(1));
    assert!(push["decision"]["reply_draft"]
        .as_str()
        .expect("draft")
        .starts_with("亲亲"));
    assert_eq!(
        push["decision"]["operator_signals"][0]["requires_ack"],
        json!(true)
    );
    let push_id = push["push_id"].as_str().expect("push id").to_string();
    let session_key = push["session_key"]
        .as_str()
        .expect("session key")
        .to_string();
    let session_id = push["session_id"].as_str().expect("session id").to_string();

    ws_send(&mut ws, json!({"type": "ack", "push_id": push_id}));
    let ack = ws_read_type(&mut ws, "ack");
    assert_eq!(ack["push_id"], json!(push_id));

    let (_, duplicate_response) = post_batch(&server, vec![event]);
    assert_eq!(duplicate_response["accepted"], json!([]));
    assert_eq!(duplicate_response["duplicates"], json!(["evt-1"]));

    let (_, rejected_response) = post_batch(
        &server,
        vec![
            json!({"schema_version": "2.0", "event_id": "bad-1"}),
            json!({
                "schema_version": "1.0",
                "event_id": "bad-2",
                "message_type": "platform.message.created",
                "producer": "p",
                "producer_instance": "i",
                "occurred_at": "2026-12-30T01:00:00Z",
                "sent_at": "2026-12-30T01:00:00Z",
                "sequence": 3,
                "idempotency_key": "idem-bad-2",
                "payload": {"platform": "taobao", "shop_id": "shop-1"}
            }),
        ],
    );
    let rejected_items = rejected_response["rejected"].as_array().unwrap();
    assert_eq!(rejected_items.len(), 2);
    assert!(rejected_items.iter().any(
        |item| item["event_id"] == json!("bad-1") && item["code"] == json!("VALIDATION_ERROR")
    ));
    assert!(rejected_items.iter().any(
        |item| item["event_id"] == json!("bad-2") && item["code"] == json!("MISSING_IDENTITY")
    ));

    let order_event = fact_event(
        "evt-order-1",
        "platform.order.updated",
        "conv-1",
        json!({
            "order": {
                "order_id": "order-1",
                "status": "paid",
                "product_ids": ["product-1"],
                "amount": 399.0,
                "items": [{"product_id": "product-1", "title": "实木床", "price": 399.0, "quantity": 1}]
            }
        }),
    );
    let logistics_event = fact_event(
        "evt-logistics-1",
        "platform.logistics.updated",
        "conv-1",
        json!({
            "logistics": {
                "order_id": "order-1",
                "company": "test-express",
                "status": "in_transit",
                "mail_no": "SF123",
                "nodes": [{"time": "2026-12-30T01:00:00Z", "description": "已揽收"}]
            }
        }),
    );
    let (status, fact_response) = post_batch(&server, vec![order_event, logistics_event]);
    assert_eq!(status, 200, "{fact_response}");
    assert_eq!(fact_response["accepted"].as_array().unwrap().len(), 2);

    let fact_push = ws_read_type(&mut ws, "decision");
    assert_eq!(fact_push["sequence"], json!(2));
    assert_eq!(fact_push["decision"]["context_revision"], json!(3));
    assert_eq!(fact_push["session_id"], json!(session_id));

    let (status, session) = http_request(
        &server,
        "GET",
        &format!("/v1/sessions/{session_id}"),
        None,
        &[],
    );
    assert_eq!(status, 200, "{session}");
    assert_eq!(session["session_key"], json!(session_key));
    assert_eq!(session["revision"], json!(3));
    assert_eq!(session["product_ids"], json!(["product-1"]));
    let facts = session["facts"].as_array().expect("facts");
    assert_eq!(facts.len(), 2);
    assert!(facts
        .iter()
        .any(|fact| fact["kind"] == json!("order") && fact["order_id"] == json!("order-1")));
    assert!(facts
        .iter()
        .any(|fact| fact["kind"] == json!("logistics") && fact["mail_no"] == json!("SF123")));

    let (status, messages) = http_request(
        &server,
        "GET",
        &format!("/v1/sessions/{session_id}/messages?limit=10"),
        None,
        &[],
    );
    assert_eq!(status, 200, "{messages}");
    assert_eq!(messages["total"], json!(1));
    assert_eq!(messages["items"][0]["text"], json!("收到床有小划痕 掉漆了"));
    assert_eq!(messages["items"][0]["actor_type"], json!("customer"));

    let (status, sessions) = http_request(&server, "GET", "/v1/sessions", None, &[]);
    assert_eq!(status, 200);
    assert_eq!(sessions["total"], json!(1));

    let (status, resolve) = http_request(
        &server,
        "POST",
        "/v1/sessions/resolve",
        Some(&json!({
            "platform": "taobao",
            "shop_id": "shop-1",
            "account_id": "op-1",
            "conversation_id": "conv-1"
        })),
        &[],
    );
    assert_eq!(status, 200, "{resolve}");
    assert_eq!(resolve["matched"], json!(true));
    assert_eq!(resolve["session_id"], json!(session_id));

    let (status, focus_resolve) = http_request(
        &server,
        "POST",
        "/v1/sessions/focus/resolve",
        Some(&json!({
            "platform": "taobao",
            "shop_id": "shop-1",
            "conversation_id": "conv-1",
            "hint_text": "小划痕"
        })),
        &[],
    );
    assert_eq!(status, 200, "{focus_resolve}");
    assert_eq!(focus_resolve["matched"], json!(true));
    assert_eq!(focus_resolve["session_key"], json!(session_key));
    assert!(focus_resolve["match_reason"]
        .as_array()
        .unwrap()
        .contains(&json!("message_text")));

    let (status, focus_upload) = http_request(
        &server,
        "POST",
        "/v1/agent/focus-history",
        Some(&json!({
            "batch_id": "fh-1",
            "entries": [
                {"occurred_at": "2026-12-30T01:02:00Z", "session_key": session_key, "state": "focus_gained", "agent_id": "agent-1"}
            ]
        })),
        &[],
    );
    assert_eq!(status, 200, "{focus_upload}");
    assert_eq!(focus_upload["accepted"], json!(1));
    assert_eq!(focus_upload["focus_session_key"], json!(session_key));
    let focus_frame = ws_read_type(&mut ws, "focus");
    assert_eq!(focus_frame["session_key"], json!(session_key));
    let (_, focus_state) = http_request(&server, "GET", "/v1/overlay/focus", None, &[]);
    assert_eq!(focus_state["focused_session_key"], json!(session_key));

    let (status, history) = http_request(
        &server,
        "GET",
        "/v1/agent/focus-history?limit=10",
        None,
        &[],
    );
    assert_eq!(status, 200);
    assert_eq!(history["total"], json!(1));

    let (status, heartbeat) = http_request(
        &server,
        "POST",
        "/v1/platform/collectors/heartbeat",
        Some(&json!({"collector_id": "collector-1", "shop_id": "shop-1", "queue_length": 0})),
        &[("X-Collector-Id", "collector-1"), ("X-Shop-Id", "shop-1")],
    );
    assert_eq!(status, 200, "{heartbeat}");
    assert_eq!(heartbeat["accepted"], json!(true));
    assert_eq!(heartbeat["active_collectors"], json!(1));
    let (status, collectors) = http_request(&server, "GET", "/v1/platform/collectors", None, &[]);
    assert_eq!(status, 200);
    assert_eq!(collectors["total"], json!(1));

    let (status, pushes) = http_request(
        &server,
        "GET",
        &format!("/v1/overlay/pushes?session_key={session_key}&limit=10"),
        None,
        &[],
    );
    assert_eq!(status, 200, "{pushes}");
    assert_eq!(pushes["total"], json!(2));
    assert!(pushes["items"][0]["acknowledged_at"].is_string());

    let second_push_id = pushes["items"][1]["push_id"].as_str().unwrap().to_string();
    let (status, action) = http_request(
        &server,
        "POST",
        &format!("/v1/overlay/pushes/{second_push_id}/action"),
        Some(&json!({"action": "copy"})),
        &[],
    );
    assert_eq!(status, 200, "{action}");
    assert_eq!(action["accepted"], json!(true));
    let (status, _) = http_request(
        &server,
        "POST",
        &format!("/v1/overlay/pushes/{second_push_id}/action"),
        Some(&json!({"action": "copy"})),
        &[],
    );
    assert_eq!(status, 404);
    let (status, _) = http_request(
        &server,
        "POST",
        &format!("/v1/overlay/pushes/{second_push_id}/action"),
        Some(&json!({"action": "invalid"})),
        &[],
    );
    assert_eq!(status, 422);

    let (status, cache) = http_request(
        &server,
        "GET",
        "/v1/overlay/recent-cache?limit=10",
        None,
        &[],
    );
    assert_eq!(status, 200, "{cache}");
    assert_eq!(cache["total"], json!(1));
    assert_eq!(cache["items"][0]["session_key"], json!(session_key));
    assert!(cache["items"][0]["latest_push"].is_object());
    assert_eq!(
        cache["items"][0]["latest_message"]["text"],
        json!("收到床有小划痕 掉漆了")
    );

    let (status, manual) = http_request(
        &server,
        "POST",
        "/v1/decisions",
        Some(&json!({"session_id": session_id, "message": "还是太少了吧 再加点"})),
        &[],
    );
    assert_eq!(status, 200, "{manual}");
    assert_eq!(manual["step"], json!(2));
    assert!(manual["push_id"].is_string());
    let manual_push = ws_read_type(&mut ws, "decision");
    assert_eq!(manual_push["decision"]["step"], json!(2));
    assert_eq!(manual_push["decision"]["context_revision"], json!(3));
}

#[test]
fn negotiation_state_escalates_and_persists_across_restart() {
    let dir = temp_dir("negotiation");
    {
        let mut server = TestServer::start_at(dir.clone(), AuthConfig::default(), 30);
        let mut ws = connect_and_prime(&server);
        let event = message_event(
            "evt-1",
            "idem-1",
            "conv-neg",
            "收到床有小划痕 掉漆了",
            "customer",
        );
        let (status, _) = post_batch(&server, vec![event]);
        assert_eq!(status, 200);
        let push = ws_read_type(&mut ws, "decision");
        assert_eq!(push["decision"]["step"], json!(1));
        let session_id = push["session_id"].as_str().unwrap().to_string();

        let followup = message_event("evt-2", "idem-2", "conv-neg", "太少了吧 再加点", "customer");
        let (status, _) = post_batch(&server, vec![followup]);
        assert_eq!(status, 200);
        let push2 = ws_read_type(&mut ws, "decision");
        assert_eq!(push2["decision"]["step"], json!(2));
        assert_eq!(push2["sequence"], json!(2));
        assert_eq!(push2["decision"]["band"][1], json!(100));

        let (_, session) = http_request(
            &server,
            "GET",
            &format!("/v1/sessions/{session_id}"),
            None,
            &[],
        );
        assert_eq!(
            session["negotiation"]["scenario_intent"],
            json!("damage_minor")
        );
        assert_eq!(session["negotiation"]["step"], json!(2));
        assert_eq!(session["negotiation"]["ladder_index"], json!(2));
        assert_eq!(session["negotiation"]["return_unlocked"], json!(false));

        let third = message_event(
            "evt-3",
            "idem-3",
            "conv-neg",
            "还是不行 不同意 再加点",
            "customer",
        );
        let (status, _) = post_batch(&server, vec![third]);
        assert_eq!(status, 200);
        let push3 = ws_read_type(&mut ws, "decision");
        assert_eq!(push3["decision"]["step"], json!(3));
        assert_eq!(push3["sequence"], json!(3));
        drop(ws);
        server.preserve_dir();
    }
    let server = TestServer::start_at(dir.clone(), AuthConfig::default(), 30);
    let (status, sessions) = http_request(&server, "GET", "/v1/sessions", None, &[]);
    assert_eq!(status, 200, "{sessions}");
    assert_eq!(sessions["total"], json!(1));
    assert_eq!(sessions["items"][0]["negotiation"]["step"], json!(3));
    assert_eq!(sessions["items"][0]["revision"], json!(3));
    let (status, pushes) = http_request(&server, "GET", "/v1/overlay/pushes?limit=10", None, &[]);
    assert_eq!(status, 200);
    assert_eq!(pushes["total"], json!(3));
    let (_, health) = http_request(&server, "GET", "/health", None, &[]);
    assert_eq!(health["decisions"], json!(3));
    assert_eq!(health["sessions"], json!(1));
    assert_eq!(health["overlay_pushes"], json!(3));
    drop(server);
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn knowledge_import_proposals_approval_rejection_history_and_hot_reload() {
    let server = TestServer::start("knowledge", AuthConfig::default());
    let (_, initial) = http_request(&server, "GET", "/v1/knowledge", None, &[]);
    assert_eq!(initial["total"], json!(58));
    let base_pack_version = initial["pack_version"].as_str().unwrap().to_string();

    let new_unit = json!({
        "knowledge_id": "kn_new_1",
        "tenant_id": "default",
        "kind": "fact",
        "title": "测试热更新规则",
        "trigger": "测试 热更新",
        "content": "测试内容",
        "application_mode": "contextual",
        "priority": 60,
        "params": {}
    });
    let (status, imported) = http_request(
        &server,
        "POST",
        "/v1/knowledge/import?auto_publish=false",
        Some(&json!({"source": "test-pack.json", "units": [new_unit.clone()]})),
        &[],
    );
    assert_eq!(status, 200, "{imported}");
    assert_eq!(imported["imported_count"], json!(1));
    assert_eq!(imported["published_count"], json!(0));
    let (_, drafts) = http_request(&server, "GET", "/v1/knowledge?status=draft", None, &[]);
    assert_eq!(drafts["total"], json!(1));
    assert_eq!(drafts["items"][0]["status"], json!("draft"));
    let (_, health) = http_request(&server, "GET", "/health", None, &[]);
    assert_eq!(health["knowledge_units"], json!(58));
    assert_eq!(health["pack_version"], json!(base_pack_version));

    let (status, approved) = http_request(
        &server,
        "POST",
        "/v1/knowledge/kn_new_1/approve",
        Some(&json!({})),
        &[],
    );
    assert_eq!(status, 200, "{approved}");
    assert_eq!(approved["total"], json!(59));
    assert_ne!(approved["pack_version"], json!(base_pack_version));
    assert_eq!(
        server.state.pack_snapshot().pack_version,
        approved["pack_version"].as_str().unwrap()
    );
    let (_, history) = http_request(&server, "GET", "/v1/knowledge/kn_new_1/history", None, &[]);
    assert_eq!(history["total"], json!(1));
    assert_eq!(history["items"][0]["status"], json!("published"));

    let changed_unit = json!({
        "knowledge_id": "kn_new_1",
        "tenant_id": "default",
        "kind": "fact",
        "title": "测试热更新规则",
        "trigger": "测试 热更新",
        "content": "测试内容 v2",
        "application_mode": "contextual",
        "priority": 60,
        "params": {}
    });
    let (status, reimport) = http_request(
        &server,
        "POST",
        "/v1/knowledge/import",
        Some(&json!({"units": [changed_unit]})),
        &[],
    );
    assert_eq!(status, 200, "{reimport}");
    assert_eq!(reimport["proposal_ids"].as_array().unwrap().len(), 1);
    let proposal_id = reimport["proposal_ids"][0].as_str().unwrap().to_string();
    let (_, unit_before) = http_request(&server, "GET", "/v1/knowledge/kn_new_1", None, &[]);
    assert_eq!(unit_before["content"], json!("测试内容"));
    assert_eq!(unit_before["version"], json!(1));

    let (status, approved_proposal) = http_request(
        &server,
        "POST",
        &format!("/v1/knowledge/proposals/{proposal_id}/approve"),
        Some(&json!({})),
        &[],
    );
    assert_eq!(status, 200, "{approved_proposal}");
    assert_eq!(approved_proposal["status"], json!("approved"));
    let (_, unit_after) = http_request(&server, "GET", "/v1/knowledge/kn_new_1", None, &[]);
    assert_eq!(unit_after["content"], json!("测试内容 v2"));
    assert_eq!(unit_after["version"], json!(2));
    assert_eq!(unit_after["status"], json!("published"));
    let (_, history) = http_request(&server, "GET", "/v1/knowledge/kn_new_1/history", None, &[]);
    assert_eq!(history["total"], json!(2));

    let (status, _) = http_request(
        &server,
        "POST",
        &format!("/v1/knowledge/proposals/{proposal_id}/approve"),
        Some(&json!({})),
        &[],
    );
    assert_eq!(status, 409);
    let (status, _) = http_request(
        &server,
        "POST",
        "/v1/knowledge/proposals/knp_missing/approve",
        Some(&json!({})),
        &[],
    );
    assert_eq!(status, 404);

    let (status, version_conflict) = http_request(
        &server,
        "POST",
        "/v1/knowledge/proposals",
        Some(&json!({
            "operation": "update",
            "base_knowledge_id": "kn_new_1",
            "expected_version": 1,
            "content": "stale"
        })),
        &[],
    );
    assert_eq!(status, 409, "{version_conflict}");
    assert!(version_conflict["error"]
        .as_str()
        .unwrap()
        .contains("version"));

    let (status, created_proposal) = http_request(
        &server,
        "POST",
        "/v1/knowledge/proposals",
        Some(&json!({
            "operation": "create",
            "title": "人工新建知识",
            "content": "人工新建内容",
            "kind": "script",
            "intent": "general",
            "reason": "manual"
        })),
        &[],
    );
    assert_eq!(status, 200, "{created_proposal}");
    let created_proposal_id = created_proposal["proposal_id"]
        .as_str()
        .unwrap()
        .to_string();
    let (status, approved_created) = http_request(
        &server,
        "POST",
        &format!("/v1/knowledge/proposals/{created_proposal_id}/approve"),
        Some(&json!({})),
        &[],
    );
    assert_eq!(status, 200, "{approved_created}");
    assert_eq!(approved_created["status"], json!("approved"));
    let applied_id = approved_created["applied_knowledge_id"]
        .as_str()
        .unwrap()
        .to_string();
    let (_, health) = http_request(&server, "GET", "/health", None, &[]);
    assert_eq!(health["knowledge_units"], json!(60));

    let (status, rejected_proposal) = http_request(
        &server,
        "POST",
        "/v1/knowledge/proposals",
        Some(&json!({
            "operation": "update",
            "base_knowledge_id": applied_id,
            "content": "should not publish"
        })),
        &[],
    );
    assert_eq!(status, 200, "{rejected_proposal}");
    let rejected_id = rejected_proposal["proposal_id"]
        .as_str()
        .unwrap()
        .to_string();
    let (status, rejected) = http_request(
        &server,
        "POST",
        &format!("/v1/knowledge/proposals/{rejected_id}/reject?reason=no"),
        Some(&json!({})),
        &[],
    );
    assert_eq!(status, 200, "{rejected}");
    assert_eq!(rejected["status"], json!("rejected"));
    let (status, _) = http_request(
        &server,
        "POST",
        &format!("/v1/knowledge/proposals/{rejected_id}/reject"),
        Some(&json!({})),
        &[],
    );
    assert_eq!(status, 409);
    let (_, unit_still) = http_request(
        &server,
        "GET",
        &format!("/v1/knowledge/{applied_id}"),
        None,
        &[],
    );
    assert_eq!(unit_still["content"], json!("人工新建内容"));

    let (status, archive_proposal) = http_request(
        &server,
        "POST",
        "/v1/knowledge/proposals",
        Some(&json!({
            "operation": "archive",
            "base_knowledge_id": applied_id,
            "reason": "retire"
        })),
        &[],
    );
    assert_eq!(status, 200, "{archive_proposal}");
    let archive_id = archive_proposal["proposal_id"]
        .as_str()
        .unwrap()
        .to_string();
    let (status, archived) = http_request(
        &server,
        "POST",
        &format!("/v1/knowledge/proposals/{archive_id}/approve"),
        Some(&json!({})),
        &[],
    );
    assert_eq!(status, 200, "{archived}");
    let (_, health) = http_request(&server, "GET", "/health", None, &[]);
    assert_eq!(health["knowledge_units"], json!(59));
    let (_, unit_archived) = http_request(
        &server,
        "GET",
        &format!("/v1/knowledge/{applied_id}"),
        None,
        &[],
    );
    assert_eq!(unit_archived["status"], json!("archived"));

    let (status, auto_published) = http_request(
        &server,
        "POST",
        "/v1/knowledge/import?auto_publish=true",
        Some(&json!({"units": [{
            "knowledge_id": "kn_auto_1",
            "tenant_id": "default",
            "kind": "fact",
            "title": "自动发布",
            "content": "自动发布内容"
        }]})),
        &[],
    );
    assert_eq!(status, 200, "{auto_published}");
    assert_eq!(auto_published["published_count"], json!(1));
    let (_, health) = http_request(&server, "GET", "/health", None, &[]);
    assert_eq!(health["knowledge_units"], json!(60));
    let (status, proposals) = http_request(
        &server,
        "GET",
        "/v1/knowledge/proposals?status=proposed",
        None,
        &[],
    );
    assert_eq!(status, 200);
    assert_eq!(proposals["total"], json!(0));
    let (status, all_proposals) =
        http_request(&server, "GET", "/v1/knowledge/proposals", None, &[]);
    assert_eq!(status, 200);
    assert_eq!(all_proposals["total"], json!(4));
}

#[test]
fn auth_collector_overlay_api_ws_and_sse() {
    let auth = AuthConfig {
        collector_token: "collector-secret".to_string(),
        collector_tokens: Vec::new(),
        collector_ids: vec!["collector-1".to_string()],
        collector_shop_id: "shop-1".to_string(),
        overlay_token: "overlay-secret".to_string(),
        api_token: "api-secret".to_string(),
    };
    let server = TestServer::start("auth", auth);

    let (status, health) = http_request(&server, "GET", "/health", None, &[]);
    assert_eq!(status, 200);
    assert_eq!(health["status"], json!("ok"));

    let (status, _) = http_request(&server, "GET", "/v1/knowledge", None, &[]);
    assert_eq!(status, 401);
    let (status, _) = http_request(
        &server,
        "GET",
        "/v1/knowledge",
        None,
        &[("X-API-Token", "wrong")],
    );
    assert_eq!(status, 401);
    let (status, _) = http_request(
        &server,
        "GET",
        "/v1/knowledge",
        None,
        &[("X-API-Token", "api-secret")],
    );
    assert_eq!(status, 200);
    let (status, _) = http_request(
        &server,
        "GET",
        "/v1/knowledge",
        None,
        &[("Authorization", "Bearer api-secret")],
    );
    assert_eq!(status, 200);
    let (status, _) = http_request(&server, "GET", "/v1/customers", None, &[]);
    assert_eq!(status, 401);
    let (status, _) = http_request(
        &server,
        "GET",
        "/v1/customers",
        None,
        &[("X-API-Token", "api-secret")],
    );
    assert_eq!(status, 200);
    let (status, content_type, _) = http_text(&server, "GET", "/", None, &[]);
    assert_eq!(status, 200);
    assert!(content_type.starts_with("text/html"));

    let (status, auth_status) = http_request(&server, "GET", "/v1/auth/status", None, &[]);
    assert_eq!(status, 200, "{auth_status}");
    assert_eq!(auth_status["authenticated"], json!(false));
    assert_eq!(auth_status["username"], Value::Null);
    let (status, _, _) = http_login(&server, "admin", "wrong-password");
    assert_eq!(status, 401);
    let (status, _, _) = http_login(&server, "other", "admin123");
    assert_eq!(status, 401);
    let (status, login_body, set_cookie) = http_login(&server, "admin", "admin123");
    assert_eq!(status, 200, "{login_body}");
    assert_eq!(login_body["username"], json!("admin"));
    assert!(set_cookie.contains("HttpOnly"), "{set_cookie}");
    assert!(set_cookie.contains("SameSite=Strict"), "{set_cookie}");
    let cookie_pair = set_cookie.split(';').next().unwrap_or("").to_string();
    let cookie_headers = [("Cookie", cookie_pair.as_str())];
    let (status, customers) = http_request(&server, "GET", "/v1/customers", None, &cookie_headers);
    assert_eq!(status, 200, "{customers}");
    let (status, auth_status) =
        http_request(&server, "GET", "/v1/auth/status", None, &cookie_headers);
    assert_eq!(status, 200, "{auth_status}");
    assert_eq!(auth_status["authenticated"], json!(true));
    assert_eq!(auth_status["username"], json!("admin"));
    let (status, _) = http_request(
        &server,
        "POST",
        "/v1/auth/change-password",
        Some(&json!({"current_password": "admin123", "new_password": "newpass123"})),
        &[],
    );
    assert_eq!(status, 401);
    let (status, _) = http_request(
        &server,
        "POST",
        "/v1/auth/change-password",
        Some(&json!({"current_password": "wrong", "new_password": "newpass123"})),
        &cookie_headers,
    );
    assert_eq!(status, 401);
    let (status, _) = http_request(
        &server,
        "POST",
        "/v1/auth/change-password",
        Some(&json!({"current_password": "admin123", "new_password": "123"})),
        &cookie_headers,
    );
    assert_eq!(status, 400);
    let (status, change_body) = http_request(
        &server,
        "POST",
        "/v1/auth/change-password",
        Some(&json!({"current_password": "admin123", "new_password": "newpass123"})),
        &cookie_headers,
    );
    assert_eq!(status, 200, "{change_body}");
    let (status, _, _) = http_login(&server, "admin", "admin123");
    assert_eq!(status, 401);
    let (status, login_body, _) = http_login(&server, "admin", "newpass123");
    assert_eq!(status, 200, "{login_body}");
    let (status, logout_body) =
        http_request(&server, "POST", "/v1/auth/logout", None, &cookie_headers);
    assert_eq!(status, 200, "{logout_body}");
    let (status, _) = http_request(&server, "GET", "/v1/customers", None, &cookie_headers);
    assert_eq!(status, 401);

    let event = message_event(
        "evt-auth-1",
        "idem-auth-1",
        "conv-auth",
        "收到床有小划痕 掉漆了",
        "customer",
    );
    let batch = json!({"batch_id": "b-auth", "events": [event]});
    let (status, _) = http_request(
        &server,
        "POST",
        "/v1/platform/events/batch",
        Some(&batch),
        &[],
    );
    assert_eq!(status, 401);
    let (status, _) = http_request(
        &server,
        "POST",
        "/v1/platform/events/batch",
        Some(&batch),
        &[("X-Collector-Token", "collector-secret")],
    );
    assert_eq!(status, 403);
    let (status, _) = http_request(
        &server,
        "POST",
        "/v1/platform/events/batch",
        Some(&batch),
        &[
            ("X-Collector-Token", "collector-secret"),
            ("X-Collector-Id", "collector-2"),
            ("X-Shop-Id", "shop-1"),
        ],
    );
    assert_eq!(status, 403);
    let (status, _) = http_request(
        &server,
        "POST",
        "/v1/platform/events/batch",
        Some(&batch),
        &[
            ("X-Collector-Token", "collector-secret"),
            ("X-Collector-Id", "collector-1"),
            ("X-Shop-Id", "other-shop"),
        ],
    );
    assert_eq!(status, 403);
    let (status, accepted) = http_request(
        &server,
        "POST",
        "/v1/platform/events/batch",
        Some(&batch),
        &[
            ("X-Collector-Token", "collector-secret"),
            ("X-Collector-Id", "collector-1"),
            ("X-Shop-Id", "shop-1"),
        ],
    );
    assert_eq!(status, 200, "{accepted}");
    assert_eq!(accepted["accepted"], json!(["evt-auth-1"]));

    let (status, heartbeat) = http_request(
        &server,
        "POST",
        "/v1/platform/collectors/heartbeat",
        Some(&json!({"collector_id": "collector-1", "shop_id": "shop-1"})),
        &[
            ("X-Collector-Token", "collector-secret"),
            ("X-Collector-Id", "collector-1"),
            ("X-Shop-Id", "shop-1"),
        ],
    );
    assert_eq!(status, 200, "{heartbeat}");
    let (status, _) = http_request(
        &server,
        "POST",
        "/v1/platform/collectors/heartbeat",
        Some(&json!({"collector_id": "collector-2", "shop_id": "shop-1"})),
        &[
            ("X-Collector-Token", "collector-secret"),
            ("X-Collector-Id", "collector-2"),
            ("X-Shop-Id", "shop-1"),
        ],
    );
    assert_eq!(status, 403);

    let (status, _) = http_request(
        &server,
        "POST",
        "/v1/agent/focus-history",
        Some(
            &json!({"entries": [{"occurred_at": "2026-12-30T01:00:00Z", "state": "focus_refresh"}]}),
        ),
        &[],
    );
    assert_eq!(status, 401);
    let (status, _) = http_request(
        &server,
        "POST",
        "/v1/agent/focus-history",
        Some(
            &json!({"entries": [{"occurred_at": "2026-12-30T01:00:00Z", "state": "focus_refresh"}]}),
        ),
        &[("X-Collector-Token", "collector-secret")],
    );
    assert_eq!(status, 200);

    let (status, _) = http_request(
        &server,
        "POST",
        "/v1/decisions",
        Some(&json!({"message": "收到床有小划痕 掉漆了"})),
        &[],
    );
    assert_eq!(status, 401);
    let (status, decision) = http_request(
        &server,
        "POST",
        "/v1/decisions",
        Some(&json!({"message": "收到床有小划痕 掉漆了"})),
        &[("X-API-Token", "api-secret")],
    );
    assert_eq!(status, 200, "{decision}");

    let (status, _) = http_request(&server, "GET", "/v1/overlay/pushes", None, &[]);
    assert_eq!(status, 401);
    let (status, _) = http_request(
        &server,
        "GET",
        "/v1/overlay/pushes",
        None,
        &[("X-Overlay-Token", "wrong")],
    );
    assert_eq!(status, 401);
    let (status, pushes) = http_request(
        &server,
        "GET",
        "/v1/overlay/pushes",
        None,
        &[("X-Overlay-Token", "overlay-secret")],
    );
    assert_eq!(status, 200, "{pushes}");
    assert!(pushes["total"].as_u64().unwrap() >= 1);
    let (status, _) = http_request(
        &server,
        "GET",
        "/v1/overlay/pushes?token=overlay-secret",
        None,
        &[],
    );
    assert_eq!(status, 200);
    let (status, _) = http_request(
        &server,
        "GET",
        "/v1/overlay/recent-cache",
        None,
        &[("Authorization", "Bearer overlay-secret")],
    );
    assert_eq!(status, 200);

    let request = server
        .ws_url("/v1/overlay/ws?last_cursor=0")
        .as_str()
        .into_client_request()
        .expect("ws request");
    assert!(tungstenite::connect(request).is_err());

    let mut ws = connect_ws(
        &server,
        "/v1/overlay/ws?last_cursor=0",
        Some("overlay-secret"),
    );
    ws_send(&mut ws, json!({"type": "ping"}));
    let pong = ws_read_type(&mut ws, "pong");
    assert!(pong["max_cursor"].as_u64().unwrap() >= 1);

    let mut ws_query = connect_ws(
        &server,
        "/v1/overlay/ws?last_cursor=0&token=overlay-secret",
        None,
    );
    ws_send(&mut ws_query, json!({"type": "ping"}));
    let pong = ws_read_type(&mut ws_query, "pong");
    assert!(pong["max_cursor"].as_u64().unwrap() >= 1);

    let (status, _content_type, body) = http_text(
        &server,
        "POST",
        "/v1/context/decision/stream",
        Some(&json!({"message": "收到床有小划痕 掉漆了"})),
        &[],
    );
    assert_eq!(status, 401);
    assert!(!body.contains("event: result"));
    let (status, content_type, body) = http_text(
        &server,
        "POST",
        "/v1/context/decision/stream",
        Some(&json!({"message": "收到床有小划痕 掉漆了"})),
        &[("X-API-Token", "api-secret")],
    );
    assert_eq!(status, 200);
    assert!(content_type.contains("text/event-stream"));
    assert!(body.contains("event: stage"));
    assert!(body.contains("event: token"));
    assert!(body.contains("event: result"));
    assert!(body.contains("\"action\":\"answer\""));
}

#[test]
fn overlay_websocket_replay_sync_focus_and_cursor_correctness() {
    let server = TestServer::start("overlay-ws", AuthConfig::default());
    let mut ws = connect_and_prime(&server);

    let event1 = message_event(
        "evt-ws-1",
        "idem-ws-1",
        "conv-ws-1",
        "收到床有小划痕 掉漆了",
        "customer",
    );
    let (status, _) = post_batch(&server, vec![event1]);
    assert_eq!(status, 200);
    let push1 = ws_read_type(&mut ws, "decision");
    let cursor1 = push1["cursor"].as_u64().unwrap();
    let session_key1 = push1["session_key"].as_str().unwrap().to_string();
    let push_id1 = push1["push_id"].as_str().unwrap().to_string();
    ws_send(&mut ws, json!({"type": "ack", "push_id": push_id1}));
    let ack = ws_read_type(&mut ws, "ack");
    assert_eq!(ack["push_id"], json!(push_id1));

    let event2 = message_event(
        "evt-ws-2",
        "idem-ws-2",
        "conv-ws-2",
        "收到床有小划痕 掉漆了",
        "customer",
    );
    let (status, _) = post_batch(&server, vec![event2]);
    assert_eq!(status, 200);
    let push2 = ws_read_type(&mut ws, "decision");
    let cursor2 = push2["cursor"].as_u64().unwrap();
    assert!(cursor2 > cursor1);
    let session_key2 = push2["session_key"].as_str().unwrap().to_string();
    assert_ne!(session_key1, session_key2);
    let push_id2 = push2["push_id"].as_str().unwrap().to_string();

    let (status, action) = http_request(
        &server,
        "POST",
        &format!("/v1/overlay/pushes/{push_id2}/action"),
        Some(&json!({"action": "confirm"})),
        &[],
    );
    assert_eq!(status, 200, "{action}");
    let (status, _) = http_request(
        &server,
        "POST",
        &format!("/v1/overlay/pushes/{push_id2}/action"),
        Some(&json!({"action": "dismiss"})),
        &[],
    );
    assert_eq!(status, 404);

    drop(ws);

    let mut replay = connect_ws(
        &server,
        &format!("/v1/overlay/ws?last_cursor={cursor1}"),
        None,
    );
    let replayed = ws_read_type(&mut replay, "decision");
    assert_eq!(replayed["push_id"], json!(push_id2));
    assert_eq!(replayed["cursor"], json!(cursor2));

    ws_send(
        &mut replay,
        json!({"type": "cache_state", "sessions": [{"session_key": session_key1, "last_sequence": 0, "last_cursor": cursor1}]}),
    );
    let cached_push = ws_read_type(&mut replay, "decision");
    assert_eq!(cached_push["session_key"], json!(session_key1));
    let sync = ws_read_type(&mut replay, "sync_complete");
    assert_eq!(sync["requested_sessions"], json!(1));
    assert!(sync["sent_pushes"].as_u64().unwrap() >= 1);
    assert_eq!(sync["max_cursor"], json!(cursor2));

    ws_send(&mut replay, json!({"type": "sync", "last_cursor": cursor1}));
    let synced_push = ws_read_type(&mut replay, "decision");
    assert_eq!(synced_push["push_id"], json!(push_id2));
    let sync2 = ws_read_type(&mut replay, "sync_complete");
    assert!(sync2["sent_pushes"].as_u64().unwrap() >= 1);

    ws_send(
        &mut replay,
        json!({"type": "focus", "session_key": session_key2, "state": "session_switch"}),
    );
    let focus_ack = ws_read_type(&mut replay, "focus_ack");
    assert_eq!(focus_ack["session_key"], json!(session_key2));
    let focus_frame = ws_read_type(&mut replay, "focus");
    assert_eq!(focus_frame["session_key"], json!(session_key2));
    assert_eq!(focus_frame["state"], json!("focus_gained"));
    let (status, focus_state) = http_request(&server, "GET", "/v1/overlay/focus", None, &[]);
    assert_eq!(status, 200);
    assert_eq!(focus_state["focused_session_key"], json!(session_key2));

    ws_send(
        &mut replay,
        json!({"type": "focus", "state": "focus_cleared"}),
    );
    let focus_ack_clear = ws_read_type(&mut replay, "focus_ack");
    assert_eq!(focus_ack_clear["session_key"], Value::Null);
    let focus_clear = ws_read_type(&mut replay, "focus");
    assert_eq!(focus_clear["state"], json!("focus_cleared"));

    ws_send(&mut replay, json!({"type": "ping"}));
    let pong = ws_read_type(&mut replay, "pong");
    assert_eq!(pong["max_cursor"], json!(cursor2));

    let (status, pushed) = http_request(
        &server,
        "GET",
        &format!("/v1/overlay/pushes?session_key={session_key2}&after_sequence=0&limit=10"),
        None,
        &[],
    );
    assert_eq!(status, 200, "{pushed}");
    assert_eq!(pushed["total"], json!(1));
    assert_eq!(pushed["items"][0]["push_id"], json!(push_id2));
    assert!(pushed["items"][0]["acknowledged_at"].is_string());
}

#[test]
fn sse_stream_emits_stages_tokens_and_result_and_persists_decision() {
    let server = TestServer::start("sse", AuthConfig::default());
    let (status, content_type, body) = http_text(
        &server,
        "POST",
        "/v1/context/decision/stream",
        Some(&json!({"message": "收到床有小划痕 掉漆了"})),
        &[],
    );
    assert_eq!(status, 200);
    assert!(content_type.contains("text/event-stream"));
    assert!(body.contains("event: stage\ndata: {\"message\":\"prepare\"}"));
    assert!(body.contains("event: stage\ndata: {\"message\":\"generate\"}"));
    assert!(body.contains("event: token"));
    assert!(body.contains("event: result"));
    assert!(body.contains("\"action\":\"answer\""));
    assert!(body.contains("\"llm_source\":\"fallback_local\""));
    let (status, _, _) = http_text(
        &server,
        "POST",
        "/v1/context/decision/stream",
        Some(&json!({"message": "   "})),
        &[],
    );
    assert_eq!(status, 400);
    let (_, health) = http_request(&server, "GET", "/health", None, &[]);
    assert_eq!(health["decisions"], json!(1));
}

#[test]
fn health_and_audit_and_session_focus_fallback() {
    let server = TestServer::start("ops", AuthConfig::default());
    let (status, health) = http_request(&server, "GET", "/health", None, &[]);
    assert_eq!(status, 200);
    assert_eq!(health["status"], json!("ok"));
    assert_eq!(health["knowledge_units"], json!(58));
    assert_eq!(health["decisions"], json!(0));
    assert_eq!(health["sessions"], json!(0));
    assert_eq!(health["overlay_pushes"], json!(0));
    assert_eq!(health["collectors"], json!(0));
    assert_eq!(health["overlay_connections"], json!(0));
    assert_eq!(health["llm_configured"], json!(false));

    let (status, healthz) = http_request(&server, "GET", "/healthz", None, &[]);
    assert_eq!(status, 200);
    assert_eq!(healthz["service"], json!("cs-agent-server"));

    let mut ws = connect_and_prime(&server);
    let single_event = message_event(
        "evt-single-1",
        "idem-single-1",
        "conv-single",
        "收到床有小划痕 掉漆了",
        "customer",
    );
    let (status, single_response) = http_request(
        &server,
        "POST",
        "/v1/platform/events",
        Some(&single_event),
        &[],
    );
    assert_eq!(status, 200, "{single_response}");
    assert_eq!(single_response["accepted"], json!(true));
    assert_eq!(single_response["duplicate"], json!(false));
    assert_eq!(single_response["association_status"], json!("confirmed"));
    assert_eq!(single_response["context_revision"], json!(1));
    let (status, duplicate_response) = http_request(
        &server,
        "POST",
        "/v1/platform/events",
        Some(&single_event),
        &[],
    );
    assert_eq!(status, 200, "{duplicate_response}");
    assert_eq!(duplicate_response["accepted"], json!(false));
    assert_eq!(duplicate_response["duplicate"], json!(true));

    let push = ws_read_type(&mut ws, "decision");
    let push_id = push["push_id"].as_str().unwrap().to_string();
    ws_send(
        &mut ws,
        json!({"type": "action", "push_id": push_id, "action": "edit"}),
    );
    let ack = ws_read_type(&mut ws, "ack");
    assert_eq!(ack["action"], json!("edit"));
    assert_eq!(ack["push_id"], json!(push_id));

    let (status, imported) = http_request(
        &server,
        "POST",
        "/v1/knowledge/import",
        Some(&json!({"units": [
            {"knowledge_id": "kn_batch_1", "title": "批量审批1", "content": "内容1", "kind": "fact"},
            {"knowledge_id": "kn_batch_2", "title": "批量审批2", "content": "内容2", "kind": "fact"}
        ]})),
        &[],
    );
    assert_eq!(status, 200, "{imported}");
    let (status, batch_approved) = http_request(
        &server,
        "POST",
        "/v1/knowledge/approve-batch",
        Some(&json!({"knowledge_ids": ["kn_batch_1", "kn_batch_2", "kn_missing"]})),
        &[],
    );
    assert_eq!(status, 200, "{batch_approved}");
    assert_eq!(batch_approved["approved_count"], json!(2));
    assert_eq!(batch_approved["skipped_ids"], json!(["kn_missing"]));

    let (status, missing) = http_request(&server, "GET", "/v1/sessions/missing", None, &[]);
    assert_eq!(status, 404, "{missing}");
    let (status, _missing_messages) =
        http_request(&server, "GET", "/v1/sessions/missing/messages", None, &[]);
    assert_eq!(status, 404);
    let (status, resolve) = http_request(
        &server,
        "POST",
        "/v1/sessions/resolve",
        Some(&json!({"platform": "taobao", "shop_id": "shop-1"})),
        &[],
    );
    assert_eq!(status, 200, "{resolve}");
    assert_eq!(resolve["matched"], json!(false));
    assert_eq!(resolve["state"], json!("ambiguous"));

    let (status, audit) = http_request(&server, "GET", "/v1/audit?limit=10", None, &[]);
    assert_eq!(status, 200);
    assert!(audit["total"].is_u64());
}

#[test]
fn multi_tenant_collector_tokens_bind_shop_and_isolate_sessions_and_knowledge() {
    let auth = AuthConfig {
        collector_token: String::new(),
        collector_tokens: vec![
            CollectorTokenBinding {
                token: "token-shop-a".to_string(),
                shop_id: "shop-a".to_string(),
            },
            CollectorTokenBinding {
                token: "token-shop-b".to_string(),
                shop_id: "shop-b".to_string(),
            },
            CollectorTokenBinding {
                token: "token-wild".to_string(),
                shop_id: String::new(),
            },
        ],
        collector_ids: Vec::new(),
        collector_shop_id: String::new(),
        overlay_token: "overlay-secret".to_string(),
        api_token: "api-secret".to_string(),
    };
    let server = TestServer::start("multi-tenant", auth);
    let api_headers = [("X-API-Token", "api-secret")];

    let (status, _) = http_request(&server, "GET", "/v1/sessions", None, &[]);
    assert_eq!(status, 401);

    let mut event_a = message_event(
        "evt-mt-a",
        "idem-mt-a",
        "conv-shared",
        "收到床有小划痕 掉漆了",
        "customer",
    );
    event_a["payload"]["shop_id"] = json!("unknown-shop");
    let (status, accepted_a) = http_request(
        &server,
        "POST",
        "/v1/platform/events/batch",
        Some(&json!({"batch_id": "b-mt-a", "events": [event_a]})),
        &[("X-Collector-Token", "token-shop-a")],
    );
    assert_eq!(status, 200, "{accepted_a}");
    assert_eq!(accepted_a["accepted"], json!(["evt-mt-a"]));

    let mut event_b = message_event(
        "evt-mt-b",
        "idem-mt-b",
        "conv-shared",
        "收到床有小划痕 掉漆了",
        "customer",
    );
    event_b["payload"]["shop_id"] = json!("unknown-shop");
    let (status, accepted_b) = http_request(
        &server,
        "POST",
        "/v1/platform/events/batch",
        Some(&json!({"batch_id": "b-mt-b", "events": [event_b]})),
        &[("X-Collector-Token", "token-shop-b")],
    );
    assert_eq!(status, 200, "{accepted_b}");
    assert_eq!(accepted_b["accepted"], json!(["evt-mt-b"]));

    let (status, sessions_a) = http_request(
        &server,
        "GET",
        "/v1/sessions?shop_id=shop-a",
        None,
        &api_headers,
    );
    assert_eq!(status, 200, "{sessions_a}");
    assert_eq!(sessions_a["total"], json!(1));
    assert_eq!(sessions_a["items"][0]["shop_id"], json!("shop-a"));
    assert_eq!(
        sessions_a["items"][0]["conversation_id"],
        json!("conv-shared")
    );
    let session_a_key = sessions_a["items"][0]["session_key"]
        .as_str()
        .unwrap()
        .to_string();
    let (_, sessions_b) = http_request(
        &server,
        "GET",
        "/v1/sessions?shop_id=shop-b",
        None,
        &api_headers,
    );
    assert_eq!(sessions_b["total"], json!(1));
    assert_eq!(sessions_b["items"][0]["shop_id"], json!("shop-b"));
    assert_ne!(sessions_b["items"][0]["session_key"], json!(session_a_key));
    let (_, all_sessions) = http_request(&server, "GET", "/v1/sessions", None, &api_headers);
    assert_eq!(all_sessions["total"], json!(2));

    let (status, mismatch) = http_request(
        &server,
        "POST",
        "/v1/platform/collectors/heartbeat",
        Some(&json!({"collector_id": "collector-a"})),
        &[
            ("X-Collector-Token", "token-shop-a"),
            ("X-Shop-Id", "shop-b"),
        ],
    );
    assert_eq!(status, 403, "{mismatch}");

    let (status, heartbeat) = http_request(
        &server,
        "POST",
        "/v1/platform/collectors/heartbeat",
        Some(&json!({"collector_id": "collector-a", "shop_id": "unknown-shop"})),
        &[("X-Collector-Token", "token-shop-a")],
    );
    assert_eq!(status, 200, "{heartbeat}");
    let (_, collectors) = http_request(
        &server,
        "GET",
        "/v1/platform/collectors",
        None,
        &api_headers,
    );
    assert_eq!(collectors["items"][0]["shop_id"], json!("shop-a"));

    let mut event_c = message_event(
        "evt-mt-c",
        "idem-mt-c",
        "conv-c",
        "物流到哪里了 什么时候送到",
        "customer",
    );
    event_c["payload"]["shop_id"] = json!("shop-c");
    let (status, accepted_c) = http_request(
        &server,
        "POST",
        "/v1/platform/events/batch",
        Some(&json!({"batch_id": "b-mt-c", "events": [event_c]})),
        &[("X-Collector-Token", "token-wild"), ("X-Shop-Id", "shop-c")],
    );
    assert_eq!(status, 200, "{accepted_c}");
    assert_eq!(accepted_c["accepted"], json!(["evt-mt-c"]));

    let mut unbound_event = message_event(
        "evt-mt-unknown",
        "idem-mt-unknown",
        "conv-unknown",
        "你好",
        "customer",
    );
    unbound_event["payload"]["shop_id"] = json!("unknown-shop");
    let (status, rejected_unbound) = http_request(
        &server,
        "POST",
        "/v1/platform/events/batch",
        Some(&json!({"batch_id": "b-mt-unknown", "events": [unbound_event]})),
        &[("X-Collector-Token", "token-wild")],
    );
    assert_eq!(status, 200, "{rejected_unbound}");
    assert_eq!(rejected_unbound["accepted"], json!([]));
    assert_eq!(
        rejected_unbound["rejected"][0]["code"],
        json!("VALIDATION_ERROR")
    );

    let (status, imported) = http_request(
        &server,
        "POST",
        "/v1/knowledge/import?auto_publish=true",
        Some(&json!({"units": [{
            "knowledge_id": "kn_shop_a_only",
            "tenant_id": "default",
            "shop_ids": ["shop-a"],
            "kind": "fact",
            "title": "店铺A专属规则",
            "trigger": "店铺A专属 测试",
            "content": "这是仅店铺A可见的规则内容",
            "application_mode": "contextual",
            "priority": 90,
            "params": {}
        }]})),
        &api_headers,
    );
    assert_eq!(status, 200, "{imported}");
    let (_, knowledge_a) = http_request(
        &server,
        "GET",
        "/v1/knowledge?shop_id=shop-a",
        None,
        &api_headers,
    );
    assert!(knowledge_a["items"]
        .as_array()
        .unwrap()
        .iter()
        .any(|item| item["knowledge_id"] == json!("kn_shop_a_only")));
    let (_, knowledge_b) = http_request(
        &server,
        "GET",
        "/v1/knowledge?shop_id=shop-b",
        None,
        &api_headers,
    );
    assert!(!knowledge_b["items"]
        .as_array()
        .unwrap()
        .iter()
        .any(|item| item["knowledge_id"] == json!("kn_shop_a_only")));
    let (_, decision_a) = http_request(
        &server,
        "POST",
        "/v1/decisions",
        Some(&json!({"shop_id": "shop-a", "message": "店铺A专属 测试"})),
        &api_headers,
    );
    let (_, decision_b) = http_request(
        &server,
        "POST",
        "/v1/decisions",
        Some(&json!({"shop_id": "shop-b", "message": "店铺A专属 测试"})),
        &api_headers,
    );
    assert!(decision_a["evidence_ids"]
        .as_array()
        .unwrap()
        .iter()
        .any(|item| item == "kn_shop_a_only"));
    assert!(!decision_b["evidence_ids"]
        .as_array()
        .unwrap()
        .iter()
        .any(|item| item == "kn_shop_a_only"));
}

#[test]
fn customers_and_messages_can_be_queried_by_customer_or_session_and_chat_ui_is_served() {
    let server = TestServer::start("customer-messages", AuthConfig::default());
    let mut first = message_event(
        "evt-1",
        "idem-1",
        "conv-1",
        "收到床有小划痕 掉漆了",
        "customer",
    );
    let mut second = message_event("evt-2", "idem-2", "conv-1", "客服回复", "agent");
    let mut other = message_event("evt-3", "idem-3", "conv-2", "另一个客户", "customer");
    other["payload"]["buyer_id"] = json!("buyer-2");
    other["payload"]["actor"]["id"] = json!("buyer-2");
    second["payload"]["actor"]["type"] = json!("agent");
    second["payload"]["actor"]["id"] = json!("op-1");
    first["payload"]["buyer_id"] = json!("buyer-1");
    second["payload"]["buyer_id"] = json!("buyer-1");

    let (status, response) = post_batch(&server, vec![first, second, other]);
    assert_eq!(status, 200, "{response}");

    let (status, customers) = http_request(&server, "GET", "/v1/customers?limit=10", None, &[]);
    assert_eq!(status, 200, "{customers}");
    assert_eq!(customers["total"], json!(2));
    let buyer_one = customers["items"]
        .as_array()
        .unwrap()
        .iter()
        .find(|item| item["customer_id"] == json!("buyer-1"))
        .expect("buyer-1 summary");
    assert_eq!(buyer_one["message_count"], json!(2));
    assert_eq!(buyer_one["session_count"], json!(1));
    assert!(buyer_one["last_message_preview"]
        .as_str()
        .is_some_and(|value| !value.is_empty()));

    let (status, filtered) = http_request(&server, "GET", "/v1/customers?q=buyer-2", None, &[]);
    assert_eq!(status, 200, "{filtered}");
    assert_eq!(filtered["total"], json!(1));
    assert_eq!(filtered["items"][0]["customer_id"], json!("buyer-2"));

    let (status, by_customer) = http_request(
        &server,
        "GET",
        "/v1/customers/buyer-1/messages?limit=20",
        None,
        &[],
    );
    assert_eq!(status, 200, "{by_customer}");
    assert_eq!(by_customer["total"], json!(2));
    assert_eq!(by_customer["customer"]["customer_id"], json!("buyer-1"));
    assert_eq!(
        by_customer["items"][0]["text"],
        json!("收到床有小划痕 掉漆了")
    );
    assert_eq!(by_customer["items"][1]["actor_type"], json!("agent"));
    let session_id = by_customer["sessions"][0]["session_id"]
        .as_str()
        .expect("session id")
        .to_string();

    let (status, unified) = http_request(
        &server,
        "GET",
        "/v1/messages?customer_id=buyer-1&limit=20",
        None,
        &[],
    );
    assert_eq!(status, 200, "{unified}");
    assert_eq!(unified["total"], json!(2));
    assert_eq!(unified["sessions"][0]["session_id"], json!(session_id));

    let (status, by_session) = http_request(
        &server,
        "GET",
        &format!("/v1/messages?session_id={session_id}&limit=20"),
        None,
        &[],
    );
    assert_eq!(status, 200, "{by_session}");
    assert_eq!(by_session["total"], json!(2));
    assert_eq!(by_session["session"]["session_id"], json!(session_id));
    assert_eq!(by_session["customer"]["customer_id"], json!("buyer-1"));

    let (status, missing_filter) = http_request(&server, "GET", "/v1/messages", None, &[]);
    assert_eq!(status, 400, "{missing_filter}");
    let (status, missing_customer) = http_request(
        &server,
        "GET",
        "/v1/messages?customer_id=missing",
        None,
        &[],
    );
    assert_eq!(status, 404, "{missing_customer}");

    let (status, content_type, html) = http_text(&server, "GET", "/", None, &[]);
    assert_eq!(status, 200);
    assert!(content_type.starts_with("text/html"), "{content_type}");
    assert!(html.contains("只读消息视图"));
    assert!(html.contains("customer-list"));
    let (status, _, chat_html) = http_text(&server, "GET", "/chat", None, &[]);
    assert_eq!(status, 200);
    assert!(chat_html.contains("进入只读消息台"));
    assert!(chat_html.contains("修改密码"));
}
