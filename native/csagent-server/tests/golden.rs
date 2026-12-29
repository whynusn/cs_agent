//! Golden extraction/retrieval/injection contract ported from the Python fixture.

use std::collections::{HashMap, HashSet};

use csagent_server::knowledge::{
    knowledge_evidence, retrieval_query, retrieve, select_always_on, HistoryTurn, KnowledgePack,
    KnowledgeUnit,
};
use csagent_server::rules::{
    authorize, verify_draft, Action, LlmProposal, PolicyPack, PriorState, Understanding,
};
use serde_json::Value;

const GOLDEN: &str = include_str!("../../../tests/fixtures/knowledge_golden_set.json");
const EXCEL_PACK: &str = include_str!("fixtures/excel_knowledge_pack.json");
const BUILTIN_PACK: &str = include_str!("fixtures/builtin_knowledge_pack.json");

fn golden() -> Value {
    serde_json::from_str(GOLDEN).expect("golden fixture parses")
}

fn excel_pack() -> KnowledgePack {
    KnowledgePack::from_json_str(EXCEL_PACK).expect("excel pack parses")
}

fn builtin_pack() -> KnowledgePack {
    KnowledgePack::from_json_str(BUILTIN_PACK).expect("builtin pack parses")
}

fn units_by_seq(pack: &KnowledgePack) -> HashMap<i64, KnowledgeUnit> {
    pack.units
        .iter()
        .map(|unit| {
            let seq = unit
                .params
                .get("source_seq")
                .and_then(Value::as_i64)
                .expect("source_seq present");
            (seq, unit.clone())
        })
        .collect()
}

fn assert_json_matches(actual: &Value, expected: &Value, context: &str) {
    assert_eq!(actual, expected, "{context}");
}

#[test]
fn excel_pack_matches_golden_classification() {
    let golden = golden();
    let pack = excel_pack();
    assert_eq!(pack.units.len(), 58);
    let by_seq = units_by_seq(&pack);
    assert_eq!(by_seq.len(), 58);
    let expected_rows = golden["excel_rows"].as_array().expect("excel_rows");
    assert_eq!(expected_rows.len(), 58);
    for expected in expected_rows {
        let seq = expected["seq"].as_i64().expect("seq");
        let unit = by_seq
            .get(&seq)
            .unwrap_or_else(|| panic!("missing seq {seq}"));
        assert_eq!(
            unit.title,
            expected["title"].as_str().unwrap(),
            "seq {seq} title"
        );
        assert_eq!(
            unit.kind,
            expected["kind"].as_str().unwrap(),
            "seq {seq} kind"
        );
        assert_eq!(
            unit.application_mode,
            expected["application_mode"].as_str().unwrap(),
            "seq {seq} application_mode"
        );
        assert_eq!(
            unit.template_mode,
            expected["template_mode"].as_str().unwrap(),
            "seq {seq} template_mode"
        );
        assert_eq!(
            unit.intent,
            expected["intent"].as_str().unwrap(),
            "seq {seq} intent"
        );
        assert_eq!(
            unit.layer,
            expected["layer"].as_str().unwrap(),
            "seq {seq} layer"
        );
        assert_eq!(
            unit.priority,
            expected["priority"].as_i64().unwrap() as i32,
            "seq {seq} priority"
        );
        let source = unit
            .source
            .as_ref()
            .unwrap_or_else(|| panic!("seq {seq} source"));
        assert!(
            source.location.starts_with("Sheet1!"),
            "seq {seq} source location"
        );
        if unit.application_mode == "reference_only" {
            assert_eq!(unit.kind, "procedure", "seq {seq}");
            assert!(unit.intent.is_empty(), "seq {seq}");
            assert!(unit.notes.contains("仅管理与审核参考"), "seq {seq}");
        } else {
            assert!(!unit.intent.is_empty(), "seq {seq}");
        }
        if unit.kind == "template" {
            assert!(unit.content.trim().starts_with("亲亲"), "seq {seq}");
        }
    }
}

#[test]
fn excel_pack_matches_structured_extraction_cases() {
    let golden = golden();
    let by_seq = units_by_seq(&excel_pack());
    let cases = golden["structured_extraction"]
        .as_array()
        .expect("structured_extraction");
    assert!(cases.len() >= 30);
    for case in cases {
        let seq = case["seq"].as_i64().expect("seq");
        let unit = by_seq
            .get(&seq)
            .unwrap_or_else(|| panic!("missing seq {seq}"));
        if let Some(params) = case.get("params").and_then(Value::as_object) {
            for (key, expected) in params {
                let actual = unit.params.get(key).unwrap_or(&Value::Null);
                assert_json_matches(actual, expected, &format!("seq {seq} param {key}"));
            }
        }
        if let Some(params) = case.get("params_contains").and_then(Value::as_object) {
            for (key, expected) in params {
                let actual = unit
                    .params
                    .get(key)
                    .map(|value| value.to_string())
                    .unwrap_or_default();
                let needle = expected.as_str().unwrap_or_default();
                assert!(
                    actual.contains(needle),
                    "seq {seq} param {key} contains {needle}: {actual}"
                );
            }
        }
        if let Some(params) = case.get("params_not_contains").and_then(Value::as_object) {
            for (key, forbidden) in params {
                let actual = unit
                    .params
                    .get(key)
                    .map(|value| value.to_string())
                    .unwrap_or_default();
                let needle = forbidden.as_str().unwrap_or_default();
                assert!(
                    !actual.contains(needle),
                    "seq {seq} param {key} must not contain {needle}"
                );
            }
        }
        if let Some(items) = case.get("content_contains").and_then(Value::as_array) {
            for item in items {
                let text = item.as_str().unwrap();
                assert!(
                    unit.content.contains(text),
                    "seq {seq} content contains {text}"
                );
            }
        }
        if let Some(items) = case.get("constraints_contains").and_then(Value::as_array) {
            for item in items {
                let text = item.as_str().unwrap();
                assert!(
                    unit.constraints
                        .iter()
                        .any(|constraint| constraint.contains(text)),
                    "seq {seq} constraints contains {text}"
                );
            }
        }
        if let Some(items) = case.get("risk_flags_contains").and_then(Value::as_array) {
            for item in items {
                let flag = item.as_str().unwrap();
                assert!(
                    unit.risk_flags.iter().any(|item| item == flag),
                    "seq {seq} risk {flag}"
                );
            }
        }
        if let Some(mode) = case.get("template_mode").and_then(Value::as_str) {
            assert_eq!(unit.template_mode, mode, "seq {seq} template_mode");
        }
        if let Some(expected_counts) = case.get("slot_map_counts").and_then(Value::as_object) {
            let slot_map = unit
                .params
                .get("slot_map")
                .and_then(Value::as_array)
                .cloned()
                .unwrap_or_default();
            let mut counts: HashMap<String, usize> = HashMap::new();
            for slot in slot_map {
                let token = slot["token"].as_str().unwrap_or_default().to_string();
                *counts.entry(token).or_insert(0) += 1;
            }
            for (token, expected) in expected_counts {
                assert_eq!(
                    counts.get(token).copied().unwrap_or(0),
                    expected.as_u64().unwrap() as usize,
                    "seq {seq} slot count {token}"
                );
            }
        }
        if case.get("slot_map_occurrences").and_then(Value::as_bool) == Some(true) {
            let slot_map = unit
                .params
                .get("slot_map")
                .and_then(Value::as_array)
                .unwrap();
            let mut seen: HashMap<String, Vec<u64>> = HashMap::new();
            for slot in slot_map {
                let token = slot["token"].as_str().unwrap().to_string();
                let occurrence = slot["occurrence"].as_u64().unwrap();
                assert!(slot["meaning"]
                    .as_str()
                    .is_some_and(|value| !value.is_empty()));
                assert!(slot["param_key"]
                    .as_str()
                    .is_some_and(|value| !value.is_empty()));
                seen.entry(token).or_default().push(occurrence);
            }
            for (token, occurrences) in seen {
                let expected: Vec<u64> = (1..=occurrences.len() as u64).collect();
                assert_eq!(occurrences, expected, "seq {seq} occurrences {token}");
            }
        }
    }
}

#[test]
fn golden_retrieval_cases() {
    let golden = golden();
    let excel_units = excel_pack().published_units();
    let builtin_units = builtin_pack().published_units();
    let by_title: HashMap<String, KnowledgeUnit> = excel_units
        .iter()
        .chain(builtin_units.iter())
        .map(|unit| (unit.title.clone(), unit.clone()))
        .collect();
    let cases = golden["retrieval_cases"]
        .as_array()
        .expect("retrieval_cases");
    assert_eq!(cases.len(), 104);
    let mut failures = Vec::new();
    for case in cases {
        let id = case["id"].as_str().unwrap();
        let corpus = case["corpus"].as_str().unwrap();
        let query = case["query"].as_str().unwrap();
        let expected_title = case["expected_title"].as_str().unwrap();
        let top_k = case["top_k"].as_u64().unwrap() as usize;
        let allow_return = case["allow_return"].as_bool().unwrap_or(false);
        let units = if corpus == "excel" {
            &excel_units
        } else {
            &builtin_units
        };
        let hits = retrieve(query, units, top_k.max(5), allow_return, None, 2.0);
        let target = by_title
            .get(expected_title)
            .unwrap_or_else(|| panic!("{id}: missing title"));
        let Some(rank) = hits
            .iter()
            .position(|unit| unit.knowledge_id == target.knowledge_id)
        else {
            let titles: Vec<&str> = hits.iter().map(|unit| unit.title.as_str()).collect();
            failures.push(format!(
                "{id}: missing {expected_title} for {query:?}; got {titles:?}"
            ));
            continue;
        };
        if rank + 1 > top_k {
            let titles: Vec<&str> = hits
                .iter()
                .take(5)
                .map(|unit| unit.title.as_str())
                .collect();
            failures.push(format!(
                "{id}: rank {} > {top_k} for {query:?}; got {titles:?}",
                rank + 1
            ));
        }
        if let Some(expected_intent) = case.get("expected_intent").and_then(Value::as_str) {
            let top_intents: HashSet<&str> = hits
                .iter()
                .take(top_k)
                .map(|unit| unit.intent.as_str())
                .collect();
            if !top_intents.contains(expected_intent) {
                failures.push(format!(
                    "{id}: intent {expected_intent} missing from top {top_k}"
                ));
            }
        }
        if !allow_return {
            assert!(
                hits.iter().all(|unit| !unit.requires_return_unlock()),
                "{id}: locked return leaked"
            );
        }
        assert!(
            hits.iter()
                .all(|unit| unit.is_published() && unit.is_contextual()),
            "{id}: non-runtime hit"
        );
    }
    assert!(failures.is_empty(), "{}", failures.join("\n"));
}

#[test]
fn always_on_policy_and_scope_filtering() {
    let excel_units = excel_pack().published_units();
    let builtin_units = builtin_pack().published_units();
    let always = select_always_on(&excel_units, 24, None, &[]);
    assert_eq!(always.len(), 12);
    let titles: HashSet<&str> = always.iter().map(|unit| unit.title.as_str()).collect();
    for expected in [
        "黑名单话术",
        "补偿金额权限",
        "金额分档参考",
        "话术格式",
        "底线原则",
        "方案梯度",
        "不提前抛出退货",
        "不私自承诺补偿金额",
        "不承诺平台规则以外服务",
        "不编造物流位置和发货信息",
        "不使用易被判虚假宣传的话术",
        "不与客户对线吵架",
    ] {
        assert!(titles.contains(expected), "missing always_on {expected}");
    }
    assert!(always
        .iter()
        .all(|unit| unit.application_mode == "always_on" && unit.status == "published"));
    let blacklist = always
        .iter()
        .find(|unit| !unit.param_str_list("forbidden_phrases").is_empty())
        .expect("blacklist");
    assert_eq!(
        blacklist.param_str_list("forbidden_phrases"),
        vec!["发货前给您确认过实拍的".to_string()]
    );
    assert_eq!(
        blacklist.param_str("preferred_alternative"),
        Some("按您当时选的款式给您安排")
    );
    let amount = always
        .iter()
        .find(|unit| unit.params.get("ladder").is_some())
        .expect("ladder");
    assert_eq!(
        amount.param_i64_list("ladder"),
        Some(vec![25, 50, 100, 200, 300, 500, 600])
    );
    let bands = always
        .iter()
        .find(|unit| unit.params.get("intent_bands").is_some())
        .expect("bands");
    let parsed = bands
        .param_intent_bands("intent_bands")
        .expect("bands parse");
    assert_eq!(parsed.get("damage_minor"), Some(&[25, 50]));
    assert_eq!(parsed.get("material_dispute"), Some(&[200, 500]));
    let style = always
        .iter()
        .find(|unit| unit.kind == "style_guide")
        .expect("style");
    assert_eq!(style.param_i64("max_chars"), Some(200));

    let mixed_units: Vec<KnowledgeUnit> = excel_units
        .iter()
        .chain(builtin_units.iter())
        .cloned()
        .collect();
    let mixed = select_always_on(&mixed_units, 24, None, &[]);
    assert_eq!(mixed.len(), 14);
    let mixed_titles: HashSet<&str> = mixed.iter().map(|unit| unit.title.as_str()).collect();
    assert!(mixed_titles.contains("售后回复要先安抚并承担责任"));
    assert!(mixed_titles.contains("避免机械和无依据的售后话术"));
    assert_eq!(select_always_on(&mixed, 3, None, &[]).len(), 3);

    let style = excel_units
        .iter()
        .find(|unit| unit.kind == "style_guide")
        .expect("style")
        .clone();
    let mut scoped = style.clone();
    scoped.knowledge_id = "kn_scope_shop".to_string();
    scoped.content = "店铺A专用回复风格：先确认订单事实，再给出处理方案。".to_string();
    scoped.shop_ids = vec!["shop-A".to_string()];
    scoped.product_ids = vec!["sku-bed".to_string()];
    let mut units = excel_units.clone();
    units.push(scoped);
    let shop_a = select_always_on(&units, 24, Some("shop-A"), &["sku-bed".to_string()]);
    assert!(shop_a
        .iter()
        .any(|unit| unit.knowledge_id == "kn_scope_shop"));
    let shop_b = select_always_on(&units, 24, Some("shop-B"), &["sku-bed".to_string()]);
    assert!(!shop_b
        .iter()
        .any(|unit| unit.knowledge_id == "kn_scope_shop"));
    let other_product = select_always_on(&units, 24, Some("shop-A"), &["sku-chair".to_string()]);
    assert!(!other_product
        .iter()
        .any(|unit| unit.knowledge_id == "kn_scope_shop"));
    let no_product = select_always_on(&units, 24, Some("shop-A"), &[]);
    assert!(!no_product
        .iter()
        .any(|unit| unit.knowledge_id == "kn_scope_shop"));
}

#[test]
fn exclusions_evidence_projection_and_followup_query() {
    let excel_units = excel_pack().published_units();
    let reference_titles: HashSet<&str> = excel_units
        .iter()
        .filter(|unit| unit.application_mode == "reference_only")
        .map(|unit| unit.title.as_str())
        .collect();
    assert_eq!(reference_titles.len(), 10);
    for query in [
        "① 识别诉求",
        "执行流程",
        "完整处理顺序",
        "使用方式",
        "补偿到上限 退货兜底",
    ] {
        let hits = retrieve(query, &excel_units, 10, false, None, 2.0);
        assert!(hits
            .iter()
            .all(|unit| unit.application_mode != "reference_only"));
        assert!(hits
            .iter()
            .all(|unit| !reference_titles.contains(unit.title.as_str())));
    }
    let locked_title = "第四步：兜底退货（最后方案）";
    let default_hits = retrieve(
        "补偿到上限 客户仍不接受 退货兜底",
        &excel_units,
        10,
        false,
        None,
        2.0,
    );
    assert!(!default_hits.iter().any(|unit| unit.title == locked_title));
    let unlocked_hits = retrieve(
        "补偿到上限 客户仍不接受 退货兜底",
        &excel_units,
        10,
        true,
        None,
        2.0,
    );
    assert!(unlocked_hits.iter().any(|unit| unit.title == locked_title));
    let target = excel_units
        .iter()
        .find(|unit| unit.title == "轻度破损-修复安抚")
        .expect("damage template");
    for status in ["draft", "archived"] {
        let changed: Vec<KnowledgeUnit> = excel_units
            .iter()
            .map(|unit| {
                if unit.knowledge_id == target.knowledge_id {
                    let mut copy = unit.clone();
                    copy.status = status.to_string();
                    copy
                } else {
                    unit.clone()
                }
            })
            .collect();
        let hits = retrieve("收到床有小划痕 掉漆了", &changed, 10, false, None, 2.0);
        assert!(!hits
            .iter()
            .any(|unit| unit.knowledge_id == target.knowledge_id));
    }

    let by_title: HashMap<&str, &KnowledgeUnit> = excel_units
        .iter()
        .map(|unit| (unit.title.as_str(), unit))
        .collect();
    let route = &knowledge_evidence(&[by_title["物流时效-标准版"].clone()])[0];
    assert_eq!(route.kind, "template");
    assert_eq!(route.template_mode, "slot_fill");
    assert_eq!(route.intent, "logistics_delay");
    assert!(!route.constraints.is_empty());
    assert_eq!(
        route.risk_flags,
        vec![
            "requires_verified_slot".to_string(),
            "action_evidence_required".to_string()
        ]
    );
    let slots = route.slot_map.as_ref().expect("slot_map");
    assert_eq!(slots.len(), 4);
    let tokens: Vec<&str> = slots.iter().map(|slot| slot.token.as_str()).collect();
    assert_eq!(tokens, vec!["XX市", "XX市", "XX市", "XX县"]);
    assert!(slots.iter().all(|slot| !slot.meaning.is_empty()));
    let risky = &knowledge_evidence(&[by_title["板材工艺科普"].clone()])[0];
    assert!(risky
        .risk_flags
        .iter()
        .any(|flag| flag == "high_risk_claim"));
    let step = &knowledge_evidence(&[by_title["第一步：小额试探"].clone()])[0];
    assert_eq!(step.variables, vec!["XX元".to_string()]);
    assert_eq!(step.slot_map.as_ref().unwrap()[0].token, "XX元");

    let history = vec![
        HistoryTurn {
            message_id: Some("m1".to_string()),
            actor_type: "customer".to_string(),
            text: "床头有划痕掉漆了".to_string(),
            occurred_at: None,
        },
        HistoryTurn {
            message_id: Some("m2".to_string()),
            actor_type: "operator".to_string(),
            text: "亲亲 我帮您核实一下".to_string(),
            occurred_at: None,
        },
    ];
    let facts = vec![serde_json::json!({
        "kind": "order",
        "items": [{"title": "榫卯实木床"}]
    })];
    let query = retrieval_query("那退货呢", &history, &facts);
    assert!(query.contains("那退货呢"));
    assert!(query.contains("床头有划痕掉漆了"));
    assert!(query.contains("榫卯实木床"));
    assert!(!query.contains("亲亲 我帮您核实一下"));
    let standalone = retrieval_query("你们这边能开专票吗，抬头怎么填", &history, &facts);
    assert!(standalone.contains("你们这边能开专票吗，抬头怎么填"));
    assert!(standalone.contains("榫卯实木床"));
    assert!(!standalone.contains("床头有划痕掉漆了"));
}

#[test]
fn policy_pack_and_kernel_authorization_and_guardrails() {
    let excel_units = excel_pack().published_units();
    let policy = PolicyPack::from_units(&excel_units);
    assert_eq!(policy.ladder, vec![25, 50, 100, 200, 300, 500, 600]);
    assert_eq!(policy.intent_bands.get("damage_minor"), Some(&[25, 50]));
    assert_eq!(
        policy.intent_bands.get("material_dispute"),
        Some(&[200, 500])
    );
    assert_eq!(policy.max_chars, 200);
    assert_eq!(
        policy.forbidden_phrases,
        vec!["发货前给您确认过实拍的".to_string()]
    );
    assert_eq!(policy.preferred_alternative, "按您当时选的款式给您安排");
    assert!(policy.forbid_amount_fabrication);

    let damage_template = excel_units
        .iter()
        .find(|unit| unit.title == "轻度破损-修复安抚")
        .expect("template");
    let proposal = LlmProposal {
        understanding: Understanding {
            scenario: "damage_minor".to_string(),
            intent: "damage_minor".to_string(),
            confidence: 0.9,
            ..Understanding::default()
        },
        proposed_action: Action::Answer,
        evidence_ids: vec![damage_template.knowledge_id.clone()],
        draft: Some("亲亲 非常抱歉给您添麻烦了🙏 这个小划痕可以用修复膏处理 这边给您补偿XX元 您看可以接受吗".to_string()),
        risk_flags: Vec::new(),
    };
    let plan = authorize(
        "收到床有小划痕 掉漆了",
        &proposal,
        &excel_units,
        &policy,
        &PriorState::default(),
    );
    assert_eq!(plan.action, Action::Answer);
    assert_eq!(plan.step, 1);
    assert_eq!(plan.band, [25, 50]);
    assert!(!plan.return_unlocked);
    assert_eq!(
        plan.evidence_ids,
        vec![damage_template.knowledge_id.clone()]
    );
    assert!(plan
        .constraints
        .iter()
        .any(|constraint| constraint.contains("小额补偿")));

    let return_proposal = LlmProposal {
        understanding: Understanding {
            scenario: "return_refund".to_string(),
            intent: "return_refund".to_string(),
            confidence: 0.9,
            ..Understanding::default()
        },
        proposed_action: Action::Answer,
        evidence_ids: vec![damage_template.knowledge_id.clone()],
        draft: Some("亲亲 这边给您补偿XX元 您看可以吗".to_string()),
        risk_flags: Vec::new(),
    };
    let return_plan = authorize(
        "我要退货",
        &return_proposal,
        &excel_units,
        &policy,
        &PriorState::default(),
    );
    assert!(return_plan.customer_asked_return);
    assert!(!return_plan.return_unlocked);

    let prior = PriorState {
        scenario_intent: "damage_minor".to_string(),
        intent: "compensation_negotiation".to_string(),
        step: 3,
        at_ceiling: true,
        ladder_index: 6,
        rejections: 2,
        return_unlocked: false,
    };
    let unlocked_plan = authorize("还是不行 不接受", &proposal, &excel_units, &policy, &prior);
    assert_eq!(unlocked_plan.step, 4);
    assert!(unlocked_plan.return_unlocked);
    assert_eq!(unlocked_plan.band, [300, 600]);

    let fabricated = verify_draft("亲亲 这边补偿您100元 您看可以吗", &plan, &policy);
    assert!(!fabricated.valid);
    assert!(fabricated
        .reasons
        .iter()
        .any(|reason| reason == "fabricated_amount"));
    let proactive_return = verify_draft("亲亲 这边给您退货处理吧", &plan, &policy);
    assert!(!proactive_return.valid);
    assert!(proactive_return
        .reasons
        .iter()
        .any(|reason| reason == "proactive_return"));
    let internal = verify_draft(
        "场景处理策略（内部给AI的执行指引）：先科普再补偿",
        &plan,
        &policy,
    );
    assert!(!internal.valid);
    assert!(internal
        .reasons
        .iter()
        .any(|reason| reason == "internal_leak"));
    let replaced = verify_draft("亲亲 发货前给您确认过实拍的 您放心", &plan, &policy);
    assert!(replaced.valid);
    assert!(replaced.cleaned.contains("按您当时选的款式给您安排"));
    assert!(replaced
        .signals
        .iter()
        .any(|signal| signal == "GUARDRAIL_PHRASE_REPLACED"));

    let low_confidence = LlmProposal {
        understanding: Understanding {
            scenario: "damage_minor".to_string(),
            intent: "damage_minor".to_string(),
            confidence: 0.1,
            ..Understanding::default()
        },
        ..proposal.clone()
    };
    let low_plan = authorize(
        "收到床有小划痕 掉漆了",
        &low_confidence,
        &excel_units,
        &policy,
        &PriorState::default(),
    );
    assert_eq!(low_plan.action, Action::AskClarification);
    assert_eq!(low_plan.reason, "low_confidence");

    let no_evidence = LlmProposal {
        evidence_ids: Vec::new(),
        ..proposal.clone()
    };
    let no_evidence_plan = authorize(
        "收到床有小划痕 掉漆了",
        &no_evidence,
        &excel_units,
        &policy,
        &PriorState::default(),
    );
    assert_eq!(no_evidence_plan.action, Action::EscalateHuman);
    assert_eq!(no_evidence_plan.reason, "evidence_insufficient");
}
