import logging
import sqlite3
import threading
from datetime import UTC, datetime, timedelta
from uuid import uuid4

import pytest
from fastapi.testclient import TestClient

from cs_agent.ingestion.service import EventValidationError
from cs_agent.ingestion.sessions import session_key
from cs_agent.main import app, runtime
from cs_agent.storage.sqlite import SQLiteStore


def _standard_event(
    *,
    event_id: str | None = None,
    shop_id: str = "shop-001",
    account_id: str = "agent-001",
    conversation_id: str = "conv-001",
    text: str = "测试消息",
    sequence: int = 1,
    occurred_at: datetime | None = None,
    source_message_id: str | None = None,
) -> dict:
    occurred = occurred_at or datetime.now(UTC)
    source_message_id = source_message_id or f"mid-{event_id or sequence}"
    return {
        "schema_version": "1.0",
        "event_id": event_id or f"evt_{uuid4().hex}",
        "message_type": "platform.message.created",
        "producer": "test-collector",
        "producer_instance": "vm-01",
        "trace_id": f"trace_{uuid4().hex}",
        "causation_id": None,
        "occurred_at": occurred.isoformat(),
        "sent_at": datetime.now(UTC).isoformat(),
        "sequence": sequence,
        "idempotency_key": f"qianniu|{shop_id}|{account_id}|{source_message_id}",
        "payload": {
            "platform": "qianniu",
            "shop_id": shop_id,
            "account_id": account_id,
            "conversation_id": conversation_id,
            "actor": {"type": "customer", "id": "buyer-001"},
            "message": {
                "source_message_id": source_message_id,
                "type": "text",
                "text": text,
                "attachments": [],
            },
            "source": {"capture": "test-fixture", "confidence": 1.0, "process_pid": 123},
        },
    }


def test_session_key_uses_segmented_base64url_identity():
    key = session_key("qianniu", "shop/a", "agent#1", "conv?x")
    assert key.startswith("v1/qianniu/")
    assert key.count("/") == 4
    assert "/" not in key.split("/")[2]
    assert session_key("qianniu", "shop/a", "agent#1", "conv?x") == key


def test_sqlite_store_creates_reliability_tables(tmp_path):
    store = SQLiteStore(tmp_path / "protocol.sqlite3")
    tables = {row[0] for row in store.connection.execute("SELECT name FROM sqlite_master WHERE type='table'")}
    assert {"sessions", "session_messages", "event_processing", "event_dead_letters", "audit_logs"} <= tables
    indexes = {row[0] for row in store.connection.execute("SELECT name FROM sqlite_master WHERE type='index'")}
    assert "uq_sessions_business_identity" in indexes
    assert "uq_platform_events_dedup_key" in indexes


def test_ingest_standard_event_creates_session_and_message(tmp_path):
    store = SQLiteStore(tmp_path / "events.sqlite3")
    service = store.ingestion
    envelope = _standard_event()
    result = service.ingest_standard(envelope)
    assert result.accepted is True
    assert result.duplicate is False
    assert result.session_id
    assert result.session_key.startswith("v1/qianniu/")
    session = store.get_session(result.session_id)
    assert session is not None
    assert session["account_id"] == "agent-001"
    assert session["revision"] == 1
    messages = store.list_session_messages(result.session_id)
    assert [message["text"] for message in messages] == ["测试消息"]
    assert store.get_event_status(envelope["event_id"]) == "done"


def test_duplicate_standard_event_has_no_side_effect(tmp_path):
    store = SQLiteStore(tmp_path / "duplicate.sqlite3")
    envelope = _standard_event()
    first = store.ingestion.ingest_standard(envelope)
    second = store.ingestion.ingest_standard(envelope)
    assert first.duplicate is False
    assert second.accepted is True
    assert second.duplicate is True
    assert second.session_id == first.session_id
    assert second.context_revision == first.context_revision
    assert len(store.list_session_messages(first.session_id)) == 1


def test_batch_api_returns_per_event_results():
    client = TestClient(app)
    first = _standard_event(conversation_id=f"conv-{uuid4().hex}", source_message_id=f"mid-{uuid4().hex}")
    second = _standard_event(conversation_id=f"conv-{uuid4().hex}", source_message_id=f"mid-{uuid4().hex}")
    response = client.post(
        "/v1/platform/events/batch",
        json={"batch_id": "b-test-001", "events": [first, second]},
        headers={"X-Collector-Id": "collector-test", "X-Shop-Id": "shop-001"},
    )
    assert response.status_code == 200
    body = response.json()
    assert body["batch_id"] == "b-test-001"
    assert body["accepted"] == [first["event_id"], second["event_id"]]
    assert body["duplicates"] == []
    assert body["rejected"] == []


def test_fact_only_batch_events_update_context_without_scheduling(monkeypatch):
    class SchedulerSpy:
        def __init__(self) -> None:
            self.submissions: list[tuple[str, int | None]] = []
            self.refreshes: list[tuple[str, int | None]] = []
            self.called = threading.Event()
            self.refreshed = threading.Event()

        async def submit(self, session_id: str, revision: int | None) -> None:
            self.submissions.append((session_id, revision))
            self.called.set()

        async def refresh_if_pending(self, session_id: str, revision: int | None = None) -> None:
            self.refreshes.append((session_id, revision))
            self.refreshed.set()

    scheduler = SchedulerSpy()
    monkeypatch.setattr(app.state, "decision_scheduler", scheduler)
    conversation_id = f"conv-fact-only-{uuid4().hex}"
    order = _fact_event(
        "platform.order.updated",
        "order",
        {"order_id": "synthetic-order-001", "status": "PAID"},
        event_id=f"evt-order-{uuid4().hex}",
    )
    logistics = _fact_event(
        "platform.logistics.updated",
        "logistics",
        {"order_id": "synthetic-order-001", "status": "IN_TRANSIT", "nodes": []},
        event_id=f"evt-logistics-{uuid4().hex}",
    )
    order["payload"]["conversation_id"] = conversation_id
    logistics["payload"]["conversation_id"] = conversation_id

    with TestClient(app) as client:
        response = client.post(
            "/v1/platform/events/batch",
            json={"events": [order, logistics]},
        )
        assert response.status_code == 200
        body = response.json()
        assert body["accepted"] == [order["event_id"], logistics["event_id"]]
        assert body["rejected"] == []
        assert scheduler.submissions == []
        assert scheduler.refreshed.wait(timeout=2)
        assert scheduler.refreshes
        assert all(revision is not None for _, revision in scheduler.refreshes)

        conversation = runtime.store.get_conversation(conversation_id)
        assert conversation is not None
        assert conversation["order_ids"] == ["synthetic-order-001"]
        assert conversation["facts"]["order"]["status"] == "PAID"
        assert conversation["facts"]["logistics"]["status"] == "IN_TRANSIT"
        order_row = runtime.store.get_event_row(order["event_id"])
        assert order_row is not None
        assert runtime.store.list_session_messages(order_row["session_id"]) == []

        message = _standard_event(
            conversation_id=f"conv-message-{uuid4().hex}",
            source_message_id=f"mid-{uuid4().hex}",
        )
        response = client.post("/v1/platform/events/batch", json={"events": [message]})
        assert response.status_code == 200
        assert response.json()["accepted"] == [message["event_id"]]
        assert scheduler.called.wait(timeout=2)
        assert len(scheduler.submissions) == 1


def test_batch_api_reports_schema_rejection_without_losing_valid_events():
    client = TestClient(app)
    valid = _standard_event(conversation_id=f"conv-{uuid4().hex}", source_message_id=f"mid-{uuid4().hex}")
    invalid = _standard_event(conversation_id=f"conv-{uuid4().hex}", source_message_id=f"mid-{uuid4().hex}")
    del invalid["payload"]["message"]["text"]
    response = client.post("/v1/platform/events/batch", json={"batch_id": "b-test-002", "events": [invalid, valid]})
    assert response.status_code == 200
    body = response.json()
    assert body["accepted"] == [valid["event_id"]]
    assert body["duplicates"] == []
    assert len(body["rejected"]) == 1
    assert body["rejected"][0]["event_id"] == invalid["event_id"]
    assert body["rejected"][0]["code"] in {"SCHEMA_INVALID", "VALIDATION_ERROR"}


def test_legacy_single_event_remains_compatible():
    client = TestClient(app)
    event_id = f"legacy-{uuid4().hex}"
    response = client.post(
        "/v1/platform/events",
        json={
            "event_id": event_id,
            "platform": "taobao",
            "shop_id": "shop-001",
            "conversation_id": f"legacy-{uuid4().hex}",
            "event_type": "message",
            "occurred_at": datetime.now(UTC).isoformat(),
            "buyer_id": "buyer-legacy",
            "operator_account": "agent-legacy",
            "message_text": "legacy message",
            "payload": {"source": "qianniu_local_collector", "mid": event_id},
        },
    )
    assert response.status_code == 200
    assert response.json()["accepted"] is True
    follow_up = client.post("/v1/platform/events", json={
        "event_id": event_id,
        "platform": "taobao",
        "shop_id": "shop-001",
        "conversation_id": "legacy-duplicate",
        "event_type": "message",
        "occurred_at": datetime.now(UTC).isoformat(),
        "message_text": "legacy message",
    })
    assert follow_up.status_code == 200
    assert follow_up.json()["duplicate"] is True


def test_session_resolve_is_deterministic_and_reports_ambiguous_without_account():
    client = TestClient(app)
    payload = {
        "platform": "qianniu",
        "shop_id": "shop-resolve",
        "account_id": "agent-resolve",
        "conversation_id": "conv-resolve",
    }
    first = client.post("/v1/sessions/resolve", json=payload)
    second = client.post("/v1/sessions/resolve", json=payload)
    assert first.status_code == 200 and second.status_code == 200
    assert first.json()["matched"] is True
    assert first.json()["session_id"] == second.json()["session_id"]
    assert first.json()["session_key"] == second.json()["session_key"]

    missing_account = client.post(
        "/v1/sessions/resolve",
        json={"platform": "qianniu", "shop_id": "shop-resolve", "conversation_id": "conv-resolve"},
    )
    assert missing_account.status_code == 200
    assert missing_account.json()["matched"] is False
    assert missing_account.json()["state"] == "ambiguous"


def test_dead_letter_records_invalid_processing_and_can_replay(tmp_path):
    store = SQLiteStore(tmp_path / "dead.sqlite3")
    envelope = _standard_event()
    result = store.ingestion.ingest_standard(envelope, process=False)
    assert result.accepted is True
    original = store.add_session_message

    def fail_message_processing(*args: object, **kwargs: object) -> bool:
        raise RuntimeError("forced processing failure")

    store.add_session_message = fail_message_processing  # type: ignore[method-assign]
    assert store.ingestion.process_event(envelope["event_id"]) is False
    assert store.get_event_status(envelope["event_id"]) == "dead"
    dead = store.list_dead_letters()
    assert len(dead) == 1
    assert dead[0]["event_id"] == envelope["event_id"]
    assert store.ingestion.replay_dead_letter(envelope["event_id"]) is False  # forced failure remains quarantined
    store.add_session_message = original  # type: ignore[method-assign]
    assert store.ingestion.replay_dead_letter(envelope["event_id"]) is True


def test_late_message_does_not_roll_session_revision_back(tmp_path):
    store = SQLiteStore(tmp_path / "late.sqlite3")
    now = datetime.now(UTC)
    new = _standard_event(occurred_at=now, sequence=2, source_message_id="mid-new")
    late = _standard_event(occurred_at=now - timedelta(seconds=30), sequence=1, source_message_id="mid-late")
    first = store.ingestion.ingest_standard(new)
    second = store.ingestion.ingest_standard(late)
    assert first.accepted and second.accepted
    session = store.get_session(first.session_id)
    messages = store.list_session_messages(first.session_id)
    assert session["revision"] == 2
    assert [message["occurred_at"] for message in messages] == sorted(message["occurred_at"] for message in messages)


def _fact_event(message_type: str, fact_key: str, fact: object, *, event_id: str) -> dict:
    occurred = datetime.now(UTC)
    return {
        "schema_version": "1.0",
        "event_id": event_id,
        "message_type": message_type,
        "producer": "test-collector",
        "producer_instance": "vm-facts",
        "trace_id": f"trace-{event_id}",
        "causation_id": None,
        "occurred_at": occurred.isoformat(),
        "sent_at": occurred.isoformat(),
        "sequence": 1,
        "idempotency_key": f"facts|{event_id}",
        "payload": {
            "platform": "qianniu",
            "shop_id": "shop-facts",
            "account_id": "agent-facts",
            "conversation_id": "conversation-facts",
            fact_key: fact,
        },
    }


def test_nested_order_fact_is_projected_and_associated(tmp_path, caplog):
    store = SQLiteStore(tmp_path / "order-fact.sqlite3")
    event = _fact_event(
        "platform.order.updated",
        "order",
        {
            "order_id": "order-001",
            "status": "WAIT_SELLER_SEND_GOODS",
            "product_ids": ["sku-1", 0, None, "sku-2", "sku-1"],
            "amount": 128.5,
            "customer_text": "private customer note",
            "cookies": {"session": "must-not-survive"},
            "order_item_ids": ["item-1"],
        },
        event_id="evt-order-fact",
    )

    with caplog.at_level(logging.INFO):
        result = store.ingestion.ingest_standard(event)

    assert result.accepted is True
    assert "private customer note" not in caplog.text
    assert "must-not-survive" not in caplog.text
    assert result.association_status == "confirmed"
    conversation = store.get_conversation("conversation-facts")
    assert conversation is not None
    assert conversation["order_ids"] == ["order-001"]
    assert conversation["product_ids"] == ["sku-1", "0", "sku-2"]
    assert conversation["facts"]["order"] == {
        "kind": "order",
        "order_id": "order-001",
        "status": "WAIT_SELLER_SEND_GOODS",
        "product_ids": ["sku-1", "0", "sku-2"],
        "amount": 128.5,
        "pay_time": "",
        "created_at": "",
        "items": [],
    }
    assert "private customer note" not in str(conversation)
    assert "must-not-survive" not in str(conversation)
    assert "order_item_ids" not in conversation["facts"]["order"]


def test_nested_logistics_fact_projects_only_valid_nodes(tmp_path, caplog):
    store = SQLiteStore(tmp_path / "logistics-fact.sqlite3")
    event = _fact_event(
        "platform.logistics.updated",
        "logistics",
        {
            "order_id": "order-002",
            "company": "Example Express",
            "status": "IN_TRANSIT",
            "mail_no": "tracking-002",
            "nodes": [
                {"time": "2026-11-27T10:00:00Z", "description": "Departed sorting center"},
                {"time": 42, "description": {"unexpected": "value"}},
                None,
                "malformed node",
            ],
            "raw_response": {"cookie": "do-not-store", "token": "do-not-store"},
        },
        event_id="evt-logistics-fact",
    )

    with caplog.at_level(logging.INFO):
        result = store.ingestion.ingest_standard(event)

    assert result.accepted is True
    conversation = store.get_conversation("conversation-facts")
    assert conversation is not None
    assert "do-not-store" not in caplog.text
    assert "raw_response" not in caplog.text
    assert conversation["order_ids"] == ["order-002"]
    assert conversation["facts"]["logistics"] == {
        "kind": "logistics",
        "order_id": "order-002",
        "company": "Example Express",
        "status": "IN_TRANSIT",
        "mail_no": "tracking-002",
        "nodes": [{"time": "2026-11-27T10:00:00Z", "description": "Departed sorting center"}],
    }
    assert "do-not-store" not in str(conversation)
    assert "raw_response" not in str(conversation)


@pytest.mark.parametrize(
    ("message_type", "fact_key", "fact"),
    [
        ("platform.order.updated", "order", None),
        ("platform.order.updated", "order", []),
        ("platform.order.updated", "order", {"order_id": "  "}),
        ("platform.order.updated", "order", {"order_id": 123}),
        ("platform.logistics.updated", "logistics", None),
        ("platform.logistics.updated", "logistics", []),
        ("platform.logistics.updated", "logistics", {"order_id": ""}),
        ("platform.logistics.updated", "logistics", {"order_id": {"value": "order-1"}}),
    ],
)
def test_malformed_required_fact_is_rejected_without_persisting(tmp_path, message_type, fact_key, fact):
    store = SQLiteStore(tmp_path / f"malformed-{uuid4().hex}.sqlite3")
    event = _fact_event(message_type, fact_key, fact, event_id=f"evt-bad-{uuid4().hex}")

    with pytest.raises(EventValidationError, match="order_id is required"):
        store.ingestion.ingest_standard(event)

    assert store.get_event_row(event["event_id"]) is None
    assert store.get_conversation("conversation-facts") is None


def test_malformed_optional_fact_values_are_ignored(tmp_path):
    store = SQLiteStore(tmp_path / "malformed-optional.sqlite3")
    event = _fact_event(
        "platform.order.updated",
        "order",
        {
            "order_id": "order-003",
            "status": {"raw": "not text"},
            "product_ids": [True, None, {"id": "do-not-copy"}, " sku-3 "],
            "amount": float("nan"),
            "cookie": "do-not-copy",
        },
        event_id="evt-malformed-optional",
    )

    result = store.ingestion.ingest_standard(event)

    assert result.accepted is True
    conversation = store.get_conversation("conversation-facts")
    assert conversation is not None
    assert conversation["facts"]["order"] == {
        "kind": "order",
        "order_id": "order-003",
        "status": "",
        "product_ids": ["sku-3"],
        "amount": None,
        "pay_time": "",
        "created_at": "",
        "items": [],
    }
    assert "do-not-copy" not in str(conversation)


def test_order_card_fields_are_projected_with_whitelist(tmp_path):
    store = SQLiteStore(tmp_path / "order-card.sqlite3")
    event = _fact_event(
        "platform.order.updated",
        "order",
        {
            "order_id": "order-card-001",
            "status": "WAIT_SELLER_SEND_GOODS",
            "product_ids": ["1078791908510"],
            "amount": 10.0,
            "pay_time": "2026-12-24 21:35:18",
            "created_at": "2026-12-24 21:35:14",
            "items": [
                {
                    "product_id": 1078791908510,
                    "title": "测试商品",
                    "price": 10.0,
                    "quantity": 1,
                    "picUrl": "https://example.invalid/private.png",
                },
                {"product_id": "", "title": "no id"},
                {"product_id": "sku-2", "price": float("nan"), "quantity": True},
                "malformed item",
            ],
            "receiverAddress": "private address",
            "receiverName": "private name",
            "operators": [{"action": "private operator action"}],
        },
        event_id="evt-order-card",
    )

    result = store.ingestion.ingest_standard(event)

    assert result.accepted is True
    conversation = store.get_conversation("conversation-facts")
    assert conversation is not None
    assert conversation["facts"]["order"] == {
        "kind": "order",
        "order_id": "order-card-001",
        "status": "WAIT_SELLER_SEND_GOODS",
        "product_ids": ["1078791908510"],
        "amount": 10.0,
        "pay_time": "2026-12-24 21:35:18",
        "created_at": "2026-12-24 21:35:14",
        "items": [
            {
                "product_id": "1078791908510",
                "title": "测试商品",
                "price": 10.0,
                "quantity": 1,
            },
            {
                "product_id": "sku-2",
                "title": "",
                "price": None,
                "quantity": None,
            },
        ],
    }
    stored = str(conversation)
    for forbidden in ("private address", "private name", "private operator action", "picUrl"):
        assert forbidden not in stored


def test_order_ids_from_payload_and_fact_deduplicate_and_multiple_are_ambiguous(tmp_path):
    store = SQLiteStore(tmp_path / "order-association.sqlite3")
    event = _fact_event(
        "platform.order.updated",
        "order",
        {"order_id": "order-002", "product_ids": ["sku-2"]},
        event_id="evt-multiple-order-fact",
    )
    event["payload"]["order_ids"] = ["order-001", "order-002", "order-001", "", None, True]
    event["payload"]["order_item_ids"] = ["item-1", "item-1", {"id": "ignored"}, True]
    event["payload"]["product_ids"] = ["sku-1", "sku-2", "sku-1"]

    result = store.ingestion.ingest_standard(event)

    assert result.association_status == "ambiguous"
    conversation = store.get_conversation("conversation-facts")
    assert conversation is not None
    assert conversation["order_ids"] == ["order-001", "order-002"]
    assert conversation["order_item_ids"] == ["item-1"]
    assert conversation["product_ids"] == ["sku-1", "sku-2"]
    assert conversation["association_status"] == "ambiguous"


def test_conversation_merges_order_logistics_and_message_facts(tmp_path):
    store = SQLiteStore(tmp_path / "fact-merge.sqlite3")
    order_event = _fact_event(
        "platform.order.updated",
        "order",
        {"order_id": "order-004", "status": "PAID", "product_ids": ["sku-4"], "amount": 49.9},
        event_id="evt-merge-order",
    )
    logistics_event = _fact_event(
        "platform.logistics.updated",
        "logistics",
        {
            "order_id": "order-004",
            "company": "Example Express",
            "status": "SHIPPED",
            "mail_no": "tracking-004",
            "nodes": [],
        },
        event_id="evt-merge-logistics",
    )
    message_event = _standard_event(
        event_id="evt-merge-message",
        shop_id="shop-facts",
        account_id="agent-facts",
        conversation_id="conversation-facts",
    )

    order_result = store.ingestion.ingest_standard(order_event)
    logistics_result = store.ingestion.ingest_standard(logistics_event)
    store.ingestion.ingest_standard(message_event)

    assert order_result.association_status == "confirmed"
    assert logistics_result.association_status == "confirmed"
    conversation = store.get_conversation("conversation-facts")
    assert conversation is not None
    assert conversation["facts"]["order"]["status"] == "PAID"
    assert conversation["facts"]["logistics"]["status"] == "SHIPPED"
    assert conversation["order_ids"] == ["order-004"]
    assert conversation["product_ids"] == ["sku-4"]
    assert conversation["last_message"] == "测试消息"


def test_conversation_keeps_prior_order_and_facts_on_later_factless_event(tmp_path):
    store = SQLiteStore(tmp_path / "fact-preserve.sqlite3")
    first = _fact_event(
        "platform.order.updated",
        "order",
        {"order_id": "order-005", "status": "PAID", "product_ids": ["sku-5"], "amount": 75},
        event_id="evt-preserve-order",
    )
    second = _fact_event(
        "platform.order.updated",
        "order",
        {"order_id": "order-006", "status": "REFUNDED", "product_ids": ["sku-6"], "amount": 20},
        event_id="evt-preserve-order-two",
    )
    unrelated_message = _standard_event(
        event_id="evt-preserve-message",
        shop_id="shop-facts",
        account_id="agent-facts",
        conversation_id="conversation-facts",
    )

    store.ingestion.ingest_standard(first)
    store.ingestion.ingest_standard(second)
    store.ingestion.ingest_standard(unrelated_message)

    conversation = store.get_conversation("conversation-facts")
    assert conversation is not None
    assert conversation["order_ids"] == ["order-005", "order-006"]
    assert conversation["association_status"] == "ambiguous"
    assert conversation["facts"]["order"]["order_id"] == "order-006"
    assert "logistics" not in conversation["facts"]


def test_conversations_are_isolated_by_shop_and_account(tmp_path):
    store = SQLiteStore(tmp_path / "scoped-conversations.sqlite3")
    conversation_id = f"conv-{uuid4().hex}"
    variants = [
        ("shop-a", "agent-a", "店铺A客服A"),
        ("shop-b", "agent-a", "店铺B客服A"),
        ("shop-a", "agent-b", "店铺A客服B"),
    ]
    for shop_id, account_id, text in variants:
        store.ingestion.ingest_standard(
            _standard_event(
                shop_id=shop_id,
                account_id=account_id,
                conversation_id=conversation_id,
                text=text,
            )
        )

    for shop_id, account_id, text in variants:
        conversation = store.get_conversation(
            conversation_id,
            platform="qianniu",
            shop_id=shop_id,
            account_id=account_id,
        )
        assert conversation is not None
        assert conversation["shop_id"] == shop_id
        assert conversation["operator_account"] == account_id
        assert conversation["last_message"] == text

    assert store.get_conversation("conversation-unknown") is None
    assert (
        store.get_conversation(
            conversation_id,
            platform="qianniu",
            shop_id="shop-a",
            account_id="agent-c",
        )
        is None
    )
    assert (
        store.get_conversation(conversation_id, platform="qianniu", shop_id="shop-a")
        is None
    )
    unique = store.get_conversation(conversation_id, platform="qianniu", shop_id="shop-b")
    assert unique is not None and unique["last_message"] == "店铺B客服A"


def test_legacy_conversation_table_is_migrated_with_scope(tmp_path):
    path = tmp_path / "legacy-conversation.sqlite3"
    connection = sqlite3.connect(path)
    connection.execute(
        """
        CREATE TABLE conversations (
            conversation_id TEXT PRIMARY KEY,
            revision INTEGER NOT NULL,
            payload TEXT NOT NULL
        )
        """
    )
    connection.execute(
        "INSERT INTO conversations (conversation_id, revision, payload) VALUES (?, ?, ?)",
        (
            "conv-legacy",
            3,
            '{"platform": "qianniu", "shop_id": "shop-legacy", '
            '"operator_account": "agent-legacy", "last_message": "旧会话"}',
        ),
    )
    connection.commit()
    connection.close()

    store = SQLiteStore(path)
    scoped = store.get_conversation(
        "conv-legacy",
        platform="qianniu",
        shop_id="shop-legacy",
        account_id="agent-legacy",
    )
    assert scoped is not None
    assert scoped["last_message"] == "旧会话"
    assert store.get_conversation("conv-legacy")["last_message"] == "旧会话"


def test_customer_profile_is_projected_whitelisted_and_merged(tmp_path):
    store = SQLiteStore(tmp_path / "customer-profile.sqlite3")
    conversation_id = f"conv-{uuid4().hex}"
    store.ingestion.ingest_standard(_standard_event(conversation_id=conversation_id, text="你好"))

    update = _standard_event(event_id="evt-profile-one", conversation_id=conversation_id)
    update["message_type"] = "platform.customer.updated"
    update["payload"].pop("message")
    update["payload"]["customer"] = {
        "buyer_nick": "买家昵称",
        "level": "V3",
        "order_count": 7,
        "tags": ["老客", "复购", "老客"],
        "phone": "13800000000",
        "receiver_address": "隐私地址",
        "profile": {
            "member_level": "gold",
            "total_orders": 9,
            "buyer_nick": "顾客昵称",
            "phone": "13900000000",
        },
    }
    store.ingestion.ingest_standard(update)

    lookup = {
        "platform": "qianniu",
        "shop_id": "shop-001",
        "account_id": "agent-001",
    }
    conversation = store.get_conversation(conversation_id, **lookup)
    assert conversation is not None
    assert conversation["last_message"] == "你好"
    assert conversation["customer_profile"] == {
        "buyer_nick": "顾客昵称",
        "level": "V3",
        "member_level": "gold",
        "order_count": 7,
        "total_orders": 9,
        "tags": ["老客", "复购"],
    }
    serialized = str(conversation)
    for forbidden in ("13800000000", "13900000000", "隐私地址", "phone", "receiver_address"):
        assert forbidden not in serialized

    merge = _standard_event(event_id="evt-profile-two", conversation_id=conversation_id)
    merge["message_type"] = "platform.customer.updated"
    merge["payload"].pop("message")
    merge["payload"]["customer"] = {"tags": ["VIP"], "phone": "13700000000"}
    store.ingestion.ingest_standard(merge)

    merged = store.get_conversation(conversation_id, **lookup)
    assert merged is not None
    assert merged["customer_profile"] == {
        "buyer_nick": "顾客昵称",
        "level": "V3",
        "member_level": "gold",
        "order_count": 7,
        "total_orders": 9,
        "tags": ["VIP"],
    }


def test_native_customer_profile_payload_is_projected_and_merged(tmp_path):
    store = SQLiteStore(tmp_path / "native-customer-profile.sqlite3")
    conversation_id = f"conv-{uuid4().hex}"
    store.ingestion.ingest_standard(_standard_event(conversation_id=conversation_id, text="你好"))

    update = _standard_event(event_id="evt-native-profile", conversation_id=conversation_id)
    update["message_type"] = "platform.customer.updated"
    update["payload"].pop("message")
    update["payload"]["customer_profile"] = {
        "buyer_nick": "cntaobaotb000000002",
        "sns_nick": "tb000000002",
        "nickname": "ming",
        "member_level": "vip",
        "order_count": 3,
        "tags": ["loyal", "vip"],
        "phone": "13800000000",
        "receiver_address": "隐私地址",
    }
    store.ingestion.ingest_standard(update)

    conversation = store.get_conversation(
        conversation_id,
        platform="qianniu",
        shop_id="shop-001",
        account_id="agent-001",
    )
    assert conversation is not None
    assert conversation["customer_profile"] == {
        "buyer_nick": "cntaobaotb000000002",
        "sns_nick": "tb000000002",
        "nickname": "ming",
        "member_level": "vip",
        "order_count": 3,
        "tags": ["loyal", "vip"],
    }
    serialized = str(conversation)
    assert "13800000000" not in serialized
    assert "隐私地址" not in serialized


def test_conversation_update_tolerates_malformed_prior_fact_state(tmp_path):
    store = SQLiteStore(tmp_path / "malformed-prior-facts.sqlite3")
    store.connection.execute(
        "INSERT INTO conversations (conversation_id, revision, payload) VALUES (?, ?, ?)",
        ("conversation-facts", 1, '{"facts": ["malformed"], "order_ids": ["order-007"]}'),
    )
    store.connection.commit()
    event = _fact_event(
        "platform.logistics.updated",
        "logistics",
        {"order_id": "order-007", "status": "DELIVERED", "nodes": []},
        event_id="evt-repair-prior-facts",
    )

    result = store.ingestion.ingest_standard(event)

    assert result.accepted is True
    conversation = store.get_conversation("conversation-facts")
    assert conversation is not None
    assert conversation["facts"] == {
        "logistics": {
            "kind": "logistics",
            "order_id": "order-007",
            "company": "",
            "status": "DELIVERED",
            "mail_no": "",
            "nodes": [],
        }
    }
    assert conversation["order_ids"] == ["order-007"]


def test_list_session_messages_returns_latest_window_in_chronological_order(tmp_path):
    store = SQLiteStore(tmp_path / "latest-messages.sqlite3")
    start = datetime.now(UTC)
    conversation_id = f"conv-{uuid4().hex}"
    for index in range(5):
        store.ingestion.ingest_standard(
            _standard_event(
                conversation_id=conversation_id,
                text=f"消息-{index}",
                sequence=index,
                occurred_at=start + timedelta(seconds=index),
            )
        )
    session = store.get_session_by_identity("qianniu", "shop-001", "agent-001", conversation_id)
    assert session is not None
    messages = store.list_session_messages(session["session_id"], limit=3)
    assert [message["text"] for message in messages] == ["消息-2", "消息-3", "消息-4"]


def test_conversation_clears_attachments_on_next_message_and_preserves_buyer(tmp_path):
    store = SQLiteStore(tmp_path / "attachments-buyer.sqlite3")
    conversation_id = f"conv-{uuid4().hex}"
    with_image = _standard_event(conversation_id=conversation_id, text="看图")
    with_image["payload"]["message"]["attachments"] = [
        {
            "attachment_id": "att_fixture_0001",
            "content_type": "image/jpeg",
            "uri": "https://example.invalid/private-image.jpg",
        }
    ]
    store.ingestion.ingest_standard(with_image)
    conversation = store.get_conversation(conversation_id)
    assert conversation is not None
    assert conversation["buyer_id"] == "buyer-001"
    assert len(conversation["attachments"]) == 1

    next_message = _standard_event(conversation_id=conversation_id, text="看到了", sequence=2)
    store.ingestion.ingest_standard(next_message)
    conversation = store.get_conversation(conversation_id)
    assert conversation is not None
    assert conversation["attachments"] == []
    assert conversation["last_message"] == "看到了"

    outbound = _standard_event(conversation_id=conversation_id, text="您好", sequence=3)
    outbound["payload"]["actor"] = {"type": "agent", "id": "agent-001"}
    store.ingestion.ingest_standard(outbound)
    conversation = store.get_conversation(conversation_id)
    assert conversation is not None
    assert conversation["buyer_id"] == "buyer-001"


def test_attachment_aliases_are_normalized_and_url_credentials_stripped(tmp_path):
    store = SQLiteStore(tmp_path / "attachment-normalize.sqlite3")
    conversation_id = f"conv-{uuid4().hex}"
    event = _standard_event(conversation_id=conversation_id, text="")
    event["payload"]["message"]["attachments"] = [
        {
            "url": "https://cdn.example.invalid/path/photo.jpg?token=secret&sign=abc",
            "mime_type": "image/jpeg",
            "file_name": "photo.jpg",
        }
    ]
    store.ingestion.ingest_standard(event)

    conversation = store.get_conversation(
        conversation_id,
        platform="qianniu",
        shop_id="shop-001",
        account_id="agent-001",
    )
    assert conversation is not None
    attachment = conversation["attachments"][0]
    assert attachment["attachment_id"].startswith("att_")
    assert len(attachment["attachment_id"]) == 36
    assert attachment["content_type"] == "image/jpeg"
    assert attachment["uri"] == "https://cdn.example.invalid/path/photo.jpg"
    assert attachment["file_name"] == "photo.jpg"
    assert "secret" not in str(conversation)
    assert "sign=abc" not in str(conversation)

    session = store.get_session_by_identity(
        "qianniu", "shop-001", "agent-001", conversation_id
    )
    assert session is not None
    messages = store.list_session_messages(session["session_id"])
    assert messages[-1]["attachments"][0]["uri"] == "https://cdn.example.invalid/path/photo.jpg"


def test_facts_by_order_preserves_multiple_orders_and_ignores_stale_updates(tmp_path):
    store = SQLiteStore(tmp_path / "facts-by-order.sqlite3")
    now = datetime.now(UTC)
    first = _fact_event(
        "platform.order.updated",
        "order",
        {"order_id": "order-001", "status": "PAID", "product_ids": ["sku-1"]},
        event_id="evt-order-one",
    )
    first["occurred_at"] = (now - timedelta(seconds=10)).isoformat()
    second = _fact_event(
        "platform.order.updated",
        "order",
        {"order_id": "order-002", "status": "SHIPPED", "product_ids": ["sku-2"]},
        event_id="evt-order-two",
    )
    second["occurred_at"] = now.isoformat()
    stale = _fact_event(
        "platform.order.updated",
        "order",
        {"order_id": "order-001", "status": "REFUNDED"},
        event_id="evt-order-stale",
    )
    stale["occurred_at"] = (now - timedelta(seconds=60)).isoformat()
    store.ingestion.ingest_standard(first)
    store.ingestion.ingest_standard(second)
    store.ingestion.ingest_standard(stale)

    conversation = store.get_conversation("conversation-facts")
    assert conversation is not None
    assert conversation["facts_by_order"]["order-001"]["order"]["status"] == "PAID"
    assert conversation["facts_by_order"]["order-002"]["order"]["status"] == "SHIPPED"
    assert conversation["facts"]["order"]["order_id"] == "order-002"
    assert conversation["facts"]["order"]["status"] == "SHIPPED"
