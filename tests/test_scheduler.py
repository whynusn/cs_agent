import asyncio
import time
from datetime import UTC, datetime
from uuid import uuid4

from cs_agent.decision.scheduler import DecisionScheduler
from cs_agent.schemas import DecisionResponse, KnowledgeUnit
from cs_agent.storage.sqlite import SQLiteStore


def _knowledge() -> KnowledgeUnit:
    return KnowledgeUnit(
        knowledge_id=f"kn_{uuid4().hex[:16]}",
        tenant_id="default",
        kind="template",
        title="商品破损回复",
        trigger="划痕 破损",
        content="实在是很不好意思亲亲，给您带来不好的体验了。这边马上为您登记处理。",
        notes="需确认破损位置",
        conditions=["客户反馈商品破损"],
        constraints=["不得承诺赔偿金额"],
        variables=[],
        risk_flags=[],
        status="published",
        source=None,
        version=1,
        created_at=datetime.now(UTC),
    )


def _event(
    conversation_id: str,
    text: str,
    sequence: int = 1,
    *,
    shop_id: str = "shop-001",
    account_id: str = "agent-001",
) -> dict:
    now = datetime.now(UTC)
    return {
        "schema_version": "1.0",
        "event_id": f"evt_{uuid4().hex}",
        "message_type": "platform.message.created",
        "producer": "test-collector",
        "producer_instance": "vm-01",
        "trace_id": f"trace_{uuid4().hex}",
        "occurred_at": now.isoformat(),
        "sent_at": now.isoformat(),
        "sequence": sequence,
        "idempotency_key": f"qianniu|{shop_id}|{account_id}|mid-{sequence}-{uuid4().hex}",
        "payload": {
            "platform": "qianniu",
            "shop_id": shop_id,
            "account_id": account_id,
            "conversation_id": conversation_id,
            "actor": {"type": "customer", "id": "buyer-001"},
            "message": {
                "source_message_id": f"mid-{sequence}-{uuid4().hex}",
                "type": "text",
                "text": text,
                "attachments": [],
            },
            "source": {"capture": "test", "confidence": 1.0},
        },
    }


class RecordingHub:
    def __init__(self) -> None:
        self.published: list[dict] = []

    async def publish(self, push: dict) -> None:
        self.published.append(push)


class CapturingDecisionService:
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


async def _prepare_session(store: SQLiteStore, conversation_id: str, text: str) -> str:
    store.add_knowledge(_knowledge())
    result = store.ingestion.ingest_standard(_event(conversation_id, text))
    assert result.session_id
    return result.session_id


def test_scheduler_waits_for_quiet_window_then_persists_and_publishes(tmp_path):
    async def scenario() -> None:
        store = SQLiteStore(tmp_path / "scheduler.sqlite3")
        session_id = await _prepare_session(store, f"conv-{uuid4().hex}", "床有一点小划痕，怎么处理？")
        hub = RecordingHub()
        scheduler = DecisionScheduler(store, hub=hub, quiet_window_ms=10, max_wait_ms=100)
        revision = store.get_session(session_id)["revision"]
        await scheduler.submit(session_id, revision)
        await asyncio.sleep(0.06)
        decisions = store.list_decisions(session_id)
        assert len(decisions) == 1
        assert decisions[0]["input_revision"] == revision
        assert len(hub.published) == 1
        push = hub.published[0]
        assert push["session_id"] == session_id
        assert push["sequence"] == revision
        assert push["replace_key"] == f"{session_id}:{revision}"
        assert push["decision"]["reply_draft"]

    asyncio.run(scenario())


def test_scheduler_discards_stale_revision_after_wait(tmp_path):
    async def scenario() -> None:
        store = SQLiteStore(tmp_path / "stale.sqlite3")
        session_id = await _prepare_session(store, f"conv-{uuid4().hex}", "物流为什么还没到？")
        hub = RecordingHub()
        scheduler = DecisionScheduler(store, hub=hub, quiet_window_ms=40, max_wait_ms=200)
        revision = store.get_session(session_id)["revision"]
        task = await scheduler.submit(session_id, revision)
        store.bump_session_revision(session_id)  # a newer message arrived during the quiet window
        await task
        assert store.list_decisions(session_id) == []
        assert hub.published == []

    asyncio.run(scenario())


def test_scheduler_max_wait_flushes_before_quiet_window_elapses(tmp_path):
    async def scenario() -> None:
        store = SQLiteStore(tmp_path / "maxwait.sqlite3")
        session_id = await _prepare_session(store, f"conv-{uuid4().hex}", "床有一点小划痕，怎么处理？")
        hub = RecordingHub()
        scheduler = DecisionScheduler(store, hub=hub, quiet_window_ms=1000, max_wait_ms=10)
        revision = store.get_session(session_id)["revision"]
        started = time.monotonic()
        task = await scheduler.submit(session_id, revision)
        await task
        elapsed = time.monotonic() - started
        assert elapsed < 0.5
        assert len(store.list_decisions(session_id)) == 1

        asyncio.run(scenario())


def _fact_event(
    conversation_id: str,
    message_type: str,
    key: str,
    fact: dict,
    *,
    shop_id: str = "shop-001",
    account_id: str = "agent-001",
) -> dict:
    now = datetime.now(UTC)
    return {
        "schema_version": "1.0",
        "event_id": f"evt_{uuid4().hex}",
        "message_type": message_type,
        "producer": "test-collector",
        "producer_instance": "vm-01",
        "trace_id": f"trace_{uuid4().hex}",
        "occurred_at": now.isoformat(),
        "sent_at": now.isoformat(),
        "sequence": 1,
        "idempotency_key": f"fact|{uuid4().hex}",
        "payload": {
            "platform": "qianniu",
            "shop_id": shop_id,
            "account_id": account_id,
            "conversation_id": conversation_id,
            key: fact,
        },
    }


def test_scheduler_injects_recent_conversation_history(tmp_path):
    async def scenario() -> None:
        store = SQLiteStore(tmp_path / "history.sqlite3")
        conversation_id = f"conv-{uuid4().hex}"
        store.add_knowledge(_knowledge())
        first = store.ingestion.ingest_standard(_event(conversation_id, "收到货破损严重"))
        second = store.ingestion.ingest_standard(_event(conversation_id, "收货要多久", sequence=2))
        session_id = second.session_id
        assert session_id and first.session_id == session_id
        decision_service = CapturingDecisionService()
        scheduler = DecisionScheduler(
            store, decision_service=decision_service, hub=RecordingHub(), quiet_window_ms=10, max_wait_ms=100
        )
        revision = store.get_session(session_id)["revision"]
        await scheduler.submit(session_id, revision)
        await asyncio.sleep(0.04)
        assert len(decision_service.requests) == 1
        request = decision_service.requests[0]
        assert request.message == "收货要多久"
        assert request.context_revision == revision
        history = request.history
        assert [item.text for item in history] == ["收到货破损严重"]
        assert [item.actor_type for item in history] == ["customer"]
        assert history[0].message_id

    asyncio.run(scenario())


def test_scheduler_refreshes_pending_decision_after_fact_update(tmp_path):
    async def scenario() -> None:
        store = SQLiteStore(tmp_path / "refresh.sqlite3")
        conversation_id = f"conv-{uuid4().hex}"
        store.add_knowledge(_knowledge())
        first = store.ingestion.ingest_standard(_event(conversation_id, "物流怎么还没到？"))
        session_id = first.session_id
        assert session_id
        decision_service = CapturingDecisionService()
        scheduler = DecisionScheduler(
            store,
            decision_service=decision_service,
            hub=RecordingHub(),
            quiet_window_ms=30,
            max_wait_ms=200,
        )
        revision = int(store.get_session(session_id)["revision"])
        await scheduler.submit(session_id, revision)
        store.ingestion.ingest_standard(
            _fact_event(
                conversation_id,
                "platform.logistics.updated",
                "logistics",
                {"order_id": "order-1", "status": "IN_TRANSIT", "company": "Example Express"},
            )
        )
        updated_revision = int(store.get_session(session_id)["revision"])
        assert updated_revision == revision + 1
        await scheduler.refresh_if_pending(session_id, updated_revision)
        await asyncio.sleep(0.08)
        assert len(decision_service.requests) == 1
        request = decision_service.requests[0]
        assert request.context_revision == updated_revision
        assert request.order_ids == ["order-1"]
        assert decision_service.requests[0].message == "物流怎么还没到？"

    asyncio.run(scenario())


def test_scheduler_builds_request_with_session_identity_scope(tmp_path):
    async def scenario() -> None:
        store = SQLiteStore(tmp_path / "scoped-scheduler.sqlite3")
        store.add_knowledge(_knowledge())
        conversation_id = f"conv-{uuid4().hex}"
        first = store.ingestion.ingest_standard(
            _event(
                conversation_id,
                "店铺A消息",
                shop_id="shop-a",
                account_id="agent-a",
            )
        )
        second = store.ingestion.ingest_standard(
            _event(
                conversation_id,
                "店铺B消息",
                shop_id="shop-b",
                account_id="agent-b",
            )
        )
        assert first.session_id and second.session_id
        assert first.session_id != second.session_id
        store.ingestion.ingest_standard(
            _fact_event(
                conversation_id,
                "platform.order.updated",
                "order",
                {"order_id": "order-b", "status": "PAID"},
                shop_id="shop-b",
                account_id="agent-b",
            )
        )
        decision_service = CapturingDecisionService()
        scheduler = DecisionScheduler(store, decision_service=decision_service)
        await scheduler.run_now(first.session_id)
        await scheduler.run_now(second.session_id)

        assert len(decision_service.requests) == 2
        request_a, request_b = decision_service.requests
        assert (request_a.platform, request_a.shop_id, request_a.account_id) == (
            "qianniu",
            "shop-a",
            "agent-a",
        )
        assert request_a.message == "店铺A消息"
        assert request_a.order_ids == []
        assert (request_b.platform, request_b.shop_id, request_b.account_id) == (
            "qianniu",
            "shop-b",
            "agent-b",
        )
        assert request_b.message == "店铺B消息"
        assert request_b.order_ids == ["order-b"]

    asyncio.run(scenario())


def test_scheduler_history_uses_latest_messages_and_excludes_current(tmp_path):
    async def scenario() -> None:
        store = SQLiteStore(tmp_path / "history-latest.sqlite3")
        conversation_id = f"conv-{uuid4().hex}"
        for index in range(105):
            store.ingestion.ingest_standard(_event(conversation_id, f"消息-{index}", sequence=index))
        session_id = store.get_session_by_identity("qianniu", "shop-001", "agent-001", conversation_id)["session_id"]
        decision_service = CapturingDecisionService()
        scheduler = DecisionScheduler(
            store, decision_service=decision_service, hub=RecordingHub(), quiet_window_ms=10, max_wait_ms=100
        )
        revision = int(store.get_session(session_id)["revision"])
        await scheduler.submit(session_id, revision)
        await asyncio.sleep(0.04)
        assert len(decision_service.requests) == 1
        request = decision_service.requests[0]
        assert request.message == "消息-104"
        assert [item.text for item in request.history] == [f"消息-{index}" for index in range(92, 104)]

    asyncio.run(scenario())


def test_scheduler_looks_back_recent_customer_images_for_text_followup(tmp_path):
    async def scenario() -> None:
        store = SQLiteStore(tmp_path / "attachment-lookback.sqlite3")
        conversation_id = f"conv-{uuid4().hex}"
        first = _event(conversation_id, "你看这个破损", sequence=1)
        first_attachment = {
            "attachment_id": "att_earlier_photo",
            "content_type": "image/jpeg",
            "uri": "https://example.invalid/photo.jpg",
        }
        first["payload"]["message"]["attachments"] = [first_attachment]
        for index, text in enumerate(("你看这个破损", "在吗", "怎么处理呀"), start=1):
            event = first if index == 1 else _event(conversation_id, text, sequence=index)
            store.ingestion.ingest_standard(event)
        session_id = store.get_session_by_identity("qianniu", "shop-001", "agent-001", conversation_id)["session_id"]
        decision_service = CapturingDecisionService()
        scheduler = DecisionScheduler(
            store, decision_service=decision_service, hub=RecordingHub(), quiet_window_ms=10, max_wait_ms=100
        )
        await scheduler.run_now(session_id)
        assert len(decision_service.requests) == 1
        request = decision_service.requests[0]
        assert request.message == "怎么处理呀"
        assert request.attachment_ids == ["att_earlier_photo"]
        assert request.attachments[0].uri == first_attachment["uri"]

    asyncio.run(scenario())
