import asyncio
from datetime import UTC, datetime
from uuid import uuid4

from cs_agent.schemas import DecisionRequest, KnowledgeUnit
from cs_agent.services.agent_runtime import (
    LangGraphDecisionService,
    create_decision_service,
)
from cs_agent.services.decision import DecisionService
from cs_agent.services.llm import decision_prompt
from cs_agent.storage.sqlite import SQLiteStore


def _knowledge(marker: str) -> KnowledgeUnit:
    return KnowledgeUnit(
        knowledge_id=f"kn_{uuid4().hex[:16]}",
        tenant_id="default",
        kind="template",
        title=marker,
        trigger=marker,
        content="实在是很不好意思亲亲，给您带来不好的体验了。这边核实后马上为您处理。",
        notes="测试知识",
        conditions=[marker],
        constraints=[],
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
        shop_id="shop-test",
        conversation_id=f"conv-{uuid4().hex}",
        message=message,
        order_ids=order_ids or [],
        history=[
            {"actor_type": "customer", "text": "之前反馈过划痕"},
            {"actor_type": "operator", "text": "好的，我先记录"},
        ],
    )


def test_langgraph_runtime_uses_only_published_knowledge(tmp_path):
    store = SQLiteStore(tmp_path / "agent.sqlite3")
    marker = f"唯一触发词-{uuid4().hex}"
    draft_proposal = _knowledge(marker)
    draft_proposal.status = "draft"
    store.add_knowledge(draft_proposal)
    published = _knowledge(f"已发布-{uuid4().hex}")
    store.add_knowledge(published)

    service = LangGraphDecisionService(store)
    result = asyncio.run(service.decide(_request(marker, order_ids=["order-1"])))

    assert published.knowledge_id in result.evidence_ids
    assert draft_proposal.knowledge_id not in result.evidence_ids
    assert result.generation_status == "local_grounded"
    assert result.reply_draft
    assert len(result.recommended_action) <= 5


def test_langgraph_runtime_emits_graph_stages_and_partial(tmp_path):
    store = SQLiteStore(tmp_path / "stages.sqlite3")
    marker = f"阶段测试-{uuid4().hex}"
    store.add_knowledge(_knowledge(marker))
    stages: list[str] = []
    partials: list[dict[str, object]] = []

    async def on_stage(message: str) -> None:
        stages.append(message)

    async def on_partial(data: dict[str, object]) -> None:
        partials.append(data)

    service = LangGraphDecisionService(store)
    result = asyncio.run(
        service.decide(
            _request(marker, order_ids=["order-1"]),
            on_stage=on_stage,
            on_partial=on_partial,
        )
    )
    assert result.reply_draft
    assert any("会话上下文" in item for item in stages)
    assert any("相关知识" in item for item in stages)
    assert partials and partials[0]["recommended_action"]


def test_langgraph_graph_definition_is_linear_and_complete():
    definition = LangGraphDecisionService.graph_definition()
    names = [item["name"] for item in definition["nodes"]]
    assert names == [
        "load_context",
        "retrieve_knowledge",
        "assess_risk",
        "select_evidence",
        "plan_tools",
        "execute_tools",
        "emit_partial",
        "generate_draft",
        "finalize",
    ]
    assert definition["edges"][0] == ["load_context", "retrieve_knowledge"]
    assert definition["edges"][-1] == ["finalize", "__end__"]
    conditional = definition["conditional_edges"]
    assert {
        "source": "plan_tools",
        "true": "execute_tools",
        "false": "emit_partial",
        "condition": "planned_tools 非空",
    } in conditional


def test_decision_prompt_injects_recent_history_and_tool_results():
    _, user = decision_prompt(
        "当前消息",
        [{"title": "知识", "kind": "template", "content": "内容"}],
        {"order_ids": ["order-1"]},
        history=[{"actor_type": "customer", "text": "历史消息"}],
        tool_results=[{"tool": "product_cost_query", "status": "ok", "data": {"cost": 128.5}}],
    )
    assert "近期对话" in user
    assert "历史消息" in user
    assert "工具结果" in user
    assert "product_cost_query" in user


def test_factory_selects_langgraph_by_default_and_supports_legacy(tmp_path, monkeypatch):
    store = SQLiteStore(tmp_path / "factory.sqlite3")
    monkeypatch.delenv("CS_AGENT_AGENT_RUNTIME", raising=False)
    assert isinstance(create_decision_service(store), LangGraphDecisionService)

    monkeypatch.setenv("CS_AGENT_AGENT_RUNTIME", "legacy")
    assert isinstance(create_decision_service(store), DecisionService)
