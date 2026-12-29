"""Unified hybrid decision runtime tests: SOP state machine, controlled tools,
multimodal blocks, deterministic guardrails, clean local fallback, scheduler
timeout persistence and summary watermark integrity."""

from __future__ import annotations

import asyncio
import json
from datetime import UTC, datetime
from pathlib import Path
from uuid import uuid4

import pytest

from cs_agent.decision.hybrid import HybridDecisionService, create_decision_service
from cs_agent.decision.scheduler import DecisionScheduler
from cs_agent.decision.sop import build_sop_directive
from cs_agent.decision.summary import get_history_summary, maybe_update_history_summary
from cs_agent.decision.tools import AgentToolRegistry, FunctionTool
from cs_agent.knowledge.workflow import KnowledgeWorkflowService
from cs_agent.knowledge.xlsx_import import import_workbook
from cs_agent.llm.gateway import LLMGateway, NoLLMEndpointAvailable
from cs_agent.schemas import DecisionRequest, KnowledgeUnit
from cs_agent.storage.sqlite import SQLiteStore

EXCEL_PATH = Path(__file__).resolve().parents[1] / "docs" / "reference" / "样例知识源" / "家具电商售后AI客服规则表.xlsx"


def _unit(**kwargs) -> KnowledgeUnit:
    base = {
        "knowledge_id": f"kn_{uuid4().hex[:12]}",
        "tenant_id": "default",
        "kind": "template",
        "title": "测试模板",
        "trigger": "测试",
        "content": "亲亲 我们核实后马上为您处理。",
        "status": "published",
        "created_at": datetime.now(UTC),
        "application_mode": "contextual",
        "template_mode": "paraphrase",
        "intent": "damage_minor",
        "layer": "shop_rule",
        "priority": 60,
    }
    base.update(kwargs)
    return KnowledgeUnit(**base)


class _FakeGateway:
    def __init__(self) -> None:
        self.last_model_name = "fake-hybrid-model"
        self.turn_script: list = []
        self.json_tool_script: list = []
        self.copy_script: list = []
        self.turn_calls: list[dict] = []
        self.json_tool_calls: list[dict] = []
        self.copy_calls: list[dict] = []

    async def complete_turn(self, *, system, messages, tools=None, capability="decision", purpose="tool_turn"):
        self.turn_calls.append({"system": system, "messages": list(messages), "tools": tools})
        if self.turn_script:
            item = self.turn_script.pop(0)
            if isinstance(item, Exception):
                raise item
            return item
        return {
            "content": "DONE",
            "tool_calls": [],
            "wire_message": {"role": "assistant", "content": "DONE"},
            "native_tools": True,
        }

    async def complete_with_legacy_fallback(self, *, system, user, capability="decision", purpose="decision"):
        if purpose == "tool_turn_json":
            self.json_tool_calls.append({"system": system, "user": user})
            script = self.json_tool_script
        else:
            self.copy_calls.append({"system": system, "user": user})
            script = self.copy_script
        if script:
            item = script.pop(0)
            if isinstance(item, Exception):
                raise item
            return item
        return "亲亲 我们核实清楚后马上给您回复。"

    async def stream_with_legacy_fallback(self, *, system, user, capability="decision", purpose="decision"):
        for piece in ("亲亲 ", "流式草稿"):
            yield piece


def _native_tc(name: str, arguments: dict, call_id: str = "call_1") -> dict:
    return {
        "content": "",
        "tool_calls": [
            {"id": call_id, "type": "function", "function": {"name": name, "arguments": json.dumps(arguments)}}
        ],
        "wire_message": {
            "role": "assistant",
            "content": None,
            "tool_calls": [
                {
                    "id": call_id,
                    "type": "function",
                    "function": {"name": name, "arguments": json.dumps(arguments)},
                }
            ],
        },
        "native_tools": True,
    }


# ---------------------------------------------------------------------------
# SOP state machine
# ---------------------------------------------------------------------------


def test_sop_directive_progresses_ladder_and_unlocks_return_only_after_ceiling():
    prohibition = _unit(
        kind="prohibition",
        application_mode="always_on",
        intent="",
        params={"ladder": [25, 50, 100, 200, 300, 500], "intent_bands": {"damage_minor": [25, 50]}},
    )
    first = build_sop_directive("床面有轻微划痕掉漆，怎么处理", [], [prohibition], None)
    assert first.scenario_intent == "damage_minor"
    assert first.step == 1
    assert not first.return_unlocked

    prior = first.state
    seen_return_unlock_step = None
    for round_idx in range(1, 12):
        directive = build_sop_directive("太少了，再加一点补偿", [], [prohibition], prior)
        prior = directive.state
        if directive.return_unlocked:
            seen_return_unlock_step = (round_idx, directive.step)
            break
        assert directive.step != 4
    assert seen_return_unlock_step is not None
    _, step_at_unlock = seen_return_unlock_step
    assert step_at_unlock == 4

    # Once unlocked, a fresh customer turn with return ask is marked as customer-initiated.
    ret = build_sop_directive("别补偿了，我要退货", [], [prohibition], prior)
    assert ret.customer_asked_return is True


def test_negotiation_state_persists_per_session(tmp_path):
    store = SQLiteStore(tmp_path / "sop.sqlite3")
    template = _unit(
        title="小划痕安抚话术",
        trigger="划痕 掉漆 小磕碰",
        content="亲亲 非常抱歉，小划痕我们可以帮您申请修复补偿 XX元，您看可以吗。",
        intent="damage_minor",
        template_mode="slot_fill",
    )
    ret_template = _unit(
        title="退货兜底模板",
        trigger="划痕 掉漆 退货",
        content="亲亲 实在抱歉没能让您满意，这边给您办理退货处理。",
        intent="return_refund",
        params={"requires_return_unlock": True},
    )
    store.add_knowledge(template)
    store.add_knowledge(ret_template)
    store.add_knowledge(_unit(
        kind="parameter",
        title="补偿金额分档",
        content="补偿阶梯 25/50/100/200/300/500",
        trigger="补偿",
        application_mode="always_on",
        intent="",
        params={"ladder": [25, 50, 100, 200, 300, 500], "intent_bands": {"damage_minor": [25, 50]}},
    ))

    service = HybridDecisionService(store)
    request = DecisionRequest(
        platform="manual",
        shop_id="shop-a",
        conversation_id="conv-sop",
        message="床头有划痕掉漆",
        order_ids=[],
    )
    result = asyncio.run(service.decide(request))
    assert ret_template.knowledge_id not in result.evidence_ids
    assert "退货" not in (result.reply_draft or "")
    assert any(s.code == "MANUAL_AMOUNT_REQUIRED" and s.requires_ack for s in result.operator_signals)
    assert result.knowledge_snapshot.startswith("snap_")


# ---------------------------------------------------------------------------
# Controlled tools & multimodal blocks
# ---------------------------------------------------------------------------


def _cost_registry(captured: list[dict]) -> AgentToolRegistry:
    def cost_lookup(context, args):
        captured.append(args or {})
        return {"sku": (args or {}).get("sku"), "cost_cny": 128}

    return AgentToolRegistry([
        FunctionTool(
            name="cost_lookup",
            description="查询商品成本",
            func=cost_lookup,
            parameters={
                "type": "object",
                "properties": {"sku": {"type": "string"}},
                "required": ["sku"],
                "additionalProperties": False,
            },
        )
    ])


def test_native_tool_calls_pass_validated_args_and_copy_prompt_has_no_tool_protocol(tmp_path):
    store = SQLiteStore(tmp_path / "native.sqlite3")
    captured: list[dict] = []
    gateway = _FakeGateway()
    gateway.turn_script = [_native_tc("cost_lookup", {"sku": "bed-1"})]
    gateway.copy_script = ["亲亲 信息我查到了，这边按您的需求为您申请方案。"]

    service = HybridDecisionService(
        store, tool_registry=_cost_registry(captured), llm_gateway=gateway
    )
    result = asyncio.run(service.decide(DecisionRequest(
        platform="manual", shop_id="shop-a", conversation_id="c1", message="这个床头柜多少钱", order_ids=[]
    )))
    assert captured == [{"sku": "bed-1"}]
    assert result.tool_results[0]["tool"] == "cost_lookup"
    assert result.tool_results[0]["data"]["cost_cny"] == 128
    assert result.generation_status == "llm_grounded"
    assert result.reply_draft == "亲亲 信息我查到了，这边按您的需求为您申请方案。"

    # Tool phase saw OpenAI tool schemas; copy phase prompt is pure copywriting JSON.
    assert gateway.turn_calls and gateway.turn_calls[0]["tools"]
    copy_user = gateway.copy_calls[-1]["user"]
    payload = json.loads(copy_user)
    assert payload["工具查询结果"][0]["data"]["cost_cny"] == 128
    assert "call_tool" not in gateway.copy_calls[-1]["system"]


def test_json_fallback_never_treats_prose_as_reply_and_executes_tool(tmp_path):
    store = SQLiteStore(tmp_path / "json-fallback.sqlite3")
    captured: list[dict] = []
    gateway = _FakeGateway()
    gateway.turn_script = [NoLLMEndpointAvailable("endpoint_rejects_tools")]
    gateway.json_tool_script = [
        "我直接给您回复：补偿100元不用查了",  # non-JSON prose must be rejected
        json.dumps({"action": "call_tool", "tool": "cost_lookup", "args": {"sku": "m2"}}),
        '{"action":"done"}',
    ]
    gateway.copy_script = ["亲亲 您的需求我了解，我们核实后按流程为您处理。"]

    service = HybridDecisionService(
        store, tool_registry=_cost_registry(captured), llm_gateway=gateway, max_tool_rounds=4
    )
    result = asyncio.run(service.decide(DecisionRequest(
        platform="manual", shop_id="shop-a", conversation_id="c1", message="床头有划痕怎么办", order_ids=[]
    )))
    assert captured == [{"sku": "m2"}]
    assert result.reply_draft == "亲亲 您的需求我了解，我们核实后按流程为您处理。"
    assert "不用查了" not in (result.reply_draft or "")
    assert len(gateway.json_tool_calls) == 3


def test_tool_args_schema_violation_isolated_and_bounded(tmp_path):
    store = SQLiteStore(tmp_path / "bad-args.sqlite3")
    captured: list[dict] = []
    gateway = _FakeGateway()
    gateway.turn_script = [
        _native_tc("cost_lookup", {"wrong_field": 1}, "c1"),
        _native_tc("cost_lookup", {"sku": "ok"}, "c2"),
        _native_tc("cost_lookup", {"sku": "third"}, "c3"),
    ]
    service = HybridDecisionService(
        store, tool_registry=_cost_registry(captured), llm_gateway=gateway, max_tool_rounds=3, max_tool_calls=2
    )
    result = asyncio.run(service.decide(DecisionRequest(
        platform="manual", shop_id="shop-a", conversation_id="c1", message="价格咨询", order_ids=[]
    )))
    # Invalid args rejected by schema validator (tool func not invoked for it);
    # total executed calls bounded by max_tool_calls=2.
    assert {"sku": "ok"} in captured
    assert len(captured) <= 2
    assert isinstance(result.tool_results, list)


def test_deterministic_snapshot_tools_skip_llm_tool_planning_turn(tmp_path):
    store = SQLiteStore(tmp_path / "prefetch.sqlite3")
    gateway = _FakeGateway()
    gateway.copy_script = ["亲亲 订单已核实，马上为您处理。"]
    marker = f"订单查询-{uuid4().hex}"
    store.add_knowledge(_unit(title=marker, trigger=marker))
    request = DecisionRequest(
        platform="manual",
        shop_id="shop-a",
        conversation_id=f"conv-{uuid4().hex}",
        message=marker,
        order_ids=["order-1"],
    )
    conversation = {
        "conversation_id": request.conversation_id,
        "platform": request.platform,
        "shop_id": request.shop_id,
        "association_status": "confirmed",
        "order_ids": ["order-1"],
        "facts_by_order": {
            "order-1": {"order": {"kind": "order", "order_id": "order-1", "status": "PAID"}}
        },
    }
    store.connection.execute(
        """
        INSERT INTO conversations
            (platform, shop_id, account_id, conversation_id, revision, payload)
        VALUES (?, ?, ?, ?, ?, ?)
        """,
        (
            request.platform,
            request.shop_id,
            "",
            request.conversation_id,
            1,
            json.dumps(conversation, ensure_ascii=False),
        ),
    )
    store.connection.commit()

    result = asyncio.run(HybridDecisionService(store, llm_gateway=gateway).decide(request))
    assert result.tool_results and result.tool_results[0]["tool"] == "order_fact_lookup"
    assert result.tool_results[0]["status"] == "ok"
    assert gateway.turn_calls == []
    assert gateway.copy_calls


def test_multimodal_image_blocks_preserved_in_tool_and_copy_phases(tmp_path, monkeypatch):
    store = SQLiteStore(tmp_path / "vision.sqlite3")
    gateway = _FakeGateway()
    gateway.copy_script = ["亲亲 看到您发的照片了，我们马上为您处理。"]

    async def fake_images(*args, **kwargs):
        return ["data:image/jpeg;base64,AAAABBBB"]

    monkeypatch.setattr("cs_agent.decision.hybrid._load_attachment_images", fake_images)
    service = HybridDecisionService(store, llm_gateway=gateway)
    result = asyncio.run(service.decide(DecisionRequest(
        platform="manual",
        shop_id="shop-a",
        conversation_id="c-vision",
        message="床面破了个洞，照片发您了",
        attachment_ids=["att_1"],
        order_ids=[],
    )))
    assert result.reply_draft == "亲亲 看到您发的照片了，我们马上为您处理。"
    # Copy user content must be multimodal list with text + image_url blocks.
    copy_user = gateway.copy_calls[-1]["user"]
    assert isinstance(copy_user, list)
    assert any(block.get("type") == "image_url" for block in copy_user)


# ---------------------------------------------------------------------------
# Deterministic output guardrails & clean local fallback
# ---------------------------------------------------------------------------


def test_guardrails_replace_blacklist_suppress_early_return_and_block_meta_leak(tmp_path):
    store = SQLiteStore(tmp_path / "guard.sqlite3")
    store.add_knowledge(_unit(
        kind="prohibition",
        title="禁用语黑名单",
        content="绝对不说你自己不看清楚吗",
        trigger="",
        application_mode="always_on",
        intent="",
        params={
            "forbidden_phrases": ["你自己不看清楚吗"],
            "preferred_alternative": "按您当时选的款式给您安排",
        },
    ))
    store.add_knowledge(_unit(content="亲亲 小划痕我们核实后给您申请 XX元 补偿方案，您看好吗。"))
    gateway = _FakeGateway()
    service = HybridDecisionService(store, llm_gateway=gateway)

    # 1. Blacklist phrase replacement.
    gateway.copy_script = ["你自己不看清楚吗，选的就是这款，给您安排 XX元 补偿。"]
    res1 = asyncio.run(service.decide(DecisionRequest(
        platform="manual", shop_id="s", conversation_id="c1", message="床头有划痕", order_ids=[]
    )))
    assert "你自己不看清楚吗" not in (res1.reply_draft or "")
    assert "按您当时选的款式给您安排" in (res1.reply_draft or "")
    assert any(s.code == "GUARDRAIL_PHRASE_REPLACED" and s.requires_ack for s in res1.operator_signals)

    # 2. Early proactive return suppressed.
    gateway.copy_script = ["亲亲 既然您不满意，我们这边给您办理退货处理。"]
    res2 = asyncio.run(service.decide(DecisionRequest(
        platform="manual", shop_id="s", conversation_id="c2", message="床腿有点松动", order_ids=[]
    )))
    assert "办理退货" not in (res2.reply_draft or "")
    assert any(s.code == "GUARDRAIL_RETURN_SUPPRESSED" and s.requires_ack for s in res2.operator_signals)

    # 3. Customer-initiated return is NOT blocked by guardrail.
    gateway.copy_script = ["亲亲 理解您的想法，我先核对订单信息，按平台规则为您确认退货办理流程。"]
    res3 = asyncio.run(service.decide(DecisionRequest(
        platform="manual", shop_id="s", conversation_id="c3", message="我不要了，我要退货", order_ids=[]
    )))
    assert not any(s.code == "GUARDRAIL_RETURN_SUPPRESSED" for s in res3.operator_signals)
    assert "退货" in (res3.reply_draft or "")

    # 4. Internal meta instruction leak replaced by clean fallback.
    gateway.copy_script = ["【本轮SOP】内部给AI的执行指引：先登记不争论，然后给客户 XX元。"]
    res4 = asyncio.run(service.decide(DecisionRequest(
        platform="manual", shop_id="s", conversation_id="c4", message="床垫有味", order_ids=[]
    )))
    assert "内部给AI" not in (res4.reply_draft or "")
    assert "【本轮SOP】" not in (res4.reply_draft or "")
    assert any(s.code == "GUARDRAIL_INTERNAL_LEAK_BLOCKED" and s.requires_ack for s in res4.operator_signals)


def test_reference_only_never_enters_prompt_or_evidence(tmp_path):
    store = SQLiteStore(tmp_path / "ref-only.sqlite3")
    ref = _unit(
        kind="procedure",
        title="执行流程①先登记",
        content="执行流程① 先登记订单号再查物流 不要原样发给客户",
        trigger="物流 发货 登记",
        application_mode="reference_only",
        intent="logistics_delay",
    )
    live = _unit(
        title="物流中转说明模板",
        content="亲亲 大件物流要多站中转，我帮您核实当前节点。",
        trigger="物流 发货",
        intent="logistics_delay",
        template_mode="slot_fill",
    )
    store.add_knowledge(ref)
    store.add_knowledge(live)
    gateway = _FakeGateway()
    service = HybridDecisionService(store, llm_gateway=gateway)
    result = asyncio.run(service.decide(DecisionRequest(
        platform="manual", shop_id="s", conversation_id="c-ref", message="物流怎么还不发货", order_ids=[]
    )))
    assert ref.knowledge_id not in result.evidence_ids
    assert ref.content not in json.dumps(gateway.copy_calls[-1]["user"], ensure_ascii=False)


@pytest.mark.skipif(not EXCEL_PATH.exists(), reason="reference Excel source missing")
def test_real_excel_local_fallback_has_zero_internal_leaks_and_no_unsolicited_return(tmp_path):
    store = SQLiteStore(tmp_path / "excel-pool.sqlite3")
    with EXCEL_PATH.open("rb") as fh:
        units = import_workbook(fh, EXCEL_PATH.name)
    workflow = KnowledgeWorkflowService(store)
    for unit in units:
        saved = store.add_knowledge(unit)
        workflow.approve_imported(saved.knowledge_id)

    service = create_decision_service(store)
    assert isinstance(service, HybridDecisionService)
    queries = [
        "床头板有一条划痕，你们怎么处理",
        "床板凹了一块，掉漆了，太影响美观了",
        "货发出去十几天了还没到，怎么这么久",
        "你们发的床是不是实木的？闻着有味道，甲醛超标怎么办",
        "物流到哪了？现在到哪个城市了",
        "床垫尺寸偏小，睡着不舒服，退了吧先别急着说退货",
        "安装时发现少了一包螺丝和五金件",
        "发过来床头是歪的，缝隙太大对不上孔",
        "你们床尾结构跟详情页不一样，少了一根横档",
        "运费怎么算？送到农村镇上包上楼吗",
        "收到货少了一个床头柜，赠品也没发",
        "少配件还少赠品，太生气了，耽误我结婚用",
        "补偿50元太少了，不接受",
    ]
    internal_markers = [
        "内部给AI", "不要原样发给客户", "给AI的执行指引", "执行流程①",
        "使用方式", "【全局回复风格", "本轮SOP", "不争辩不硬杠", "先登记再",
    ]
    leaks = 0
    early_returns = 0
    for idx, query in enumerate(queries):
        result = asyncio.run(service.decide(DecisionRequest(
            platform="manual",
            shop_id="shop-excel",
            conversation_id=f"conv-excel-{idx}",
            message=query,
            order_ids=[],
        )))
        draft = result.reply_draft or ""
        assert draft.strip()
        if any(marker in draft for marker in internal_markers):
            leaks += 1
        if "退货" in draft and "退货" not in query and "退了吧" not in query:
            early_returns += 1
        for unit in units:
            if unit.application_mode == "reference_only":
                assert unit.knowledge_id not in result.evidence_ids
    assert leaks == 0
    assert early_returns == 0


# ---------------------------------------------------------------------------
# Scheduler timeout persistence & summary watermark integrity
# ---------------------------------------------------------------------------


def _ingest_events(store: SQLiteStore, conversation_id: str, texts: list[str]) -> str:
    for index, text in enumerate(texts):
        now = datetime.now(UTC).isoformat()
        store.ingestion.ingest_standard({
            "schema_version": "1.0",
            "event_id": f"evt-{uuid4().hex[:12]}",
            "message_type": "platform.message.created",
            "producer": "test",
            "producer_instance": "vm-01",
            "trace_id": f"trace-{uuid4().hex[:8]}",
            "occurred_at": now,
            "sent_at": now,
            "sequence": index,
            "idempotency_key": f"hybrid|{conversation_id}|{index}",
            "payload": {
                "platform": "qianniu",
                "shop_id": "shop-t",
                "account_id": "agent-t",
                "conversation_id": conversation_id,
                "actor": {"type": "customer", "id": "buyer-t"},
                "message": {"source_message_id": f"mid-{index}-{uuid4().hex[:6]}", "type": "text", "text": text, "attachments": []},
                "source": {"capture": "test", "confidence": 1.0},
            },
        })
    return store.get_session_by_identity("qianniu", "shop-t", "agent-t", conversation_id)["session_id"]


def test_scheduler_timeout_saves_and_pushes_fallback_with_ack(tmp_path, monkeypatch):
    store = SQLiteStore(tmp_path / "timeout.sqlite3")
    session_id = _ingest_events(store, "conv-timeout", ["床什么时候发货？"])

    class _SlowService:
        async def decide(self, request, **kwargs):
            await asyncio.sleep(5)

    pushes: list[dict] = []

    async def fake_push(store_arg, hub, *, session_id, session_key, decision_id, payload, revision):
        pushes.append({"decision_id": decision_id, "payload": payload, "revision": revision})
        return {"push_id": "push-timeout"}

    monkeypatch.setattr("cs_agent.decision.scheduler.create_and_publish_push", fake_push)
    scheduler = DecisionScheduler(
        store,
        decision_service=_SlowService(),
        hub=object(),
        decision_timeout_ms=60,
    )
    asyncio.run(scheduler.run_now(session_id))
    # run_now returns None; inspect persisted decisions.
    decisions = store.list_decisions(session_id)
    assert len(decisions) == 1
    raw_result = decisions[0]["result"]
    result = json.loads(raw_result) if isinstance(raw_result, str) else raw_result
    assert result["generation_status"] == "local_timeout_fallback"
    assert result["reply_draft"]
    assert any(s["code"] == "LLM_TIMEOUT" and s["requires_ack"] for s in result["operator_signals"])
    assert len(pushes) == 1


def test_summary_batch_never_skips_messages_beyond_80_and_preserves_new_increment(tmp_path, monkeypatch):
    monkeypatch.setenv("CS_AGENT_RAW_HISTORY_MAX_CHARS", "100")
    monkeypatch.setenv("CS_AGENT_SUMMARY_TRIGGER_CHARS", "100")
    store = SQLiteStore(tmp_path / "wm.sqlite3")
    texts = [f"第{index:03d}条客户诉求消息内容较长用于触发溢出窗口" for index in range(200)]
    session_id = _ingest_events(store, "conv-wm", texts)

    async def broken_llm(self, **kwargs):
        raise RuntimeError("offline")

    monkeypatch.setattr(LLMGateway, "complete_with_legacy_fallback", broken_llm)

    async def run():
        first = await maybe_update_history_summary(store, session_id)
        e1 = store.get_session_payload(session_id)["history_summary"]
        assert e1["summarized_count"] == 80  # oldest 80 only, watermark stops at batch[-1]
        rows = store.connection.execute(
            "SELECT event_id, text FROM session_messages WHERE session_id = ? ORDER BY rowid ASC",
            (session_id,),
        ).fetchall()
        watermark_pos = next(i for i, r in enumerate(rows) if r["event_id"] == e1["summarized_event_id"])
        assert watermark_pos == 79
        assert rows[80]["text"].startswith("第080条")  # zero gap after watermark

        # Seed a near-cap summary then verify new increment is preserved at the end.
        long_cached = "旧承诺记录。" * 340  # ~2040 chars
        store.merge_session_payload(session_id, {"history_summary": {"text": long_cached, "summarized_event_id": e1["summarized_event_id"], "summarized_count": 80}})
        second = await maybe_update_history_summary(store, session_id)
        assert second and len(second) <= 2000
        assert "客户诉求：" in second  # newest increment survived instead of [:2000] tail cut
        assert get_history_summary(store, session_id) == second
        assert first is not None

    asyncio.run(run())
