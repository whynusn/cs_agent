import asyncio
import time
from datetime import UTC, datetime
from uuid import uuid4

from cs_agent.schemas import KnowledgeUnit
from cs_agent.services.scheduler import DecisionScheduler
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


def _event(conversation_id: str, text: str, sequence: int = 1) -> dict:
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
        "idempotency_key": f"qianniu|shop-001|agent-001|mid-{sequence}-{uuid4().hex}",
        "payload": {
            "platform": "qianniu",
            "shop_id": "shop-001",
            "account_id": "agent-001",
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
