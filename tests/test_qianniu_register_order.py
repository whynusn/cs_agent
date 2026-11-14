"""Regression: the register response future must be bound to the sent mid."""

from __future__ import annotations

import asyncio
import contextlib
import json

from cs_agent.connectors.qianniu_direct_ws import QianniuDirectWsConnector


class FakeWebSocket:
    def __init__(self) -> None:
        self.sent: list[dict] = []
        self.closed = False

    async def send(self, payload) -> None:
        text = payload.decode("utf-8") if isinstance(payload, bytes) else payload
        self.sent.append(json.loads(text))

    async def close(self) -> None:
        self.closed = True

    def __aiter__(self):
        return self

    async def __anext__(self):
        raise StopAsyncIteration


def test_register_uses_pre_registered_mid(monkeypatch) -> None:
    connector = QianniuDirectWsConnector(object(), http_timeout=0.2)
    fake = FakeWebSocket()
    connector._websocket = fake

    async def fake_load() -> None:
        connector._cookies = {"unb": "seller-1", "_nk_": "cntaobaoKeFu"}
        connector._own_id = "seller-1"
        connector._own_nick = "cntaobaoKeFu"

    async def fake_token() -> str:
        return "token-abc"

    async def fake_connect(*_args, **_kwargs):
        return fake

    monkeypatch.setattr(connector, "_load_browser_cookies", fake_load)
    monkeypatch.setattr(connector, "_get_access_token", fake_token)
    monkeypatch.setattr("cs_agent.connectors.qianniu_direct_ws.connect", fake_connect)

    async def scenario() -> None:
        task = asyncio.create_task(connector.start())
        for _ in range(50):
            await asyncio.sleep(0.01)
            if any(frame.get("lwp") == "/reg" for frame in fake.sent):
                break
        registers = [frame for frame in fake.sent if frame.get("lwp") == "/reg"]
        assert registers, "register frame must be sent"
        sent_mid = registers[-1]["headers"]["mid"]
        assert sent_mid == connector._register_mid
        # The response future must already be registered for that mid.
        assert sent_mid in connector._pending
        connector._resolve_pending({"headers": {"mid": sent_mid}, "code": 200, "body": {}})
        # getState times out quickly (http_timeout=0.2) and falls back to the
        # zero-cursor ack; then start() completes.
        with contextlib.suppress(Exception):
            await asyncio.wait_for(task, timeout=3.0)
        acks = [frame for frame in fake.sent if frame.get("lwp") == "/r/SyncStatus/ackDiff"]
        assert acks, "handshake must emit ackDiff even without getState response"
        await connector.close()

    asyncio.run(scenario())
