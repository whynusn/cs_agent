"""Overflow-only history summary generation, caching, and prompt injection."""

from __future__ import annotations

import asyncio
import json
from datetime import UTC, datetime
from uuid import uuid4

from cs_agent.decision.context import (
    fit_prompt_context,
    raw_history_max_chars,
    raw_history_max_items,
    sanitize_history,
)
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


def _session_id(store: SQLiteStore, conversation_id: str) -> str:
    return store.get_session_by_identity(
        "qianniu", "shop-summary", "agent-summary", conversation_id
    )["session_id"]


async def _wait_for_summary(store: SQLiteStore, session_id: str) -> str | None:
    for _ in range(80):
        cached = get_history_summary(store, session_id)
        if cached:
            return cached
        await asyncio.sleep(0.01)
    return None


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


def test_default_raw_window_keeps_original_messages_without_compression(tmp_path, monkeypatch):
    monkeypatch.delenv("CS_AGENT_RAW_HISTORY_MAX_CHARS", raising=False)
    monkeypatch.delenv("CS_AGENT_SUMMARY_TRIGGER_CHARS", raising=False)
    monkeypatch.delenv("CS_AGENT_RAW_HISTORY_MAX_ITEMS", raising=False)
    monkeypatch.delenv("CS_AGENT_SUMMARY_TRIGGER_ITEMS", raising=False)
    assert raw_history_max_chars() == 32000
    assert raw_history_max_items() == 600
    store = SQLiteStore(tmp_path / "raw-window.sqlite3")
    conversation_id = f"conv-raw-{uuid4().hex}"
    text = "我想问蓝色M码什么时候发货，" + "尺码偏小吗？" * 40
    for index in range(120):
        store.ingestion.ingest_standard(_event(conversation_id, text, index))
    session_id = _session_id(store, conversation_id)

    async def scenario() -> None:
        service = _CapturingDecisionService()
        scheduler = DecisionScheduler(
            store, decision_service=service, quiet_window_ms=10, max_wait_ms=100
        )
        await scheduler.run_now(session_id)
        assert len(service.requests[0].history) == 119  # all prior turns, no 12-item cap
        assert service.requests[0].history_summary is None
        assert await _wait_for_summary(store, session_id) is None

    asyncio.run(scenario())


def test_scheduler_summarizes_only_overflow_with_event_id_watermark(tmp_path, monkeypatch):
    monkeypatch.setenv("CS_AGENT_RAW_HISTORY_MAX_CHARS", "800")
    monkeypatch.setenv("CS_AGENT_SUMMARY_TRIGGER_CHARS", "800")
    store = SQLiteStore(tmp_path / "summary.sqlite3")
    conversation_id = f"conv-summary-{uuid4().hex}"
    for index in range(120):  # >100 messages to prove no 100-row watermark cap
        store.ingestion.ingest_standard(
            _event(conversation_id, f"第{index}条：蓝色M码什么时候发货？", index)
        )
    session_id = _session_id(store, conversation_id)
    all_messages = store.list_session_messages(session_id)
    assert get_history_summary(store, session_id) is None

    async def scenario() -> None:
        service = _CapturingDecisionService()
        scheduler = DecisionScheduler(
            store, decision_service=service, quiet_window_ms=10, max_wait_ms=100
        )
        await scheduler.run_now(session_id)
        cached = await _wait_for_summary(store, session_id)
        assert len(service.requests) == 1
        assert service.requests[0].history_summary is not None  # immediate deterministic overflow summary
        assert cached and "客户诉求" in cached
        entry = store.merge_session_payload(session_id, {})["history_summary"]
        assert 0 < entry["summarized_count"] < 120
        watermark = entry["summarized_event_id"]
        assert watermark in {item["event_id"] for item in all_messages[:-1]}
        assert watermark != all_messages[-1]["event_id"]

        # Re-running without new overflow must be idempotent and keep the watermark.
        assert await maybe_update_history_summary(store, session_id) == cached
        assert store.merge_session_payload(session_id, {})["history_summary"] == entry

        store.bump_session_revision(session_id)
        await scheduler.run_now(session_id)
        assert service.requests[1].history_summary is not None and cached in service.requests[1].history_summary

    asyncio.run(scenario())


def test_summary_appends_incrementally_when_more_history_overflows(tmp_path, monkeypatch):
    monkeypatch.setenv("CS_AGENT_RAW_HISTORY_MAX_CHARS", "300")
    monkeypatch.setenv("CS_AGENT_SUMMARY_TRIGGER_CHARS", "300")
    store = SQLiteStore(tmp_path / "summary-incremental.sqlite3")
    conversation_id = f"conv-inc-{uuid4().hex}"
    for index in range(20):
        store.ingestion.ingest_standard(_event(conversation_id, f"早期第{index}条：蓝色M码什么时候发货", index))
    session_id = _session_id(store, conversation_id)
    first = asyncio.run(maybe_update_history_summary(store, session_id))
    assert first and "[新增]" not in first

    for index in range(20, 40):
        store.ingestion.ingest_standard(_event(conversation_id, f"近期第{index}条：红色L码能换货吗", index))
    second = asyncio.run(maybe_update_history_summary(store, session_id))
    assert second and "[新增]" in second
    assert get_history_summary(store, session_id) == second


def test_summary_falls_back_deterministically_when_llm_fails(tmp_path, monkeypatch):
    async def _broken(*args, **kwargs):
        raise RuntimeError("llm_unavailable")

    monkeypatch.setattr(LLMGateway, "complete_with_legacy_fallback", _broken)
    store = SQLiteStore(tmp_path / "summary-fallback.sqlite3")
    conversation_id = f"conv-fallback-{uuid4().hex}"
    store.ingestion.ingest_standard(_event(conversation_id, "我买的是蓝色M码，什么时候发货？", 1))
    store.ingestion.ingest_standard(_event(conversation_id, "今天安排发货，可以给您补偿5元", 2))
    store.ingestion.ingest_standard(_event(conversation_id, "那能明天到吗？", 3))
    session_id = _session_id(store, conversation_id)

    text = asyncio.run(maybe_update_history_summary(store, session_id, force=True))
    assert text and "客户诉求：" in text
    assert "商品与规格：" in text
    assert "已承诺金额或方案：" in text
    assert get_history_summary(store, session_id) == text


def test_item_threshold_compresses_instead_of_truncating_prompt_history(tmp_path, monkeypatch):
    """600-style item limits trigger summarization, never silent history loss."""

    monkeypatch.setenv("CS_AGENT_RAW_HISTORY_MAX_CHARS", "100000")
    monkeypatch.setenv("CS_AGENT_SUMMARY_TRIGGER_CHARS", "100000")
    monkeypatch.setenv("CS_AGENT_RAW_HISTORY_MAX_ITEMS", "8")
    monkeypatch.setenv("CS_AGENT_SUMMARY_TRIGGER_ITEMS", "8")
    store = SQLiteStore(tmp_path / "item-threshold.sqlite3")
    conversation_id = f"conv-items-{uuid4().hex}"
    for index in range(20):  # short messages: well under 100000 chars
        store.ingestion.ingest_standard(_event(conversation_id, f"短消息-{index}", index))
    session_id = _session_id(store, conversation_id)

    summary = asyncio.run(maybe_update_history_summary(store, session_id))
    assert summary and "客户诉求" in summary
    entry = store.merge_session_payload(session_id, {})["history_summary"]
    assert entry["trigger_items"] == 8
    assert entry["summarized_count"] == 12

    raw = store.list_session_messages_for_context(
        session_id,
        max_chars=raw_history_max_chars(),
        max_items=raw_history_max_items(),
    )
    assert len(raw) == 8
    assert len(sanitize_history([{"actor_type": "customer", "text": "短"} for _ in range(650)])) == 650
