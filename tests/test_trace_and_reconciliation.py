"""Endpoint concurrency limits, end-to-end trace_id, and capture-loss reconciliation."""

from __future__ import annotations

import asyncio
from datetime import UTC, datetime
from uuid import uuid4

from fastapi.testclient import TestClient

from cs_agent.decision.scheduler import DecisionScheduler
from cs_agent.ingestion.reconciliation import reconcile_event_continuity
from cs_agent.llm.gateway import LLMGateway
from cs_agent.main import app, runtime
from cs_agent.schemas import DecisionResponse
from cs_agent.storage.sqlite import SQLiteStore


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


def _event(sequence: int, *, trace_id: str, producer_instance: str = "vm-trace") -> dict:
    now = datetime.now(UTC)
    conversation_id = "conv-trace"
    return {
        "schema_version": "1.0",
        "event_id": f"evt-{uuid4().hex}",
        "message_type": "platform.message.created",
        "producer": "test-collector",
        "producer_instance": producer_instance,
        "trace_id": trace_id,
        "occurred_at": now.isoformat(),
        "sent_at": now.isoformat(),
        "sequence": sequence,
        "idempotency_key": f"trace|{producer_instance}|{conversation_id}|{sequence}|{uuid4().hex}",
        "payload": {
            "platform": "qianniu",
            "shop_id": "shop-trace",
            "account_id": "agent-trace",
            "conversation_id": conversation_id,
            "actor": {"type": "customer", "id": "buyer-trace"},
            "message": {
                "source_message_id": f"mid-{uuid4().hex}",
                "type": "text",
                "text": "蓝色M码什么时候发货？",
                "attachments": [],
            },
            "source": {"capture": "test", "confidence": 1.0},
        },
    }


def test_llm_gateway_enforces_endpoint_max_concurrency(tmp_path, monkeypatch):
    store = SQLiteStore(tmp_path / "concurrency.sqlite3")
    store.save_llm_endpoint({
        "endpoint_id": "ep-limited",
        "name": "limited",
        "provider": "openai_compatible",
        "base_url": "http://limited.test/v1",
        "model": "test-model",
        "capabilities": ["decision"],
        "priority": 1,
        "max_concurrency": 1,
        "timeout_ms": 500,
        "privacy_class": "local",
        "enabled": True,
    })
    gateway = LLMGateway(store)
    in_flight = 0
    peak = 0

    async def _slow_call(endpoint, *, system, user):
        nonlocal in_flight, peak
        in_flight += 1
        peak = max(peak, in_flight)
        await asyncio.sleep(0.02)
        in_flight -= 1
        return "ok"

    monkeypatch.setattr(gateway, "_call", _slow_call)

    async def scenario() -> None:
        await asyncio.gather(*(
            gateway.complete(system="s", user="u", capability="decision")
            for _ in range(3)
        ))

    asyncio.run(scenario())
    assert peak == 1
    assert gateway.health()[0]["max_concurrency"] == 1
    assert gateway.health()[0]["in_flight"] == 0

    store.save_llm_endpoint({
        "endpoint_id": "ep-limited",
        "name": "limited",
        "provider": "openai_compatible",
        "base_url": "http://limited.test/v1",
        "model": "test-model",
        "capabilities": ["decision"],
        "priority": 1,
        "max_concurrency": 2,
        "timeout_ms": 500,
        "privacy_class": "local",
        "enabled": True,
    })
    peak = 0
    asyncio.run(scenario())
    assert peak == 2


def test_trace_id_propagates_from_event_to_decision_and_push(tmp_path):
    store = SQLiteStore(tmp_path / "trace.sqlite3")
    trace_id = f"trace_{uuid4().hex}"
    store.ingestion.ingest_standard(_event(1, trace_id=trace_id))
    session_id = store.get_session_by_identity(
        "qianniu", "shop-trace", "agent-trace", "conv-trace"
    )["session_id"]
    assert store.list_session_messages(session_id)[0]["trace_id"] == trace_id

    async def scenario() -> None:
        hub = _RecordingHub()
        service = _CapturingDecisionService()
        scheduler = DecisionScheduler(
            store, decision_service=service, hub=hub, quiet_window_ms=10, max_wait_ms=100
        )
        await scheduler.run_now(session_id)
        assert service.requests[0].trace_id == trace_id
        assert len(hub.published) == 1
        assert hub.published[0]["trace_id"] == trace_id

    asyncio.run(scenario())
    decisions = store.list_decisions(session_id)
    assert decisions and decisions[0]["trace_id"] == trace_id


def test_reconciliation_reports_sequence_gaps_and_collector_restarts(tmp_path):
    store = SQLiteStore(tmp_path / "reconcile.sqlite3")
    for sequence in (1, 2, 5):
        store.ingestion.ingest_standard(_event(sequence, trace_id=f"trace-{sequence}"))
    # Same producer instance restarting at sequence 1 must not be reported as a gap.
    for sequence in (1, 2):
        store.ingestion.ingest_standard(_event(sequence, trace_id=f"restart-{sequence}"))
    report = reconcile_event_continuity(store)
    assert report["checked_events"] == 5
    assert report["gap_count"] == 1
    assert report["missing_total"] == 2
    assert report["gaps"][0]["missing_from"] == 3
    assert report["gaps"][0]["missing_to"] == 4
    assert report["gaps"][0]["after_trace_id"] == "trace-5"
    assert len(report["resets"]) == 1
    assert report["resets"][0]["producer_instance"] == "vm-trace"

    filtered = reconcile_event_continuity(store, producer_instance="vm-trace")
    assert filtered["gap_count"] == 1
    assert filtered["checked_events"] == 5


def test_reconciliation_endpoint_exposes_capture_loss_report():
    client = TestClient(app)
    store = runtime.store
    instance = f"vm-recon-{uuid4().hex[:8]}"
    for sequence in (1, 4):
        store.ingestion.ingest_standard(
            _event(sequence, trace_id=f"recon-{sequence}", producer_instance=instance)
        )
    response = client.get("/v1/platform/reconciliation", params={"producer_instance": instance})
    assert response.status_code == 200
    data = response.json()
    assert data["gap_count"] == 1
    assert data["missing_total"] == 2
