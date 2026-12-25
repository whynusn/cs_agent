"""Multi-customer concurrent ingestion, context isolation, and decision delivery."""

from __future__ import annotations

import asyncio
from datetime import UTC, datetime
from uuid import uuid4

from cs_agent.decision.scheduler import DecisionScheduler
from cs_agent.ingestion.reconciliation import reconcile_event_continuity
from cs_agent.schemas import DecisionResponse, PlatformEvent
from cs_agent.storage.sqlite import SQLiteStore

_CUSTOMERS = 24
_MESSAGES_PER_CUSTOMER = 20


class _RecordingHub:
    def __init__(self) -> None:
        self.published: list[dict] = []

    async def publish(self, push: dict) -> None:
        self.published.append(push)


class _CapturingDecisionService:
    def __init__(self) -> None:
        self.requests: list[object] = []

    async def decide(self, request, *, on_stage=None, on_token=None, on_partial=None):
        self.requests.append(request)
        return DecisionResponse(
            decision="ask",
            reply_draft=f"买家{request.conversation_id}的处理建议",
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


def _message_event(customer: int, sequence: int) -> dict:
    now = datetime.now(UTC)
    conversation_id = f"conv-stress-{customer}"
    return {
        "schema_version": "1.0",
        "event_id": f"evt-stress-{customer}-{sequence}-{uuid4().hex[:6]}",
        "message_type": "platform.message.created",
        "producer": "test-collector",
        "producer_instance": f"vm-stress-{customer}",
        "trace_id": f"trace-{customer}-{sequence}",
        "occurred_at": now.isoformat(),
        "sent_at": now.isoformat(),
        "sequence": sequence,
        "idempotency_key": f"stress|{customer}|{sequence}",
        "payload": {
            "platform": "qianniu",
            "shop_id": "shop-stress",
            "account_id": "agent-stress",
            "conversation_id": conversation_id,
            "buyer_id": f"buyer-stress-{customer}",
            "actor": {"type": "customer", "id": f"buyer-stress-{customer}"},
            "message": {
                "source_message_id": f"mid-{customer}-{sequence}",
                "type": "text",
                "text": f"买家{customer}-第{sequence}条：蓝色M码什么时候发货？",
                "attachments": [],
            },
            "source": {"capture": "test", "confidence": 1.0},
        },
    }


def test_multi_customer_concurrent_ingestion_and_decision_isolation(tmp_path, monkeypatch):
    monkeypatch.setenv("CS_AGENT_RAW_HISTORY_MAX_CHARS", "100000")
    monkeypatch.setenv("CS_AGENT_SUMMARY_TRIGGER_CHARS", "100000")
    store = SQLiteStore(tmp_path / "concurrency-stress.sqlite3")
    now = datetime.now(UTC)

    for customer in range(_CUSTOMERS):
        store.update_conversation(
            PlatformEvent.model_validate({
                "event_id": f"evt-profile-{customer}",
                "platform": "qianniu",
                "shop_id": "shop-stress",
                "operator_account": "agent-stress",
                "buyer_id": f"buyer-stress-{customer}",
                "conversation_id": f"conv-stress-{customer}",
                "event_type": "order_update",
                "occurred_at": now,
                "order_ids": [f"ORDER-STRESS-{customer}"],
                "payload": {
                    "customer_profile": {
                        "buyer_nick": f"买家{customer}",
                        "member_level": "VIP",
                    },
                    "fact": {
                        "kind": "order",
                        "order_id": f"ORDER-STRESS-{customer}",
                        "status": "已发货",
                        "observed_at": now.isoformat(),
                    },
                },
            })
        )

    def _ingest_customer(customer: int) -> None:
        for sequence in range(1, _MESSAGES_PER_CUSTOMER + 1):
            store.ingestion.ingest_standard(_message_event(customer, sequence))

    async def ingest_all() -> None:
        await asyncio.gather(*(
            asyncio.to_thread(_ingest_customer, customer)
            for customer in range(_CUSTOMERS)
        ))

    asyncio.run(ingest_all())
    session_ids = []
    for customer in range(_CUSTOMERS):
        session = store.get_session_by_identity(
            "qianniu", "shop-stress", "agent-stress", f"conv-stress-{customer}"
        )
        assert session is not None
        session_ids.append(str(session["session_id"]))

    # Verify no cross-customer message contamination in storage.
    for customer, session_id in enumerate(session_ids):
        messages = store.list_session_messages_for_context(
            session_id, max_chars=100000
        )
        assert len(messages) == _MESSAGES_PER_CUSTOMER
        assert all(
            str(item.get("text") or "").startswith(f"买家{customer}-")
            for item in messages
        )
        assert messages[-1]["trace_id"] == f"trace-{customer}-{_MESSAGES_PER_CUSTOMER}"

    service = _CapturingDecisionService()
    hub = _RecordingHub()

    async def decide_all() -> None:
        scheduler = DecisionScheduler(
            store,
            decision_service=service,
            hub=hub,
            quiet_window_ms=10,
            max_wait_ms=100,
            max_concurrent_sessions=4,
        )
        await asyncio.gather(*(scheduler.run_now(session_id) for session_id in session_ids))

    asyncio.run(decide_all())
    assert len(service.requests) == _CUSTOMERS
    assert len(hub.published) == _CUSTOMERS

    for request in service.requests:
        customer = int(request.conversation_id.rsplit("-", 1)[-1])
        assert request.order_ids == [f"ORDER-STRESS-{customer}"]
        assert request.trace_id == f"trace-{customer}-{_MESSAGES_PER_CUSTOMER}"
        assert len(request.history) == _MESSAGES_PER_CUSTOMER - 1
        assert all(item.text.startswith(f"买家{customer}-") for item in request.history)
        assert request.history_summary is None  # well under the 100k raw window

    pushed_keys = {item["session_key"] for item in hub.published}
    assert len(pushed_keys) == _CUSTOMERS
    assert all(item["trace_id"] for item in hub.published)

    report = reconcile_event_continuity(store)
    assert report["checked_events"] == _CUSTOMERS * _MESSAGES_PER_CUSTOMER
    assert report["producer_instances"] == _CUSTOMERS
    assert report["gap_count"] == 0
    assert report["missing_total"] == 0
