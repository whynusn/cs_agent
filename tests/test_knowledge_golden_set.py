"""Golden extraction and knowledge-injection tests derived from the source Excel
workbook and the built-in service SOP knowledge base.

The fixture is intentionally data-driven: every Excel row has an expected
classification, selected rows assert structured compiler output, and realistic
customer utterances assert retrieval/injection behavior, policy loading, return
locking, scope filtering, evidence projection and prompt-budget trimming.
"""

from __future__ import annotations

import json
from io import BytesIO
from pathlib import Path
from typing import Any

import pytest

from cs_agent.decision.context import (
    fit_prompt_context,
    knowledge_evidence,
    retrieval_query,
)
from cs_agent.decision.hybrid import HybridDecisionService
from cs_agent.decision.sop import build_sop_directive
from cs_agent.knowledge.retrieval import retrieve, select_always_on
from cs_agent.knowledge.service import seed_reply_style_knowledge, seed_service_sop_knowledge
from cs_agent.knowledge.xlsx_import import import_workbook
from cs_agent.schemas import DecisionHistoryItem, KnowledgeUnit
from cs_agent.storage.sqlite import SQLiteStore

ROOT = Path(__file__).resolve().parents[1]
FIXTURE_PATH = ROOT / "tests" / "fixtures" / "knowledge_golden_set.json"


@pytest.fixture(scope="module")
def golden() -> dict[str, Any]:
    return json.loads(FIXTURE_PATH.read_text(encoding="utf-8"))


@pytest.fixture(scope="module")
def excel_units(golden: dict[str, Any]) -> list[KnowledgeUnit]:
    source = ROOT / golden["source_excel"]
    return import_workbook(BytesIO(source.read_bytes()), source.name)


@pytest.fixture(scope="module")
def published_excel(excel_units: list[KnowledgeUnit]) -> list[KnowledgeUnit]:
    return [unit.model_copy(update={"status": "published"}) for unit in excel_units]


@pytest.fixture(scope="module")
def builtin_units(tmp_path_factory: pytest.TempPathFactory) -> list[KnowledgeUnit]:
    store = SQLiteStore(tmp_path_factory.mktemp("golden-builtin") / "knowledge.sqlite3")
    seed_reply_style_knowledge(store)
    seed_service_sop_knowledge(store)
    return store.list_knowledge(tenant_id="default", status="published")


@pytest.fixture(scope="module")
def unit_by_seq(excel_units: list[KnowledgeUnit]) -> dict[int, KnowledgeUnit]:
    return {int(unit.params["source_seq"]): unit for unit in excel_units}


def test_excel_extraction_golden_classification(
    golden: dict[str, Any],
    excel_units: list[KnowledgeUnit],
    unit_by_seq: dict[int, KnowledgeUnit],
) -> None:
    expected_rows = golden["excel_rows"]
    assert len(excel_units) == len(expected_rows) == 58
    assert len({unit.knowledge_id for unit in excel_units}) == 58
    assert len({unit.source_key for unit in excel_units}) == 58

    for expected in expected_rows:
        unit = unit_by_seq[expected["seq"]]
        assert unit.title == expected["title"], expected["seq"]
        assert unit.kind == expected["kind"], expected["seq"]
        assert unit.application_mode == expected["application_mode"], expected["seq"]
        assert unit.template_mode == expected["template_mode"], expected["seq"]
        assert unit.intent == expected["intent"], expected["seq"]
        assert unit.layer == expected["layer"], expected["seq"]
        assert unit.priority == expected["priority"], expected["seq"]
        assert unit.source is not None and unit.source.file_name
        assert unit.source.location.startswith("Sheet1!"), expected["seq"]

        if unit.application_mode == "reference_only":
            assert unit.kind == "procedure"
            assert unit.intent == ""
            assert "仅管理与审核参考" in unit.notes
        else:
            assert unit.intent, expected["seq"]
        if unit.kind == "template":
            assert unit.content.strip().startswith("亲亲"), expected["seq"]


def test_excel_extraction_structured_golden_cases(
    golden: dict[str, Any], unit_by_seq: dict[int, KnowledgeUnit]
) -> None:
    assert len(golden["structured_extraction"]) >= 30
    for case in golden["structured_extraction"]:
        unit = unit_by_seq[case["seq"]]
        for key, expected in (case.get("params") or {}).items():
            assert unit.params.get(key) == expected, (case["seq"], key, unit.params.get(key))
        for key, expected in (case.get("params_contains") or {}).items():
            assert expected in str(unit.params.get(key, "")), (case["seq"], key, unit.params.get(key))
        for key, forbidden in (case.get("params_not_contains") or {}).items():
            assert forbidden not in str(unit.params.get(key, "")), (case["seq"], key, unit.params.get(key))
        for text in case.get("content_contains") or []:
            assert text in unit.content, (case["seq"], text)
        for text in case.get("constraints_contains") or []:
            assert any(text in constraint for constraint in unit.constraints), (case["seq"], text, unit.constraints)
        for flag in case.get("risk_flags_contains") or []:
            assert flag in unit.risk_flags, (case["seq"], flag, unit.risk_flags)
        if "template_mode" in case:
            assert unit.template_mode == case["template_mode"], case["seq"]
        if "slot_map_counts" in case:
            slot_map = unit.params.get("slot_map") or []
            counts: dict[str, int] = {}
            for slot in slot_map:
                counts[slot["token"]] = counts.get(slot["token"], 0) + 1
            assert counts == case["slot_map_counts"], (case["seq"], counts)
        if case.get("slot_map_occurrences"):
            slot_map = unit.params.get("slot_map") or []
            occurrences: dict[str, list[int]] = {}
            for slot in slot_map:
                occurrences.setdefault(slot["token"], []).append(slot["occurrence"])
            for token, seen in occurrences.items():
                assert seen == list(range(1, len(seen) + 1)), (case["seq"], token, seen)
            assert all(slot.get("meaning") and slot.get("param_key") for slot in slot_map), case["seq"]


def test_excel_compiler_is_stable_across_reimports(golden: dict[str, Any], excel_units: list[KnowledgeUnit]) -> None:
    source = ROOT / golden["source_excel"]
    first = import_workbook(BytesIO(source.read_bytes()), source.name)
    second = import_workbook(BytesIO(source.read_bytes()), source.name)
    assert [(u.knowledge_id, u.source_key, u.version) for u in first] == [
        (u.knowledge_id, u.source_key, u.version) for u in second
    ]
    assert all(unit.version == 1 and unit.status == "draft" for unit in first)
    assert len(excel_units) == 58


def test_builtin_seed_knowledge_golden_contract(builtin_units: list[KnowledgeUnit]) -> None:
    assert len(builtin_units) == 12
    sops = [unit for unit in builtin_units if "builtin:sop-" in (unit.source_key or "")]
    assert len(sops) == 8
    for unit in sops:
        assert unit.constraints, unit.knowledge_id
        assert "不得" in " ".join(unit.constraints), unit.knowledge_id
        assert unit.application_mode == "contextual"
        assert unit.status == "published"
    risky = {unit.knowledge_id for unit in sops if unit.risk_flags}
    assert "kn_builtin_sop_compensation_v1" in risky
    assert "kn_builtin_sop_return_refund_v1" in risky
    always = select_always_on(builtin_units)
    assert {unit.title for unit in always} == {"售后回复要先安抚并承担责任", "避免机械和无依据的售后话术"}


def test_golden_retrieval_cases(
    golden: dict[str, Any],
    published_excel: list[KnowledgeUnit],
    builtin_units: list[KnowledgeUnit],
) -> None:
    by_title = {unit.title: unit for unit in [*published_excel, *builtin_units]}
    failures: list[str] = []
    for case in golden["retrieval_cases"]:
        units = published_excel if case["corpus"] == "excel" else builtin_units
        hits = retrieve(
            case["query"],
            units,
            limit=max(5, int(case["top_k"])),
            allow_return=bool(case.get("allow_return")),
        )
        target = by_title[case["expected_title"]]
        ranked_ids = [unit.knowledge_id for unit in hits]
        if target.knowledge_id not in ranked_ids:
            failures.append(f"{case['id']}: missing {case['expected_title']} for {case['query']!r}; got {[u.title for u in hits]}")
            continue
        rank = ranked_ids.index(target.knowledge_id) + 1
        if rank > int(case["top_k"]):
            failures.append(
                f"{case['id']}: rank {rank} > {case['top_k']} for {case['query']!r}; got {[u.title for u in hits[:5]]}"
            )
        expected_intent = case.get("expected_intent")
        if expected_intent and expected_intent not in {unit.intent for unit in hits[: int(case["top_k"])]}:
            failures.append(f"{case['id']}: intent {expected_intent} missing from top {case['top_k']}")
        if not case.get("allow_return"):
            assert all(not unit.params.get("requires_return_unlock") for unit in hits), case["id"]
        assert all(unit.status == "published" and unit.application_mode == "contextual" for unit in hits), case["id"]
        assert all(unit.application_mode != "reference_only" for unit in hits), case["id"]
    assert not failures, "\n".join(failures)


def test_always_on_policy_injection_and_deduplication(published_excel: list[KnowledgeUnit], builtin_units: list[KnowledgeUnit]) -> None:
    always = select_always_on(published_excel, max_items=24)
    assert len(always) == 12
    titles = {unit.title for unit in always}
    assert {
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
    } <= titles
    assert all(unit.application_mode == "always_on" and unit.status == "published" for unit in always)
    blacklist = next(unit for unit in always if unit.params.get("forbidden_phrases"))
    assert blacklist.params["forbidden_phrases"] == ["发货前给您确认过实拍的"]
    assert blacklist.params["preferred_alternative"] == "按您当时选的款式给您安排"
    amount = next(unit for unit in always if unit.params.get("ladder"))
    assert amount.params["ladder"] == [25, 50, 100, 200, 300, 500, 600]
    bands = next(unit for unit in always if unit.params.get("intent_bands"))
    assert bands.params["intent_bands"]["damage_minor"] == [25, 50]
    assert bands.params["intent_bands"]["material_dispute"] == [200, 500]
    style = next(unit for unit in always if unit.kind == "style_guide")
    assert style.params["max_chars"] == 200
    mixed = select_always_on([*published_excel, *builtin_units], max_items=24)
    assert len(mixed) == 14
    assert {"售后回复要先安抚并承担责任", "避免机械和无依据的售后话术"} <= {unit.title for unit in mixed}
    assert len(select_always_on(mixed, max_items=3)) == 3


def test_always_on_scope_filtering(published_excel: list[KnowledgeUnit]) -> None:
    scoped = next(unit for unit in published_excel if unit.kind == "style_guide").model_copy(
        update={
            "knowledge_id": "kn_scope_shop",
            "content": "店铺A专用回复风格：先确认订单事实，再给出处理方案。",
            "shop_ids": ["shop-A"],
            "product_ids": ["sku-bed"],
        }
    )
    units = [*published_excel, scoped]
    assert "kn_scope_shop" in {u.knowledge_id for u in select_always_on(units, shop_id="shop-A", product_ids=["sku-bed"])}
    assert "kn_scope_shop" not in {u.knowledge_id for u in select_always_on(units, shop_id="shop-B", product_ids=["sku-bed"])}
    assert "kn_scope_shop" not in {u.knowledge_id for u in select_always_on(units, shop_id="shop-A", product_ids=["sku-chair"])}
    assert "kn_scope_shop" not in {u.knowledge_id for u in select_always_on(units, shop_id="shop-A", product_ids=[])}


def test_retrieval_excludes_non_runtime_and_locked_return_knowledge(published_excel: list[KnowledgeUnit]) -> None:
    reference_titles = {unit.title for unit in published_excel if unit.application_mode == "reference_only"}
    assert len(reference_titles) == 10
    for query in ("① 识别诉求", "执行流程", "完整处理顺序", "使用方式", "补偿到上限 退货兜底"):
        hits = retrieve(query, published_excel, limit=10)
        assert all(unit.title not in reference_titles for unit in hits), query
        assert all(unit.application_mode != "reference_only" for unit in hits), query
    # Locked return fallback is never retrieved unless explicitly unlocked.
    locked_title = "第四步：兜底退货（最后方案）"
    default_hits = retrieve("补偿到上限 客户仍不接受 退货兜底", published_excel, limit=10)
    assert locked_title not in {unit.title for unit in default_hits}
    unlocked_hits = retrieve("补偿到上限 客户仍不接受 退货兜底", published_excel, limit=10, allow_return=True)
    assert locked_title in {unit.title for unit in unlocked_hits}
    # Draft / archived knowledge is never injected even if otherwise matching.
    target = next(unit for unit in published_excel if unit.title == "轻度破损-修复安抚")
    for status in ("draft", "archived"):
        changed = [target.model_copy(update={"status": status}) if unit.knowledge_id == target.knowledge_id else unit for unit in published_excel]
        hits = retrieve("收到床有小划痕 掉漆了", changed, limit=10)
        assert target.knowledge_id not in {unit.knowledge_id for unit in hits}


def test_evidence_projection_and_prompt_budget(published_excel: list[KnowledgeUnit]) -> None:
    by_title = {unit.title: unit for unit in published_excel}
    route = knowledge_evidence([by_title["物流时效-标准版"]])[0]
    assert route["knowledge_id"] == by_title["物流时效-标准版"].knowledge_id
    assert route["kind"] == "template" and route["template_mode"] == "slot_fill"
    assert route["application_mode"] == "contextual" and route["intent"] == "logistics_delay"
    assert route["constraints"]
    assert route["risk_flags"] == ["requires_verified_slot", "action_evidence_required"]
    assert len(route["slot_map"]) == 4
    assert [slot["token"] for slot in route["slot_map"]] == ["XX市", "XX市", "XX市", "XX县"]
    assert all(slot["meaning"] for slot in route["slot_map"])
    risky = knowledge_evidence([by_title["板材工艺科普"]])[0]
    assert "high_risk_claim" in risky["risk_flags"]
    step = knowledge_evidence([by_title["第一步：小额试探"]])[0]
    assert step["variables"] == ["XX元"]
    assert step["slot_map"][0]["token"] == "XX元"

    evidence = knowledge_evidence([by_title[title] for title in (
        "物流时效-标准版", "轻度破损-修复安抚", "重度破损-双方案", "材质争议-温和让步",
        "天然特性-结疤色差", "运费送装-报价", "客户情绪-兜底", "第一步：小额试探",
    )])
    context = {
        "客户最新消息": "床面有小划痕，想了解怎么处理",
        "近期对话": [{"actor_type": "customer", "text": "之前咨询过物流"}],
        "知识证据": evidence,
        "订单与商品事实": {"facts": [{"kind": "order", "status": "已签收"}]},
    }
    original_first = evidence[0]["knowledge_id"]
    trimmed = fit_prompt_context(context, 2500)
    serialized = json.dumps(trimmed, ensure_ascii=False)
    assert len(serialized) <= 2500
    assert trimmed["知识证据"]
    assert trimmed["知识证据"][0]["knowledge_id"] == original_first
    assert len(trimmed["知识证据"]) < len(evidence)


def test_retrieval_query_includes_recent_context_for_short_followup() -> None:
    history = [
        DecisionHistoryItem(
            message_id="m1", actor_type="customer", text="床头有划痕掉漆了", occurred_at="2026-01-01T00:00:00Z"
        ),
        DecisionHistoryItem(
            message_id="m2", actor_type="operator", text="亲亲 我帮您核实一下", occurred_at="2026-01-01T00:00:10Z"
        ),
    ]
    facts = [{"kind": "order", "items": [{"title": "榫卯实木床"}]}]
    query = retrieval_query("那退货呢", history, facts)
    assert "那退货呢" in query
    assert "床头有划痕掉漆了" in query
    assert "榫卯实木床" in query
    assert "亲亲 我帮您核实一下" not in query
    # Long standalone messages still include order product titles but not unrelated history.
    standalone = retrieval_query("你们这边能开专票吗，抬头怎么填", history, facts)
    assert "你们这边能开专票吗，抬头怎么填" in standalone
    assert "榫卯实木床" in standalone


def test_sop_policy_injection_from_excel(golden: dict[str, Any], published_excel: list[KnowledgeUnit], builtin_units: list[KnowledgeUnit]) -> None:
    all_units = [*published_excel, *builtin_units]
    always = select_always_on(all_units, max_items=20)
    params = [unit for unit in all_units if unit.kind == "parameter"]
    for case in golden["policy_injection_cases"]:
        directive = build_sop_directive(case["message"], [], [*always, *params], case["prior_state"])
        for field, expected in case["expected"].items():
            assert getattr(directive, field) == expected, (case["id"], field, getattr(directive, field))
    # Prompt dictionary carries the same constraints deterministically.
    directive = build_sop_directive("收到床有小划痕 掉漆了", [], [*always, *params], {})
    prompt = directive.as_prompt_dict()
    assert prompt["补偿谈判阶段"] == 1
    assert prompt["当前参考金额区间元"] == [25, 50]
    assert prompt["参考阶梯元"] == [25, 50, 100, 200, 300, 500, 600]
    assert "发货前给您确认过实拍的" in prompt["禁止话术"]
    assert prompt["是否允许主动提退货"] is False
    assert "XX元" in prompt["金额书写规则"]


def test_contextual_candidates_and_evidence_selection_inject_only_relevant_knowledge(
    tmp_path: Path, published_excel: list[KnowledgeUnit], builtin_units: list[KnowledgeUnit]
) -> None:
    store = SQLiteStore(tmp_path / "injection.sqlite3")
    for unit in [*published_excel, *builtin_units]:
        store.add_knowledge(unit)
    all_units = store.list_knowledge(tenant_id="default", status="published")
    service = HybridDecisionService(store)
    always = select_always_on(all_units, max_items=20)
    params = [unit for unit in all_units if unit.kind == "parameter"]

    damage = build_sop_directive("边角轻微磕碰怎么处理", [], [*always, *params], {})
    candidates = service._contextual_candidates("边角轻微磕碰怎么处理", all_units, damage)
    assert {"轻度运输破损", "轻度破损-修复安抚", "运输磕碰科普"} <= {unit.title for unit in candidates}
    offers, science, rules = service._select_prompt_evidence(candidates, damage, all_units)
    assert offers[0].title == "轻度破损-修复安抚"
    assert "轻度破损-修复安抚" in {unit.title for unit in offers}
    assert [unit.title for unit in science] == ["运输磕碰科普"]
    assert "轻度运输破损" in {unit.title for unit in rules}
    assert all(unit.intent == "damage_minor" for unit in [*offers, *science] if unit.layer != "builtin_fallback")
    assert "天然特性-结疤色差" not in {unit.title for unit in offers}
    assert "天然特性-气味" not in {unit.title for unit in offers}

    # Customer asks return: retention offers are allowed, but the locked fallback is not.
    asked = build_sop_directive("我要退货", [], [*always, *params], {})
    assert asked.return_unlocked is False and asked.customer_asked_return is True
    asked_candidates = service._contextual_candidates("我要退货", all_units, asked)
    asked_offers, _, _ = service._select_prompt_evidence(asked_candidates, asked, all_units)
    assert "第四步：兜底退货（最后方案）" not in {unit.title for unit in asked_offers}

    # Ceiling rejected twice unlocks the unique return fallback template.
    prior = {
        "scenario_intent": "damage_minor", "intent": "compensation_negotiation", "step": 3,
        "at_ceiling": True, "ladder_index": 6, "rejections": 2, "return_unlocked": False,
    }
    unlocked = build_sop_directive("还是不行 不接受", [], [*always, *params], prior)
    assert unlocked.return_unlocked is True and unlocked.step == 4
    unlocked_candidates = service._contextual_candidates("还是不行 不接受", all_units, unlocked)
    unlocked_offers, _, _ = service._select_prompt_evidence(unlocked_candidates, unlocked, all_units)
    assert unlocked_offers[0].title == "第四步：兜底退货（最后方案）"
    assert all(
        unit.intent in {"damage_minor", "return_refund", "compensation_negotiation"}
        for unit in unlocked_offers
        if unit.layer != "builtin_fallback"
    )
    assert "天然特性-气味" not in {unit.title for unit in unlocked_offers}
