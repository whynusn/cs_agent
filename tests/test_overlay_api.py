from uuid import uuid4

from fastapi import WebSocket
from fastapi.testclient import TestClient

from cs_agent.main import app, runtime
from cs_agent.overlay.hub import OverlayHub


def test_overlay_http_action_acknowledges_push():
    client = TestClient(app)
    session_id = "overlay-session-test"
    push = runtime.store.save_overlay_push(
        session_id=session_id,
        session_key="v1/qianniu/dGVzdA/dGVzdA/dGVzdA",
        decision_id=None,
        payload={
            "type": "decision",
            "push_id": "push_test_action",
            "session_id": session_id,
            "session_key": "v1/qianniu/dGVzdA/dGVzdA/dGVzdA",
            "decision_id": None,
            "sequence": 999,
            "replace_key": f"{session_id}:999",
            "decision": {"reply_draft": "测试草稿"},
        },
        expires_at=None,
    )
    # The database identity/sequence are authoritative. A client fixture cannot
    # inject a large sequence (999) that suppresses newer pushes during replay.
    assert push["payload"]["push_id"] == push["push_id"]
    assert push["payload"]["sequence"] == push["sequence"]
    replayed = runtime.store.list_overlay_pushes(push["session_key"], 0)
    assert replayed[-1]["payload"]["push_id"] == push["push_id"]
    assert replayed[-1]["payload"]["sequence"] == push["sequence"]
    response = client.post(f"/v1/overlay/pushes/{push['push_id']}/action", json={"action": "confirm"})
    assert response.status_code == 200
    assert response.json()["accepted"] is True
    repeat = client.post(f"/v1/overlay/pushes/{push['push_id']}/action", json={"action": "dismiss"})
    assert repeat.status_code == 404


def test_overlay_recent_cache_and_websocket_sync_reconcile_missing_pushes():
    client = TestClient(app)
    session_id = f"recent-cache-{uuid4().hex}"
    session_key = f"v1/qianniu/{session_id}"
    runtime.store.create_session(
        session_id=session_id,
        session_key=session_key,
        platform="qianniu",
        shop_id="shop-test",
        account_id="agent-test",
        conversation_id=session_id,
        state="active",
        payload={},
    )
    runtime.store.bump_session_revision(session_id)
    runtime.store.bump_session_revision(session_id)
    first = runtime.store.save_overlay_push(
        session_id=session_id,
        session_key=session_key,
        decision_id=None,
        payload={"type": "decision", "decision": {"reply_draft": "第一条", "context_revision": 1}},
        expires_at=None,
    )
    second = runtime.store.save_overlay_push(
        session_id=session_id,
        session_key=session_key,
        decision_id=None,
        payload={"type": "decision", "decision": {"reply_draft": "第二条", "context_revision": 2}},
        expires_at=None,
    )

    response = client.get("/v1/overlay/recent-cache?limit=100")
    assert response.status_code == 200
    body = response.json()
    item = next(entry for entry in body["items"] if entry["session_key"] == session_key)
    assert item["latest_push_sequence"] == second["sequence"]
    assert item["revision"] >= 2
    assert item["latest_push"]["push_id"] == second["push_id"]
    assert item["latest_push"]["decision"]["reply_draft"] == "第二条"

    with client.websocket_connect(
        f"/v1/overlay/ws?session_key={session_key}&last_sequence={second['sequence']}"
    ) as websocket:
        websocket.send_json(
            {"type": "sync", "sessions": [{"session_key": session_key, "last_sequence": 0}]}
        )
        replay_first = websocket.receive_json()
        replay_second = websocket.receive_json()
        complete = websocket.receive_json()
        assert replay_first["push_id"] == first["push_id"]
        assert replay_second["push_id"] == second["push_id"]
        assert complete["type"] == "sync_complete"
        assert complete["sent_pushes"] == 2


def test_overlay_token_accepts_header_with_query_fallback(monkeypatch):
    monkeypatch.setenv("CS_AGENT_OVERLAY_TOKEN", "overlay-secret")
    client = TestClient(app)

    denied = client.get("/v1/overlay/pushes")
    assert denied.status_code == 401
    header_http = client.get("/v1/overlay/pushes", headers={"X-Overlay-Token": "overlay-secret"})
    assert header_http.status_code == 200
    bearer_http = client.get(
        "/v1/overlay/pushes", headers={"Authorization": "Bearer overlay-secret"}
    )
    assert bearer_http.status_code == 200
    query_http = client.get("/v1/overlay/pushes?token=overlay-secret")
    assert query_http.status_code == 200

    with client.websocket_connect(
        f"/v1/overlay/ws?last_cursor={runtime.store.max_push_cursor()}",
        headers={"X-Overlay-Token": "overlay-secret"},
    ) as websocket:
        websocket.send_json({"type": "ping"})
        pong = websocket.receive_json()
        assert pong["type"] == "pong"


def test_overlay_push_sequence_uses_monotonic_counter_after_cleanup():
    session_id = f"counter-session-{uuid4().hex}"
    session_key = f"v1/qianniu/{session_id}"
    first = runtime.store.save_overlay_push(
        session_id=session_id,
        session_key=session_key,
        decision_id=None,
        payload={"type": "decision", "decision": {"reply_draft": "one"}},
        expires_at=None,
    )
    with runtime.store.connection:
        runtime.store.connection.execute(
            "DELETE FROM overlay_pushes WHERE session_id = ?", (session_id,)
        )
    second = runtime.store.save_overlay_push(
        session_id=session_id,
        session_key=session_key,
        decision_id=None,
        payload={"type": "decision", "decision": {"reply_draft": "two"}},
        expires_at=None,
    )
    assert second["sequence"] == first["sequence"] + 1


def test_overlay_hub_publishes_to_matching_and_wildcard_clients():
    class FakeWebSocket:
        def __init__(self) -> None:
            self.messages: list[dict] = []

        async def accept(self) -> None:
            return None

        async def send_json(self, message: dict) -> None:
            self.messages.append(message)

    async def scenario() -> None:
        hub = OverlayHub()
        session_client = FakeWebSocket()
        wildcard_client = FakeWebSocket()
        await hub.connect(session_client, "v1/qianniu/a/b/c")  # type: ignore[arg-type]
        await hub.connect(wildcard_client, "*")  # type: ignore[arg-type]
        delivered = await hub.publish({"push_id": "p1", "session_key": "v1/qianniu/a/b/c"})
        assert delivered == 2
        assert session_client.messages == [{"push_id": "p1", "session_key": "v1/qianniu/a/b/c"}]
        assert wildcard_client.messages == [{"push_id": "p1", "session_key": "v1/qianniu/a/b/c"}]
        assert hub.connection_count() == 2
        await hub.disconnect(session_client, "v1/qianniu/a/b/c")  # type: ignore[arg-type]
        assert hub.connection_count() == 1

    import asyncio

    asyncio.run(scenario())


def _unused_websocket_type(_: WebSocket) -> None:
    """Keep the FastAPI WebSocket import tied to protocol integration."""
