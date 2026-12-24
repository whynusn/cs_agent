"""Order relevance narrowing and fact-driven draft recomputation."""

from __future__ import annotations

import asyncio
from datetime import UTC, datetime, timedelta
from uuid import uuid4

from fastapi.testclient import TestClient

from cs_agent.decision.context import has_order_intent, resolve_relevant_order_ids, selected_facts
from cs_agent.decision.graph import LangGraphDecisionService
from cs_agent.main import app, runtime
from cs_agent.schemas import DecisionRequest, PlatformEvent
from cs_agent.storage.sqlite import SQLiteStore


def _conversation_with_orders() -> dict:
    return {
        "order_ids": ["ORDER-OLD-1001", "ORDER-NEW-2002"],
        "association_status": "ambiguous",
        "facts_by_order": {
            "ORDER-OLD-1001": {
                "order": {"kind": "order", "order_id": "ORDER-OLD-1001", "status": "交易成功"},
            },
            "ORDER-NEW-2002": {
                "order": {"kind": "order", "order_id": "ORDER-NEW-2002", "status": "已发货"},
                "logistics": {"kind": "logistics", "order_id": "ORDER-NEW-2002", "status": "运输中"},
            },
        },
        "fact_timestamps": {
            "order:ORDER-OLD-1001": "2026-12-20T10:00:00+00:00",
            "order:ORDER-NEW-2002": "2026-12-24T10:00:00+00:00",
        },
    }


def test_resolve_relevant_order_ids_prefers_explicit_mention_then_unfinished():
    conversation = _conversation_with_orders()
    assert resolve_relevant_order_ids(conversation, "我问的是 ORDER-OLD-1001 这个") == ["ORDER-OLD-1001"]
    assert resolve_relevant_order_ids(conversation, "我新买的什么时候到？") == ["ORDER-NEW-2002"]
    assert resolve_relevant_order_ids({"order_ids": []}, "订单呢") == []
    assert has_order_intent("我的快递到哪了") is True
    assert has_order_intent("请问有优惠券吗") is False


def test_multi_order_conversation_does_not_emit_order_link_warning(tmp_path):
    store = SQLiteStore(tmp_path / "orders.sqlite3")
    conversation = _conversation_with_orders()
    conversation_id = f"conv-multi-{uuid4().hex}"
    store.update_conversation(
        PlatformEvent(
            event_id=f"evt-{uuid4().hex}",
            platform="qianniu",
            shop_id="shop-1",
            conversation_id=conversation_id,
            event_type="order_update",
            occurred_at=datetime.now(UTC),
            order_ids=conversation["order_ids"],
            payload={"fact": conversation["facts_by_order"]["ORDER-NEW-2002"]["order"]},
        )
    )
    service = LangGraphDecisionService(store)
    request = DecisionRequest(
        platform="qianniu",
        shop_id="shop-1",
        conversation_id=conversation_id,
        message="我新买的什么时候到？",
        order_ids=["ORDER-NEW-2002"],
        restrict_order_ids=True,
    )
    result = asyncio.run(service.decide(request))
    assert "订单关联未完成" not in result.missing_facts
    assert "订单关联未确认" not in result.missing_facts
    assert not any(signal.code == "ORDER_LINK_REQUIRED" for signal in result.operator_signals)


def test_selected_facts_does_not_leak_all_orders_when_relevant_list_empty():
    assert selected_facts(_conversation_with_orders(), []) == []


def test_fact_change_recomputes_only_when_existing_decision_and_cooldown_elapsed(monkeypatch):
    scheduled: list[tuple[str, int | None]] = []
    refreshed: list[tuple[str, int | None]] = []
    monkeypatch.setattr(
        "cs_agent.api.routers.ingestion.schedule_decision",
        lambda request, session_id, revision: scheduled.append((session_id, revision)),
    )
    monkeypatch.setattr(
        "cs_agent.api.routers.ingestion.refresh_pending_decision",
        lambda request, session_id, revision: refreshed.append((session_id, revision)),
    )
    monkeypatch.setenv("CS_AGENT_FACT_RECOMPUTE_COOLDOWN_S", "0")
    conversation_id = f"conv-recompute-{uuid4().hex}"
    store = runtime.store

    def _fact_event(*, status: str, event_id: str) -> dict:
        return {
            "schema_version": "1.0",
            "event_id": event_id,
            "message_type": "platform.order.updated",
            "producer": "test-collector",
            "producer_instance": "vm-01",
            "trace_id": f"trace_{uuid4().hex}",
            "causation_id": None,
            "occurred_at": datetime.now(UTC).isoformat(),
            "sent_at": datetime.now(UTC).isoformat(),
            "sequence": 1,
            "idempotency_key": f"order|{conversation_id}|{status}|{event_id}",
            "payload": {
                "platform": "qianniu",
                "shop_id": "shop-001",
                "account_id": "agent-001",
                "conversation_id": conversation_id,
                "order": {"order_id": "ORDER-RECOMPUTE-1", "status": status},
                "source": {"capture": "test-fixture", "confidence": 1.0},
            },
        }

    with TestClient(app) as client:
        first = _fact_event(status="PAID", event_id=f"evt-{uuid4().hex}")
        response = client.post("/v1/platform/events/batch", json={"events": [first]})
        assert response.status_code == 200
        assert response.json()["rejected"] == []
        assert scheduled == []
        assert refreshed

        row = store.get_event_row(first["event_id"])
        assert row is not None
        session_id = row["session_id"]
        assert session_id
        assert store.list_decisions(session_id) == []

        # A second fact change with no existing decision still must not schedule.
        second = _fact_event(status="SHIPPED", event_id=f"evt-{uuid4().hex}")
        assert client.post("/v1/platform/events/batch", json={"events": [second]}).status_code == 200
        assert scheduled == []

        store.save_decision(
            session_id=session_id,
            input_revision=1,
            policy_version="v1",
            result={
                "decision": "present",
                "reply_draft": "旧草稿",
                "reply_drafts": ["旧草稿"],
                "recommended_action": "等待",
                "action_steps": [],
                "reply_cautions": [],
                "evidence_ids": [],
                "missing_facts": [],
                "risk_flags": [],
                "operator_signals": [],
                "knowledge_snapshot": "sqlite-local",
                "context_revision": 1,
            },
        )
        store.connection.execute(
            "UPDATE decisions SET created_at = ? WHERE session_id = ?",
            ((datetime.now(UTC) - timedelta(minutes=5)).isoformat(), session_id),
        )
        store.connection.commit()

        third = _fact_event(status="DELIVERED", event_id=f"evt-{uuid4().hex}")
        assert client.post("/v1/platform/events/batch", json={"events": [third]}).status_code == 200
        assert len(scheduled) == 1
        assert scheduled[0][0] == session_id
        assert store.get_conversation(conversation_id)["facts_by_order"]["ORDER-RECOMPUTE-1"]["order"]["status"] == "DELIVERED"
