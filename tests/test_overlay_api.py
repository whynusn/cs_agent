from fastapi import WebSocket
from fastapi.testclient import TestClient

from cs_agent.main import app, runtime
from cs_agent.services.overlay import OverlayHub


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
    response = client.post(f"/v1/overlay/pushes/{push['push_id']}/action", json={"action": "confirm"})
    assert response.status_code == 200
    assert response.json()["accepted"] is True
    repeat = client.post(f"/v1/overlay/pushes/{push['push_id']}/action", json={"action": "dismiss"})
    assert repeat.status_code == 404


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
