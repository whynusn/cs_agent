from datetime import UTC, datetime, timedelta
from uuid import uuid4

from fastapi.testclient import TestClient

from cs_agent.ingestion.sessions import session_key
from cs_agent.main import app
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
