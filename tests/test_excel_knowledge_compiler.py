"""Real Excel (58 rows) compiler, knowledge scope/version governance,
retrieval quality/performance, and Ollama multimodal/NDJSON gateway tests."""

from __future__ import annotations

import asyncio
import json
import time
from collections import Counter
from io import BytesIO
from pathlib import Path

import httpx
import openpyxl
import pytest
from fastapi.testclient import TestClient

from cs_agent.api.deps import get_store
from cs_agent.knowledge.retrieval import retrieve, select_always_on
from cs_agent.knowledge.xlsx_import import import_workbook, summarize_units
from cs_agent.llm.legacy import LLMService, _extract_message_from_body, _to_ollama_messages
from cs_agent.main import app
from cs_agent.storage.sqlite import SQLiteStore

EXCEL_PATH = Path(__file__).resolve().parents[1] / "docs" / "reference" / "样例知识源" / "家具电商售后AI客服规则表.xlsx"


@pytest.fixture
def excel_bytes() -> bytes:
    return EXCEL_PATH.read_bytes()


@pytest.fixture
def isolated_store(tmp_path, monkeypatch):
    store = SQLiteStore(tmp_path / "excel-store.sqlite3")
    monkeypatch.setitem(app.dependency_overrides, get_store, lambda: store)
    yield store
    app.dependency_overrides.pop(get_store, None)


# ---------------------------------------------------------------------------
# 1. Row classification & slot/parameter structure
# ---------------------------------------------------------------------------


def test_real_excel_58_rows_classify_by_nature_and_application_scope(excel_bytes):
    units = import_workbook(BytesIO(excel_bytes), "家具电商售后AI客服规则表.xlsx")
    assert len(units) == 58
    assert len({u.knowledge_id for u in units}) == 58
    assert len({u.source_key for u in units}) == 58

    by_mode = Counter(u.application_mode for u in units)
    assert by_mode == {"contextual": 34, "always_on": 14, "reference_only": 10}

    kinds = Counter(u.kind for u in units)
    assert kinds["template"] == 23
    assert kinds["procedure"] == 10

    tpl_modes = Counter(u.template_mode for u in units if u.kind == "template")
    assert tpl_modes == {"slot_fill": 19, "paraphrase": 4}
    assert all(u.template_mode == "none" for u in units if u.kind != "template")

    # Pure SOP meta-instructions (execution flow 1-7 + usage notes) are reference_only procedures.
    refs = [u for u in units if u.application_mode == "reference_only"]
    assert len(refs) == 10
    assert all(u.kind == "procedure" for u in refs)

    # Global style / bottom-line / amount ladder / blacklist are always_on.
    always = [u for u in units if u.application_mode == "always_on"]
    assert any(u.kind == "style_guide" for u in always)
    assert any("ladder" in u.params for u in always)
    bans = [u for u in always if u.kind == "prohibition"]
    assert bans
    blacklist_bans = [u for u in bans if u.params.get("forbidden_phrases")]
    assert blacklist_bans and all(u.params.get("preferred_alternative") for u in blacklist_bans)
    assert all(len(u.params) > 1 for u in bans)  # every prohibition carries structured params

    # Scenario rules are contextual (local rules), carry internal-strategy note + clean constraints.
    rules = [u for u in units if u.kind == "rule"]
    assert rules and all(u.application_mode == "contextual" for u in rules)
    assert all(u.intent and u.intent != "general" for u in rules)


def test_compensation_steps_split_strategy_from_clean_template_and_return_lock(excel_bytes):
    units = import_workbook(BytesIO(excel_bytes), "家具电商售后AI客服规则表.xlsx")
    steps = {
        int(u.params["step"]): u
        for u in units
        if u.intent == "compensation_negotiation" and u.params.get("step") in {1, 2, 3}
    }
    assert set(steps) == {1, 2, 3}
    for step, unit in steps.items():
        assert unit.kind == "template"
        assert unit.template_mode == "slot_fill"
        assert unit.content.strip().startswith("亲亲"), f"step {step} content must be pure customer copy"
        assert unit.params.get("action_instruction"), f"step {step} must retain internal action strategy in params"
        assert "亲亲" not in unit.params["action_instruction"]

    return_tpl = [u for u in units if u.params.get("requires_return_unlock")]
    assert len(return_tpl) == 1
    assert return_tpl[0].intent == "return_refund"
    assert return_tpl[0].template_mode == "slot_fill"

    # Parameter ladder and intent bands parsed as structured numbers.
    param_unit = next(u for u in units if isinstance(u.params.get("ladder"), list))
    assert len(param_unit.params["ladder"]) >= 5
    assert all(isinstance(x, int) for x in param_unit.params["ladder"])
    band_unit = next(u for u in units if u.params.get("intent_bands"))
    bands = band_unit.params["intent_bands"]
    assert "damage_minor" in bands and "damage_severe" in bands

    # Repeated XX市 slot positions carry distinct positional semantics (slot_map).
    city_units = [u for u in units if u.content.count("XX市") >= 2]
    assert city_units, "expected route template with multiple XX市 slots"
    city_unit = max(city_units, key=lambda u: u.content.count("XX市"))
    slot_map = city_unit.params.get("slot_map") or []
    city_entries = [s for s in slot_map if s.get("token") == "XX市"]
    assert len(city_entries) == city_unit.content.count("XX市")
    assert [s["occurrence"] for s in city_entries] == list(range(1, len(city_entries) + 1))
    assert len({s["param_key"] for s in city_entries}) == len(city_entries)
    assert len({s["meaning"] for s in city_entries[:3]}) == min(3, len(city_entries))


def test_risk_flags_and_summarize_units_clean(excel_bytes):
    units = import_workbook(BytesIO(excel_bytes), "家具电商售后AI客服规则表.xlsx")
    # Blacklist/internal prohibitions are never mislabeled as customer-facing high_risk_claim.
    for unit in units:
        if unit.kind in {"prohibition", "rule", "procedure", "parameter", "style_guide"}:
            assert "high_risk_claim" not in unit.risk_flags
    kind_counts, clarification_count = summarize_units(units)
    assert kind_counts["template"] == 23
    assert clarification_count == 2  # only the 2 science templates with absolute material/odor claims


# ---------------------------------------------------------------------------
# 2. Persistence, version idempotency, update proposals, scopes
# ---------------------------------------------------------------------------


def test_api_import_auto_publish_idempotent_and_update_proposal(excel_bytes, isolated_store: SQLiteStore):
    client = TestClient(app)
    first = client.post(
        "/v1/knowledge/import/xlsx",
        params={"auto_publish": "true"},
        files={"file": ("rules.xlsx", excel_bytes, "application/vnd.openxmlformats-officedocument.spreadsheetml.sheet")},
    )
    assert first.status_code == 200, first.text
    body = first.json()
    assert body["imported_count"] == 58
    assert body["published_count"] == 58

    published_before = isolated_store.list_knowledge(tenant_id="default", status="published")
    assert len(published_before) == 58
    assert all(u.version == 1 for u in published_before)
    assert isolated_store.list_knowledge(tenant_id="default", status="draft") == []

    # Re-import identical workbook -> all skipped, versions stay 1, no proposals.
    second = client.post(
        "/v1/knowledge/import/xlsx",
        params={"auto_publish": "true"},
        files={"file": ("rules.xlsx", excel_bytes, "application/vnd.openxmlformats-officedocument.spreadsheetml.sheet")},
    ).json()
    assert second["skipped_count"] == 58
    assert second["proposal_ids"] == []
    assert second["published_count"] == 0
    assert all(u.version == 1 for u in isolated_store.list_knowledge(tenant_id="default", status="published"))

    # Edit a template cell in Excel and re-import: live published content must NOT be overwritten;
    # an update proposal with expected_version is created instead.
    wb = openpyxl.load_workbook(BytesIO(excel_bytes))
    target_row = None
    for ws in wb.worksheets:
        for r in range(1, ws.max_row + 1):
            v = ws.cell(row=r, column=1).value
            if v is not None and str(v).strip().isdigit():
                target_row = (ws, r)
                break
        if target_row:
            break
    assert target_row is not None
    ws, row_no = target_row
    new_cell_content = "亲亲 这是本次修订后的固定售后话术 XX元，请以新模板为准。"
    ws.cell(row=row_no, column=5).value = new_cell_content
    edited_buf = BytesIO()
    wb.save(edited_buf)

    third = client.post(
        "/v1/knowledge/import/xlsx",
        files={"file": ("rules.xlsx", edited_buf.getvalue(), "application/vnd.openxmlformats-officedocument.spreadsheetml.sheet")},
    ).json()
    assert len(third["proposal_ids"]) == 1
    assert third["updated_count"] == 0  # published rows never silently rewritten

    still_live = isolated_store.find_knowledge_by_source_key("default", isolated_store.list_knowledge(tenant_id="default", status="published")[0].source_key)
    assert new_cell_content not in {u.content for u in isolated_store.list_knowledge(tenant_id="default", status="published")}

    # Approving the proposal updates the live row by exactly +1 version (no double increment).
    pid = third["proposal_ids"][0]
    approved = client.post(f"/v1/knowledge/proposals/{pid}/approve")
    assert approved.status_code == 200, approved.text
    applied_id = approved.json()["applied_knowledge_id"]
    after = isolated_store.get_knowledge(applied_id)
    assert after.status == "published"
    assert after.version == 2
    assert after.content == new_cell_content

    # Editing history is persisted.
    history_resp = client.get(f"/v1/knowledge/{applied_id}/history")
    assert history_resp.status_code == 200
    hist_versions = [item["version"] for item in history_resp.json()["items"]]
    assert 1 in hist_versions and 2 in hist_versions
    _ = still_live


def test_update_proposal_can_clear_fields_and_respects_shop_scope(excel_bytes, isolated_store: SQLiteStore):
    client = TestClient(app)
    created = client.post("/v1/knowledge/proposals", json={
        "operation": "create",
        "kind": "template",
        "title": "作用域测试模板",
        "trigger": "测试作用域",
        "content": "初始内容",
        "constraints": ["旧约束"],
        "notes": "旧备注",
        "shop_ids": ["shop-only"],
        "intent": "damage_minor",
    }).json()
    approved = client.post(f"/v1/knowledge/proposals/{created['proposal_id']}/approve").json()
    kid = approved["applied_knowledge_id"]

    # Explicit empty values clear fields (omitted keys would keep base values).
    upd = client.post("/v1/knowledge/proposals", json={
        "operation": "update",
        "base_knowledge_id": kid,
        "constraints": [],
        "notes": "",
        "expected_version": 1,
    }).json()
    ok = client.post(f"/v1/knowledge/proposals/{upd['proposal_id']}/approve")
    assert ok.status_code == 200, ok.text
    unit = isolated_store.get_knowledge(kid)
    assert unit.constraints == []
    assert unit.notes == ""
    assert unit.version == 2

    # Shop-scoped units only visible for matching shop or unscoped query according to list_knowledge.
    shop_units = [u for u in isolated_store.list_knowledge(status="published", shop_id="shop-only") if u.knowledge_id == kid]
    other_units = [u for u in isolated_store.list_knowledge(status="published", shop_id="shop-other") if u.knowledge_id == kid]
    assert len(shop_units) == 1
    assert other_units == []


def test_import_xlsx_shop_and_product_scope_parameters(excel_bytes, isolated_store: SQLiteStore):
    client = TestClient(app)
    resp = client.post(
        "/v1/knowledge/import/xlsx",
        params={"shop_id": "shop-furniture-1", "product_ids": "sku-bed-1", "auto_publish": "true"},
        files={"file": ("scoped.xlsx", excel_bytes, "application/vnd.openxmlformats-officedocument.spreadsheetml.sheet")},
    )
    assert resp.status_code == 200
    scoped = [u for u in isolated_store.list_knowledge(status="published") if u.shop_ids == ["shop-furniture-1"]]
    assert len(scoped) == 58
    assert all(u.product_ids == ["sku-bed-1"] for u in scoped)


# ---------------------------------------------------------------------------
# 3. Retrieval precision, reference_only exclusion, performance
# ---------------------------------------------------------------------------


def test_retrieval_on_published_excel_hits_intent_and_never_returns_meta_or_locked_return(excel_bytes, isolated_store: SQLiteStore):
    from cs_agent.knowledge.workflow import KnowledgeWorkflowService

    with BytesIO(excel_bytes) as buf:
        units = import_workbook(buf, "家具电商售后AI客服规则表.xlsx")
    wf = KnowledgeWorkflowService(isolated_store)
    for unit in units:
        saved = isolated_store.add_knowledge(unit)
        wf.approve_imported(saved.knowledge_id)
    published = isolated_store.list_knowledge(status="published")

    cases = [
        ("床面轻微划痕掉漆怎么处理", "damage_minor"),
        ("板材都凹坑开裂了破损很严重", "damage_severe"),
        ("你们这是实木的吗还是贴皮板材", "material_dispute"),
        ("有结疤色差是不是质量问题", "natural_traits"),
        ("收到货气味很大担心甲醛", "natural_traits"),
        ("货发十几天了还没到催发货", "logistics_delay"),
        ("现在物流到哪个城市中转了", "logistics_delay"),
        ("少了一包螺丝配件", "missing_parts"),
        ("USB接口怎么充电使用", "product_function"),
        ("床尾结构少一根横档", "product_structure"),
        ("运费多少送到镇上上楼吗", "shipping_fee"),
        ("太生气了耽误结婚用", "emotion_complaint"),
    ]
    for query, expected_intent in cases:
        hits = retrieve(query, published, limit=5)
        assert hits, f"no retrieval hit for {query}"
        assert expected_intent in {u.intent for u in hits}, f"intent miss for {query}: {[u.intent for u in hits]}"
        assert all(u.application_mode == "contextual" for u in hits)
        assert all(u.status == "published" for u in hits)
        assert all(not u.params.get("requires_return_unlock") for u in hits)

    # Even explicit return query does not pull the locked return-fallback template.
    for hits_query in ("我要退货退款", "退货 退款 退掉"):
        for u in retrieve(hits_query, published, limit=8):
            assert not u.params.get("requires_return_unlock")

    # 14 always_on source rows deduplicate to 12 distinct global rules
    # (duplicate blacklist phrase and duplicate return-ban row merged).
    always = select_always_on(published)
    assert len(always) == 12
    assert all(u.application_mode == "always_on" and u.status == "published" for u in always)


def test_retrieval_performance_is_linear_and_cached(excel_bytes, isolated_store: SQLiteStore):
    from cs_agent.knowledge.workflow import KnowledgeWorkflowService

    units = import_workbook(BytesIO(excel_bytes), "家具电商售后AI客服规则表.xlsx")
    wf = KnowledgeWorkflowService(isolated_store)
    for unit in units:
        saved = isolated_store.add_knowledge(unit)
        wf.approve_imported(saved.knowledge_id)
    base = isolated_store.list_knowledge(status="published")

    # Expand pool with synthetic variants to 300 units and warm token cache.
    import datetime as _dt

    big_pool = list(base)
    from cs_agent.schemas import KnowledgeUnit

    for i in range(242):
        u = KnowledgeUnit.model_validate({
            **base[i % len(base)].model_dump(mode="json"),
            "knowledge_id": f"kn_synth_{i}",
            "source_key": None,
            "created_at": _dt.datetime.now(_dt.UTC).isoformat(),
        })
        big_pool.append(u)
    retrieve("预热缓存划痕补偿", big_pool, limit=8)

    times = []
    for i in range(12):
        q = ["床头有划痕掉漆", "物流怎么还没到", "板材有味道结疤"][i % 3]
        t0 = time.perf_counter()
        retrieve(q, big_pool, limit=8)
        times.append((time.perf_counter() - t0) * 1000)
    avg_ms = sum(times) / len(times)
    assert avg_ms < 60.0, f"300-unit retrieval too slow: avg {avg_ms:.2f}ms"


# ---------------------------------------------------------------------------
# 4. Ollama multimodal conversion & NDJSON stream parsing
# ---------------------------------------------------------------------------


def test_ollama_multimodal_and_tool_message_conversion():
    messages = [
        {"role": "system", "content": "系统提示"},
        {
            "role": "user",
            "content": [
                {"type": "text", "text": "看这张图"},
                {"type": "image_url", "image_url": {"url": "data:image/png;base64,QUJD"}},
            ],
        },
        {
            "role": "assistant",
            "content": None,
            "tool_calls": [{"id": "c1", "type": "function", "function": {"name": "lookup", "arguments": '{"sku":"a1"}'}}],
        },
    ]
    converted = _to_ollama_messages(messages)
    assert converted[1]["content"] == "看这张图"
    assert converted[1]["images"] == ["QUJD"]
    assert converted[2]["content"] == ""
    assert converted[2]["tool_calls"][0]["function"]["arguments"] == {"sku": "a1"}

    ollama_body = {
        "message": {
            "role": "assistant",
            "content": "",
            "tool_calls": [{"function": {"name": "lookup", "arguments": {"sku": "b2"}}}],
        }
    }
    parsed = _extract_message_from_body(ollama_body, is_ollama=True)
    assert parsed["tool_calls"][0]["function"]["name"] == "lookup"
    assert parsed["tool_calls"][0]["function"]["arguments"] == {"sku": "b2"}


def test_ollama_ndjson_stream_parses_lines_without_data_prefix(tmp_path, monkeypatch):
    store = SQLiteStore(tmp_path / "ollama.sqlite3")
    store.set_setting("llm.enabled", "true")
    store.set_setting("llm.provider", "ollama")
    store.set_setting("llm.base_url", "http://ollama.test")
    store.set_setting("llm.model", "qwen2.5vl")

    ndjson = "\n".join([
        json.dumps({"message": {"content": "亲亲 "}, "done": False}),
        "",
        json.dumps({"message": {"content": "您好"}, "done": False}),
        json.dumps({"message": {"content": ""}, "done": True}),
    ]) + "\n"

    class _FakeResp:
        def raise_for_status(self):
            return None

        async def aiter_lines(self):
            for line in ndjson.split("\n"):
                yield line

    class _FakeStreamCtx:
        async def __aenter__(self):
            return _FakeResp()

        async def __aexit__(self, *args):
            return None

    class _FakeClient:
        def __init__(self, *args, **kwargs):
            pass

        async def __aenter__(self):
            return self

        async def __aexit__(self, *args):
            return None

        def stream(self, *args, **kwargs):
            return _FakeStreamCtx()

    monkeypatch.setattr(httpx, "AsyncClient", _FakeClient)

    async def collect():
        return [piece async for piece in LLMService(store).stream_complete(system="s", user="u")]

    pieces = asyncio.run(collect())
    assert pieces == ["亲亲 ", "您好"]
