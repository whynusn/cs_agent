import asyncio
from datetime import UTC, datetime
from uuid import uuid4

from cs_agent.decision.graph import LangGraphDecisionService, create_decision_service
from cs_agent.decision.legacy import DecisionService
from cs_agent.llm.gateway import LLMGateway
from cs_agent.llm.legacy import LLMService
from cs_agent.schemas import DecisionRequest, KnowledgeUnit
from cs_agent.storage.sqlite import SQLiteStore


def _knowledge(marker: str) -> KnowledgeUnit:
    return KnowledgeUnit(
        knowledge_id=f"kn_{uuid4().hex[:16]}",
        tenant_id="default",
        kind="template",
        title=marker,
        trigger=marker,
        content="实在抱歉给您带来不便，我们核实订单后马上为您跟进处理。",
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


def _endpoint(endpoint_id: str, model: str) -> dict:
    return {
        "endpoint_id": endpoint_id,
        "name": endpoint_id,
        "provider": "openai_compatible",
        "base_url": "http://endpoint.test/v1",
        "model": model,
        "capabilities": ["decision"],
        "priority": 1,
        "max_concurrency": 2,
        "timeout_ms": 1000,
        "privacy_class": "local",
        "enabled": True,
        "api_key_env": None,
    }


def _request(marker: str) -> DecisionRequest:
    return DecisionRequest(
        platform="manual",
        shop_id="shop-test",
        conversation_id=f"conv-{uuid4().hex}",
        message=marker,
        order_ids=["order-1"],
    )


def test_multi_endpoint_runs_without_legacy_switch_and_records_actual_model(tmp_path, monkeypatch):
    store = SQLiteStore(tmp_path / "multi.sqlite3")
    marker = f"多端点触发词-{uuid4().hex}"
    store.add_knowledge(_knowledge(marker))
    store.save_llm_endpoint(_endpoint("ep-multi", "qwen-multi-model"))
    # Legacy single-endpoint switch intentionally left disabled.
    llm_config = LLMService(store).config()
    assert not llm_config.enabled or llm_config.provider == "none"

    calls: list[str] = []

    async def fake_call(self, endpoint, *, system, user):
        calls.append(str(endpoint["model"]))
        return "您好，这是多端点模型生成的草稿"

    monkeypatch.setattr(LLMGateway, "_call", fake_call)

    result = asyncio.run(LangGraphDecisionService(store).decide(_request(marker)))
    assert result.generation_status == "llm_grounded"
    assert result.model_name == "qwen-multi-model"
    assert result.reply_draft == "您好，这是多端点模型生成的草稿"
    assert calls == ["qwen-multi-model"]


def test_legacy_runtime_also_uses_multi_endpoints_without_legacy_switch(tmp_path, monkeypatch):
    store = SQLiteStore(tmp_path / "legacy-runtime.sqlite3")
    marker = f"兼容运行时触发词-{uuid4().hex}"
    store.add_knowledge(_knowledge(marker))
    store.save_llm_endpoint(_endpoint("ep-legacy-runtime", "glm-multi-model"))

    async def fake_call(self, endpoint, *, system, user):
        return "legacy 运行时的多端点草稿"

    monkeypatch.setattr(LLMGateway, "_call", fake_call)

    result = asyncio.run(DecisionService(store).decide(_request(marker)))
    assert result.generation_status == "llm_grounded"
    assert result.model_name == "glm-multi-model"
    assert result.reply_draft == "legacy 运行时的多端点草稿"


def test_circuit_state_survives_new_decision_service_instances(tmp_path, monkeypatch):
    store = SQLiteStore(tmp_path / "circuits.sqlite3")
    marker = f"熔断触发词-{uuid4().hex}"
    store.add_knowledge(_knowledge(marker))
    store.save_llm_endpoint(_endpoint("ep-flaky", "flaky-model"))

    calls = 0

    async def failing_call(self, endpoint, *, system, user):
        nonlocal calls
        calls += 1
        raise RuntimeError("upstream down")

    monkeypatch.setattr(LLMGateway, "_call", failing_call)

    first = LangGraphDecisionService(store)
    for _ in range(3):
        result = asyncio.run(first.decide(_request(marker)))
        assert result.generation_status == "local_grounded"
    assert calls == 3

    # A freshly constructed decision service for the same store must see the
    # already-open circuit breaker rather than starting with an empty one.
    second = create_decision_service(store)
    assert second.llm_gateway is first.llm_gateway
    health = {item["endpoint_id"]: item for item in second.llm_gateway.health()}
    assert health["ep-flaky"]["state"] == "open"

    result = asyncio.run(second.decide(_request(marker)))
    assert result.generation_status == "local_grounded"
    assert calls == 3
