"""Rolling history summary generation, caching, and prompt injection."""

from __future__ import annotations

import asyncio
import json
from datetime import UTC, datetime
from uuid import uuid4

from cs_agent.decision.context import fit_prompt_context
from cs_agent.decision.scheduler import DecisionScheduler
from cs_agent.decision.summary import get_history_summary, maybe_update_history_summary
from cs_agent.llm.gateway import LLMGateway
from cs_agent.llm.legacy import decision_prompt
from cs_agent.schemas import DecisionResponse
from cs_agent.storage.sqlite import SQLiteStore


class _CapturingDecisionService:
    def __init__(self) -> None:
        self.requests: list[object] = []

    async def decide(self, request, *, on_stage=None, on_token=None, on_partial=None):
        self.requests.append(request)
        return DecisionResponse(
            decision="ask",
            reply_draft="测试草稿",
            recommended_action="核对订单",
            action_steps=[],
            reply_cautions=[],
            evidence_ids=[],
            missing_facts=[],
            risk_flags=[],
            operator_signals=[],
            knowledge_snapshot="test",
            context_revision=1,
        )


def _event(conversation_id: str, text: str, sequence: int) -> dict:
    now = datetime.now(UTC)
    shop_id = "shop-summary"
    account_id = "agent-summary"
    return {
        "schema_version": "1.0",
        "event_id": f"evt-{uuid4().hex}",
        "message_type": "platform.message.created",
        "producer": "test-collector",
        "producer_instance": "vm-01",
        "trace_id": f"trace_{uuid4().hex}",
        "occurred_at": now.isoformat(),
        "sent_at": now.isoformat(),
        "sequence": sequence,
        "idempotency_key": f"summary|{conversation_id}|{sequence}",
        "payload": {
            "platform": "qianniu",
            "shop_id": shop_id,
            "account_id": account_id,
            "conversation_id": conversation_id,
            "actor": {"type": "customer", "id": "buyer-summary"},
            "message": {
                "source_message_id": f"mid-{uuid4().hex}",
                "type": "text",
                "text": text,
                "attachments": [],
            },
            "source": {"capture": "test", "confidence": 1.0},
        },
    }


def test_decision_prompt_injects_history_summary_and_fit_protects_it():
    summary = "客户诉求：想要退货；商品与规格：M码蓝色；已承诺金额或方案：无；时效与节点：明天发货；未决问题：是否退货"
    _, user = decision_prompt(
        "现在怎么办",
        [],
        {"order_ids": []},
        history=[{"actor_type": "customer", "text": "历史原文" * 40} for _ in range(12)],
        history_summary=summary,
    )
    payload = json.loads(user)
    original_history_len = len(payload["近期对话"])
    assert payload["历史摘要"] == summary
    trimmed = fit_prompt_context(json.loads(user), 600)
    assert trimmed["历史摘要"] == summary
    assert len(trimmed["近期对话"]) < original_history_len


def test_scheduler_builds_and_caches_rolling_summary_in_background(tmp_path, monkeypatch):
    monkeypatch.setenv("CS_AGENT_SUMMARY_TRIGGER_MESSAGES", "16")
    store = SQLiteStore(tmp_path / "summary.sqlite3")
    conversation_id = f"conv-summary-{uuid4().hex}"
    for index in range(20):
        store.ingestion.ingest_standard(_event(conversation_id, f"第{index}条：我想问蓝色M码什么时候发货", index))
    session_id = store.get_session_by_identity("qianniu", "shop-summary", "agent-summary", conversation_id)["session_id"]
    assert get_history_summary(store, session_id) is None

    async def scenario() -> None:
        service = _CapturingDecisionService()
        scheduler = DecisionScheduler(
            store, decision_service=service, quiet_window_ms=10, max_wait_ms=100
        )
        await scheduler.run_now(session_id)
        for _ in range(50):
            if get_history_summary(store, session_id):
                break
            await asyncio.sleep(0.01)
        assert len(service.requests) == 1
        assert service.requests[0].history_summary is None  # cached summary was not ready yet
        cached = get_history_summary(store, session_id)
        assert cached and "客户诉求" in cached
        entry = store.merge_session_payload(session_id, {})["history_summary"]
        assert entry["summarized_count"] == 20
        assert entry["summarized_event_id"] == store.list_session_messages(session_id)[-1]["event_id"]
        store.bump_session_revision(session_id)
        await scheduler.run_now(session_id)
        assert service.requests[1].history_summary == cached

    asyncio.run(scenario())


def test_summary_falls_back_deterministically_when_llm_fails(tmp_path, monkeypatch):
    async def _broken(*args, **kwargs):
        raise RuntimeError("llm_unavailable")

    monkeypatch.setattr(LLMGateway, "complete_with_legacy_fallback", _broken)
    store = SQLiteStore(tmp_path / "summary-fallback.sqlite3")
    conversation_id = f"conv-fallback-{uuid4().hex}"
    store.ingestion.ingest_standard(_event(conversation_id, "我买的是蓝色M码，什么时候发货？", 1))
    store.ingestion.ingest_standard(_event(conversation_id, "今天安排发货，可以给您补偿5元", 2))
    store.ingestion.ingest_standard(_event(conversation_id, "那能明天到吗？", 3))
    session_id = store.get_session_by_identity("qianniu", "shop-summary", "agent-summary", conversation_id)["session_id"]

    text = asyncio.run(maybe_update_history_summary(store, session_id, force=True))
    assert text and "客户诉求：" in text
    assert "商品与规格：" in text
    assert "已承诺金额或方案：" in text
    assert get_history_summary(store, session_id) == text
