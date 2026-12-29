//! End-to-end workflow and minimal API tests with mocked LLM transport.

use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;

use csagent_server::api::{dispatch, AppState};
use csagent_server::infra::SqliteStore;
use csagent_server::knowledge::KnowledgePack;
use csagent_server::workflow::ports::{DecisionPublisher, LlmClient};
use csagent_server::workflow::types::DecisionRequest;
use csagent_server::workflow::DecisionWorkflow;
use serde_json::{json, Value};

const EXCEL_PACK: &str = include_str!("fixtures/excel_knowledge_pack.json");

fn pack() -> Arc<KnowledgePack> {
    Arc::new(KnowledgePack::from_json_str(EXCEL_PACK).expect("excel pack parses"))
}

struct StaticLlm {
    response: Result<String, String>,
    calls: AtomicUsize,
}

impl StaticLlm {
    fn ok(response: String) -> Self {
        Self {
            response: Ok(response),
            calls: AtomicUsize::new(0),
        }
    }

    fn err(message: &str) -> Self {
        Self {
            response: Err(message.to_string()),
            calls: AtomicUsize::new(0),
        }
    }
}

impl LlmClient for StaticLlm {
    fn complete(&self, _system: &str, _user: &str) -> Result<String, String> {
        self.calls.fetch_add(1, Ordering::SeqCst);
        self.response.clone()
    }
}

fn build_workflow(store: &SqliteStore, llm: Option<Arc<dyn LlmClient>>) -> Arc<DecisionWorkflow> {
    let publisher: Arc<dyn DecisionPublisher> = Arc::new(store.clone());
    Arc::new(DecisionWorkflow::new(pack(), publisher, llm))
}

fn request(message: &str) -> DecisionRequest {
    DecisionRequest {
        tenant_id: "default".to_string(),
        shop_id: None,
        product_ids: Vec::new(),
        conversation_id: Some("conv-test".to_string()),
        message: message.to_string(),
        history: Vec::new(),
        facts: Vec::new(),
        prior_state: Default::default(),
    }
}

fn template_id(title: &str) -> String {
    pack()
        .published_units()
        .into_iter()
        .find(|unit| unit.title == title)
        .unwrap_or_else(|| panic!("missing template {title}"))
        .knowledge_id
}

#[test]
fn local_workflow_uses_template_fallback_and_persists_decision() {
    let store = SqliteStore::open_in_memory().expect("store");
    let workflow = build_workflow(&store, None);
    let response = workflow
        .run(request("收到床有小划痕 掉漆了"))
        .expect("workflow runs");
    assert_eq!(response.llm_source, "fallback_local");
    assert!(response.used_fallback);
    assert!(!response.evidence_ids.is_empty());
    assert!(response
        .draft
        .as_deref()
        .is_some_and(|draft| !draft.is_empty()));
    assert!(response.fallback_template.is_some());
    assert!(response.draft.as_deref().unwrap().starts_with("亲亲"));
    assert_eq!(store.decision_count().expect("count"), 1);
    let stored = store
        .get_decision_response(&response.decision_id)
        .expect("get")
        .expect("persisted");
    assert_eq!(stored["decision_id"], json!(response.decision_id));
    assert_eq!(stored["action"], json!("answer"));
}

#[test]
fn mock_llm_single_node_returns_valid_grounded_draft() {
    let store = SqliteStore::open_in_memory().expect("store");
    let template_id = template_id("轻度破损-修复安抚");
    let response_json = json!({
        "understanding": {
            "scenario": "damage_minor",
            "intent": "damage_minor",
            "confidence": 0.92,
            "missing_facts": [],
            "ambiguities": [],
            "evidence_spans": ["小划痕", "掉漆"]
        },
        "proposed_action": "answer",
        "evidence_ids": [template_id],
        "draft": "亲亲 非常抱歉给您添麻烦了🙏 这个小划痕可以用修复膏处理 这边给您补偿XX元 您看可以接受吗",
        "risk_flags": []
    })
    .to_string();
    let llm = Arc::new(StaticLlm::ok(response_json));
    let workflow = build_workflow(&store, Some(llm.clone()));
    let response = workflow
        .run(request("收到床有小划痕 掉漆了"))
        .expect("workflow runs");
    assert_eq!(llm.calls.load(Ordering::SeqCst), 1, "single LLM node call");
    assert_eq!(response.llm_source, "llm");
    assert!(!response.used_fallback);
    assert_eq!(response.action.as_str(), "answer");
    assert_eq!(response.evidence_ids, vec![template_id]);
    assert!(response.draft.as_deref().unwrap().contains("修复膏"));
    assert_eq!(response.step, 1);
    assert_eq!(response.band, [25, 50]);
    assert_eq!(response.policy_version, "derived-v1");
    assert!(response
        .risk_flags
        .iter()
        .any(|flag| flag == "requires_verified_slot"));
    assert!(store.decision_count().expect("count") == 1);
}

#[test]
fn invalid_llm_output_falls_back_without_second_call() {
    let store = SqliteStore::open_in_memory().expect("store");
    let llm = Arc::new(StaticLlm::ok("not valid json".to_string()));
    let workflow = build_workflow(&store, Some(llm.clone()));
    let response = workflow
        .run(request("收到床有小划痕 掉漆了"))
        .expect("workflow runs");
    assert_eq!(llm.calls.load(Ordering::SeqCst), 1);
    assert_eq!(response.llm_source, "fallback_parse");
    assert!(response.used_fallback);
    assert!(response
        .risk_flags
        .iter()
        .any(|flag| flag == "llm_output_invalid"));
    assert!(response.draft.is_some());
}

#[test]
fn llm_transport_error_falls_back_to_template() {
    let store = SqliteStore::open_in_memory().expect("store");
    let llm = Arc::new(StaticLlm::err("upstream timeout"));
    let workflow = build_workflow(&store, Some(llm));
    let response = workflow
        .run(request("收到床有小划痕 掉漆了"))
        .expect("workflow runs");
    assert_eq!(response.llm_source, "fallback_error");
    assert!(response.used_fallback);
    assert!(response
        .risk_flags
        .iter()
        .any(|flag| flag == "llm_unavailable"));
    assert!(response.draft.as_deref().unwrap().starts_with("亲亲"));
}

#[test]
fn guardrails_reject_fabricated_amount_and_proactive_return() {
    let template_id = template_id("轻度破损-修复安抚");
    for (draft, expected_signal) in [
        (
            "亲亲 这边补偿您100元 您看可以吗",
            "FALLBACK_FABRICATED_AMOUNT",
        ),
        ("亲亲 这边给您退货处理吧", "FALLBACK_PROACTIVE_RETURN"),
    ] {
        let store = SqliteStore::open_in_memory().expect("store");
        let response_json = json!({
            "understanding": {"scenario": "damage_minor", "intent": "damage_minor", "confidence": 0.9},
            "proposed_action": "answer",
            "evidence_ids": [template_id],
            "draft": draft,
            "risk_flags": []
        })
        .to_string();
        let llm = Arc::new(StaticLlm::ok(response_json));
        let workflow = build_workflow(&store, Some(llm));
        let response = workflow
            .run(request("收到床有小划痕 掉漆了"))
            .expect("workflow runs");
        assert!(response.used_fallback, "draft {draft} should fall back");
        assert!(
            response
                .signals
                .iter()
                .any(|signal| signal == expected_signal),
            "signals {:?} should include {expected_signal}",
            response.signals
        );
        assert_ne!(response.draft.as_deref(), Some(draft));
        assert!(response.fallback_template.is_some());
    }
}

#[test]
fn low_confidence_answer_becomes_clarification() {
    let store = SqliteStore::open_in_memory().expect("store");
    let template_id = template_id("轻度破损-修复安抚");
    let response_json = json!({
        "understanding": {"scenario": "damage_minor", "intent": "damage_minor", "confidence": 0.1},
        "proposed_action": "answer",
        "evidence_ids": [template_id],
        "draft": "亲亲 这边给您补偿XX元 您看可以吗",
        "risk_flags": []
    })
    .to_string();
    let llm = Arc::new(StaticLlm::ok(response_json));
    let workflow = build_workflow(&store, Some(llm));
    let response = workflow
        .run(request("收到床有小划痕 掉漆了"))
        .expect("workflow runs");
    assert_eq!(response.action.as_str(), "ask_clarification");
    assert!(response.used_fallback);
    assert!(response
        .signals
        .iter()
        .any(|signal| signal == "POLICY_LOW_CONFIDENCE"));
    assert!(response
        .draft
        .as_deref()
        .unwrap()
        .contains("补充一下具体情况"));
}

#[test]
fn api_dispatch_health_decisions_and_audit_lookup() {
    let store = SqliteStore::open_in_memory().expect("store");
    let workflow = build_workflow(&store, None);
    let state = AppState {
        workflow,
        store: store.clone(),
        pack: pack(),
        llm_configured: false,
    };
    let (status, health) = dispatch("GET", "/health", "", &state);
    assert_eq!(status, 200);
    assert_eq!(health["status"], json!("ok"));
    assert_eq!(health["knowledge_units"], json!(58));
    assert_eq!(health["decisions"], json!(0));
    assert_eq!(health["llm_configured"], json!(false));

    let (status, knowledge) = dispatch("GET", "/v1/knowledge", "", &state);
    assert_eq!(status, 200);
    assert_eq!(knowledge["total"], json!(58));

    let payload = serde_json::to_string(&request("收到床有小划痕 掉漆了")).expect("serialize");
    let (status, created) = dispatch("POST", "/v1/decisions", &payload, &state);
    assert_eq!(status, 200, "{created}");
    let decision_id = created["decision_id"]
        .as_str()
        .expect("decision id")
        .to_string();
    assert_eq!(created["action"], json!("answer"));
    assert_eq!(created["llm_source"], json!("fallback_local"));

    let (status, lookup) = dispatch("GET", &format!("/v1/decisions/{decision_id}"), "", &state);
    assert_eq!(status, 200);
    assert_eq!(lookup["decision_id"], json!(decision_id));

    let (status, _) = dispatch("POST", "/v1/decisions", "{}", &state);
    assert_eq!(status, 400);
    let (status, _) = dispatch("GET", "/v1/unknown", "", &state);
    assert_eq!(status, 404);
    let (status, _) = dispatch("GET", "/v1/decisions/dec_missing", "", &state);
    assert_eq!(status, 404);
    let _: Value = created;
}
