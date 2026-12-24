import asyncio
import json
from datetime import UTC, datetime
from uuid import uuid4

from fastapi.testclient import TestClient

from cs_agent.decision.graph import LangGraphDecisionService
from cs_agent.decision.tools import (
    AgentToolRegistry,
    FunctionTool,
    ToolResult,
    build_default_tool_registry,
    default_tool_registry,
)
from cs_agent.main import app
from cs_agent.schemas import DecisionRequest, KnowledgeUnit
from cs_agent.storage.sqlite import SQLiteStore


def _knowledge(marker: str) -> KnowledgeUnit:
    return KnowledgeUnit(
        knowledge_id=f"kn_{uuid4().hex[:16]}",
        kind="template",
        title=marker,
        trigger=marker,
        content="这边核实后会尽快处理。",
        conditions=[marker],
        status="published",
        created_at=datetime.now(UTC),
    )


def _request(marker: str) -> DecisionRequest:
    return DecisionRequest(
        platform="manual",
        shop_id="shop-test",
        conversation_id=f"conv-{uuid4().hex}",
        message=marker,
        order_ids=["order-1"],
        product_ids=["product-1"],
    )


def test_registry_executes_selected_tools_and_isolates_failures(tmp_path):
    async def good(context):
        return {"value": context.message}

    def broken(context):
        raise RuntimeError("boom")

    def not_selected(context):
        raise AssertionError("irrelevant tool should not run")

    registry = AgentToolRegistry(
        [
            FunctionTool(name="good_tool", description="正常工具", func=good),
            FunctionTool(name="bad_tool", description="失败工具", func=broken),
            FunctionTool(
                name="ignored_tool",
                description="不应执行",
                func=not_selected,
                should_run=lambda context: False,
            ),
        ]
    )
    context_message = "测试消息"
    from cs_agent.schemas import DecisionRequest

    context_request = DecisionRequest(
        platform="manual",
        shop_id="shop",
        conversation_id="conv",
        message=context_message,
    )
    from cs_agent.decision.tools import ToolContext

    context = ToolContext(request=context_request, store=SQLiteStore(tmp_path / "registry.sqlite3"))
    results = asyncio.run(registry.execute(context))
    assert [item.tool for item in results] == ["good_tool", "bad_tool"]
    assert results[0].status == "ok"
    assert results[0].data == {"value": context_message}
    assert results[1].status == "error"
    assert "RuntimeError" in (results[1].message or "")


def test_langgraph_graph_executes_registered_tool_and_returns_trace(tmp_path):
    store = SQLiteStore(tmp_path / "tools.sqlite3")
    marker = f"工具触发-{uuid4().hex}"
    store.add_knowledge(_knowledge(marker))

    async def product_cost(context):
        return ToolResult(
            tool="product_cost_query",
            status="ok",
            data={"cost": 128.5, "currency": "CNY", "product_ids": context.product_ids},
        )

    registry = AgentToolRegistry(
        [FunctionTool(name="product_cost_query", description="查询商品成本", func=product_cost)]
    )
    service = LangGraphDecisionService(store, tool_registry=registry)
    result = asyncio.run(service.decide(_request(marker)))

    assert len(result.tool_results) == 1
    assert result.tool_results[0]["tool"] == "product_cost_query"
    assert result.tool_results[0]["status"] == "ok"
    assert result.tool_results[0]["data"]["cost"] == 128.5
    assert result.reply_draft


def test_langgraph_graph_skips_execute_node_when_no_tool_matches(tmp_path):
    store = SQLiteStore(tmp_path / "no-tools.sqlite3")
    marker = f"无工具-{uuid4().hex}"
    store.add_knowledge(_knowledge(marker))
    service = LangGraphDecisionService(store, tool_registry=AgentToolRegistry())
    result = asyncio.run(service.decide(_request(marker)))
    assert result.tool_results == []
    assert result.reply_draft


def test_default_registry_contains_and_executes_order_fact_lookup(tmp_path):
    assert default_tool_registry().get("order_fact_lookup") is not None
    store = SQLiteStore(tmp_path / "builtin-tools.sqlite3")
    marker = f"内置工具-{uuid4().hex}"
    store.add_knowledge(_knowledge(marker))
    request = _request(marker)
    payload = {
        "conversation_id": request.conversation_id,
        "platform": request.platform,
        "shop_id": request.shop_id,
        "association_status": "confirmed",
        "order_ids": ["order-1"],
        "facts_by_order": {
            "order-1": {
                "order": {"kind": "order", "order_id": "order-1", "status": "PAID"}
            }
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
            json.dumps(payload, ensure_ascii=False),
        ),
    )
    store.connection.commit()

    result = asyncio.run(LangGraphDecisionService(store).decide(request))
    assert len(result.tool_results) == 1
    tool_result = result.tool_results[0]
    assert tool_result["tool"] == "order_fact_lookup"
    assert tool_result["status"] == "ok"
    assert tool_result["data"]["facts"][0]["order_id"] == "order-1"
    assert tool_result["data"]["facts"][0]["status"] == "PAID"


def test_configured_http_tools_are_loaded_and_headers_not_described():
    raw = json.dumps(
        [
            {
                "name": "cost_lookup",
                "description": "查询商品成本",
                "endpoint": "https://example.invalid/tools/cost",
                "method": "POST",
                "when": "products",
                "headers": {"Authorization": "Bearer secret"},
            },
            {"name": "bad_scheme", "endpoint": "ftp://example.invalid/tool"},
            {"name": "BadName", "endpoint": "https://example.invalid/tool"},
            {"name": "bad_when", "endpoint": "https://example.invalid/tool", "when": "never"},
        ]
    )
    registry = build_default_tool_registry(raw)
    names = [item["name"] for item in registry.describe_tools()]
    assert "order_fact_lookup" in names
    assert "cost_lookup" in names
    assert "bad_scheme" not in names
    assert "BadName" not in names
    assert "bad_when" not in names
    assert "Bearer secret" not in json.dumps(registry.describe_tools())
    assert build_default_tool_registry("{not-json").get("order_fact_lookup") is not None


def test_agent_tool_endpoints_are_readable():
    client = TestClient(app)
    tools = client.get("/v1/agent/tools")
    assert tools.status_code == 200
    payload = tools.json()
    assert set(payload) == {"items", "total"}
    assert payload["total"] >= 1
    assert any(item["name"] == "order_fact_lookup" for item in payload["items"])

    graph = client.get("/v1/agent/graph")
    assert graph.status_code == 200
    assert graph.json()["graph"]["entry"] == "load_context"
