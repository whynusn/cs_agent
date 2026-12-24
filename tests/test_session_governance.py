from datetime import UTC, datetime
from uuid import uuid4

from fastapi.testclient import TestClient

from cs_agent.main import app
from cs_agent.storage.sqlite import SQLiteStore


def _event(
    *,
    buyer_id: str,
    conversation_id: str | None,
    text: str,
    account_id: str = "agent-001",
    shop_id: str = "shop-prov-test",
) -> dict:
    now = datetime.now(UTC).isoformat()
    payload = {
        "platform": "qianniu",
        "shop_id": shop_id,
        "account_id": account_id,
        "buyer_id": buyer_id,
        "actor": {"type": "customer", "id": buyer_id},
        "message": {
            "source_message_id": f"mid-{uuid4().hex}",
            "type": "text",
            "text": text,
            "attachments": [],
        },
        "source": {"capture": "test", "confidence": 1.0},
    }
    if conversation_id is not None:
        payload["conversation_id"] = conversation_id
    return {
        "schema_version": "1.0",
        "event_id": f"evt_{uuid4().hex}",
        "message_type": "platform.message.created",
        "producer": "test-collector",
        "producer_instance": "vm-prov",
        "idempotency_key": f"idem-{uuid4().hex}",
        "occurred_at": now,
        "sent_at": now,
        "sequence": 1,
        "payload": payload,
    }


def test_provisional_sessions_are_stable_per_buyer(tmp_path):
    store = SQLiteStore(tmp_path / "prov.sqlite3")
    service = store.ingestion
    r1 = service.ingest_standard(_event(buyer_id="buyer-A", conversation_id=None, text="第一句"))
    r2 = service.ingest_standard(_event(buyer_id="buyer-A", conversation_id=None, text="第二句"))
    r3 = service.ingest_standard(_event(buyer_id="buyer-B", conversation_id=None, text="别人发言"))

    assert r1.session_id == r2.session_id
    assert r1.session_state == "provisional"
    assert r3.session_id != r1.session_id
    assert [m["text"] for m in store.list_session_messages(r1.session_id)] == ["第一句", "第二句"]


def test_provisional_promotes_in_place_to_real_conversation(tmp_path):
    store = SQLiteStore(tmp_path / "promote.sqlite3")
    service = store.ingestion
    real_cid = f"{2218407736478}.1-{2223362706600}.1#11001@cntaobao"

    r1 = service.ingest_standard(_event(buyer_id="2218407736478", conversation_id=None, text="前面缺cid"))
    r2 = service.ingest_standard(_event(buyer_id="2218407736478", conversation_id=None, text="补充一句"))
    r3 = service.ingest_standard(
        _event(buyer_id="2218407736478", conversation_id=real_cid, text="现在带上了会话号")
    )
    r4 = service.ingest_standard(
        _event(buyer_id="2218407736478", conversation_id=real_cid, text="后续正常消息")
    )

    assert r1.session_id == r2.session_id == r3.session_id == r4.session_id
    assert r3.session_state == "active"
    assert r3.session_key == r4.session_key
    session = store.get_session(r3.session_id)
    assert session["conversation_id"] == real_cid
    assert session["state"] == "active"
    assert int(session["revision"]) == 4
    texts = [m["text"] for m in store.list_session_messages(r3.session_id)]
    assert texts == ["前面缺cid", "补充一句", "现在带上了会话号", "后续正常消息"]

    # An event still missing cid after promotion falls back to the known buyer active session.
    r5 = service.ingest_standard(_event(buyer_id="2218407736478", conversation_id=None, text="又漏cid了"))
    assert r5.session_id == r3.session_id
    assert r5.session_state == "active"


def test_router_does_not_schedule_llm_for_provisional_sessions(monkeypatch):
    scheduled: list[tuple[str | None, int | None]] = []

    def fake_schedule(request, session_id, revision=None):
        scheduled.append((session_id, revision))

    monkeypatch.setattr("cs_agent.api.routers.ingestion.schedule_decision", fake_schedule)
    monkeypatch.delenv("CS_AGENT_COLLECTOR_TOKEN", raising=False)
    monkeypatch.delenv("CS_AGENT_COLLECTOR_IDS", raising=False)
    monkeypatch.delenv("CS_AGENT_COLLECTOR_SHOP_ID", raising=False)
    client = TestClient(app)
    shop_id = f"shop-{uuid4().hex[:8]}"

    provisional_events = [
        _event(buyer_id="buyer-p1", conversation_id=None, text=f"缺cid-{idx}", shop_id=shop_id)
        for idx in range(3)
    ]
    active_events = [
        _event(
            buyer_id="buyer-p1",
            conversation_id=f"cid-{uuid4().hex}",
            text="正常会话",
            shop_id=shop_id,
        )
    ]
    response = client.post(
        "/v1/platform/events/batch",
        json={"batch_id": f"b-{uuid4().hex}", "events": provisional_events + active_events},
    )
    assert response.status_code == 200
    assert len(response.json()["accepted"]) == 4
    # Only the single active-conversation message should schedule an LLM decision.
    assert len(scheduled) == 1
