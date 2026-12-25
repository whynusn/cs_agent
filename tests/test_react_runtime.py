"""Bounded ReAct runtime: autonomous tool loop, hooks, and safety fallbacks."""

from __future__ import annotations

import asyncio
import json
from datetime import UTC, datetime
from uuid import uuid4

from cs_agent.decision.graph import create_decision_service
from cs_agent.decision.react import ReactDecisionService, _parse_action
from cs_agent.llm.gateway import LLMGateway
from cs_agent.schemas import DecisionRequest, KnowledgeUnit, PlatformEvent
from cs_agent.storage.sqlite import SQLiteStore


class _ScriptedGateway:
    """Return one scripted model message per ReAct turn and record prompts."""

    def __init__(self, replies: list[str]) -> None:
        self.replies = list(replies)
        self.prompts: list[str] = []
        self.last_model_name = "scripted-react"

    async def complete_with_legacy_fallback(self, *, system: str, user: str, **kwargs):
        self.prompts.append(system + "\n" + user)
        return self.replies.pop(0)


def _knowledge(marker: str) -> KnowledgeUnit:
    return KnowledgeUnit(
        knowledge_id=f"kn_react_{uuid4().hex[:12]}",
        tenant_id="default",
        kind="template",
        title=marker,
        trigger=marker,
        content="实在是很不好意思亲亲，这边核实后为您安排处理。",
        notes="测试知识",
        conditions=[],
        constraints=["不要承诺未核实的补偿金额"],
        variables=[],
        risk_flags=[],
        status="published",
        source=None,
        version=1,
        created_at=datetime.now(UTC),
    )


def _request(message: str, *, order_ids: list[str] | None = None) -> DecisionRequest:
    return DecisionRequest(
        platform="manual",
        shop_id="shop-react",
        conversation_id=f"conv-{uuid4().hex}",
        message=message,
        order_ids=order_ids or [],
        history=[{"actor_type": "customer", "text": "之前的咨询"}],
    )


def test_parse_action_tolerates_fences_and_rejects_garbage():
    assert _parse_action('```json\n{"tool": "knowledge_search"}\n```') == {
        "tool": "knowledge_search"
    }
    assert _parse_action("前缀 {\"final_reply\": \"您好\"} 后缀") == {"final_reply": "您好"}
    assert _parse_action("not json at all") is None


def test_react_model_autonomously_calls_knowledge_and_order_tools(tmp_path):
    store = SQLiteStore(tmp_path / "react.sqlite3")
    marker = f"物流延迟-{uuid4().hex[:8]}"
    unit = _knowledge(marker)
    store.add_knowledge(unit)
    store.update_conversation(
        PlatformEvent.model_validate(
            {
                "event_id": f"evt-{uuid4().hex}",
                "platform": "manual",
                "shop_id": "shop-react",
                "operator_account": "agent-react",
                "conversation_id": "conv-react-order",
                "event_type": "order_update",
                "occurred_at": datetime.now(UTC),
                "order_ids": ["ORDER-REACT-1"],
                "payload": {
                    "fact": {
                        "kind": "order",
                        "order_id": "ORDER-REACT-1",
                        "status": "已发货",
                        "observed_at": datetime.now(UTC).isoformat(),
                    }
                },
            }
        )
    )
    gateway = _ScriptedGateway(
        [
            json.dumps({"tool": "knowledge_search", "arguments": {"query": marker}}, ensure_ascii=False),
            json.dumps({"tool": "order_fact_lookup", "arguments": {}}, ensure_ascii=False),
            json.dumps({"final_reply": "亲亲，已经帮您核实，订单已发出，稍后为您跟进。"}, ensure_ascii=False),
        ]
    )
    service = ReactDecisionService(store, gateway=gateway)  # type: ignore[arg-type]
    request = _request(marker, order_ids=["ORDER-REACT-1"])
    request.conversation_id = "conv-react-order"
    request.account_id = "agent-react"

    result = asyncio.run(service.decide(request))

    assert result.generation_status == "llm_grounded"
    assert result.model_name == "scripted-react"
    assert "已发出" in result.reply_draft
    assert unit.knowledge_id in result.evidence_ids
    assert [item["tool"] for item in result.tool_results] == [
        "knowledge_search",
        "order_fact_lookup",
    ]
    assert all(item["status"] == "ok" for item in result.tool_results)
    assert result.tool_results[1]["data"]["source"] == "session_snapshot"
    assert "meter" in gateway.prompts[-1]
    assert result.decision == "present"


def test_react_bad_tool_call_becomes_error_result_and_falls_back(tmp_path, monkeypatch):
    monkeypatch.setenv("CS_AGENT_REACT_MAX_TURNS", "2")
    store = SQLiteStore(tmp_path / "react-bad.sqlite3")
    unit = _knowledge("补偿")
    store.add_knowledge(unit)
    gateway = _ScriptedGateway(
        [
            json.dumps({"tool": "nonexistent_tool", "arguments": {}}, ensure_ascii=False),
            "我无法判断，请稍等",
        ]
    )
    service = ReactDecisionService(store, gateway=gateway)  # type: ignore[arg-type]

    result = asyncio.run(service.decide(_request("能补偿吗")))

    assert result.tool_results[0]["status"] == "error"
    assert "不存在" in result.tool_results[0]["message"]
    assert result.reply_draft
    assert any(signal.code == "LLM_FALLBACK" for signal in result.operator_signals) or result.generation_status == "llm_grounded"


def test_react_enforces_tool_call_budget_and_output_truncation(tmp_path, monkeypatch):
    monkeypatch.setenv("CS_AGENT_REACT_MAX_TOOL_CALLS", "1")
    monkeypatch.setenv("CS_AGENT_REACT_MAX_TOOL_OUTPUT_CHARS", "200")
    store = SQLiteStore(tmp_path / "react-budget.sqlite3")
    unit = _knowledge("超长知识" + "内容" * 100)
    store.add_knowledge(unit)
    gateway = _ScriptedGateway(
        [
            json.dumps({"tool": "knowledge_search", "arguments": {"query": "超长知识"}}, ensure_ascii=False),
            json.dumps({"tool": "order_fact_lookup", "arguments": {}}, ensure_ascii=False),
            json.dumps({"final_reply": "好的，核实后回复您。"}, ensure_ascii=False),
        ]
    )
    service = ReactDecisionService(store, gateway=gateway)  # type: ignore[arg-type]

    result = asyncio.run(service.decide(_request("超长知识")))

    assert result.tool_results[0]["data"].get("_truncated") is True
    assert len(result.tool_results[0]["data"]["preview"]) <= 200
    assert result.tool_results[1]["status"] == "error"
    assert "上限" in result.tool_results[1]["message"]


def test_react_runtime_is_selectable_by_env(tmp_path, monkeypatch):
    monkeypatch.setenv("CS_AGENT_AGENT_RUNTIME", "react")
    store = SQLiteStore(tmp_path / "react-select.sqlite3")
    assert isinstance(create_decision_service(store), ReactDecisionService)
    assert isinstance(LLMGateway.for_store(store), LLMGateway)
