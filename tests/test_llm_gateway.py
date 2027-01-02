import asyncio

import httpx
import pytest
from fastapi.testclient import TestClient

from cs_agent.llm.gateway import LLMGateway
from cs_agent.main import app
from cs_agent.storage.sqlite import SQLiteStore


def _endpoint(endpoint_id: str, *, priority: int, status: int, name: str | None = None) -> dict:
    return {
        "endpoint_id": endpoint_id,
        "name": name or endpoint_id,
        "provider": "openai_compatible",
        "base_url": f"http://{endpoint_id}.test/v1",
        "model": "test-model",
        "capabilities": ["decision", "summary"],
        "priority": priority,
        "max_concurrency": 2,
        "timeout_ms": 500,
        "privacy_class": "local",
        "enabled": True,
        "api_key_env": "TEST_LLM_KEY",
    }


def _clear_endpoints(store: object) -> None:
    for endpoint in store.list_llm_endpoints():  # type: ignore[attr-defined]
        store.delete_llm_endpoint(endpoint["endpoint_id"])  # type: ignore[attr-defined]
    store.connection.execute("DELETE FROM llm_calls")  # type: ignore[attr-defined]
    store.connection.commit()  # type: ignore[attr-defined]


def test_gateway_routes_by_priority_and_falls_back_to_next_endpoint(monkeypatch):
    calls: list[str] = []

    def handler(request: httpx.Request) -> httpx.Response:
        calls.append(str(request.url))
        if "bad" in str(request.url):
            return httpx.Response(500, json={"error": {"message": "down"}})
        return httpx.Response(200, json={"choices": [{"message": {"content": "fallback ok"}}]})

    class MockClient(httpx.AsyncClient):
        def __init__(self, **kwargs: object) -> None:
            super().__init__(transport=httpx.MockTransport(handler), **kwargs)

    monkeypatch.setattr("cs_agent.llm.gateway.httpx.AsyncClient", MockClient)
    store = app.state.store if hasattr(app.state, "store") else __import__("cs_agent.main", fromlist=["runtime"]).runtime.store
    _clear_endpoints(store)
    gateway = LLMGateway(store, circuit_threshold=1, circuit_open_seconds=60)
    store.save_llm_endpoint(_endpoint("bad", priority=1, status=500))
    store.save_llm_endpoint(_endpoint("good", priority=2, status=200))

    result = gateway.run_complete_sync(system="test", user="hello", capability="decision")
    assert result == "fallback ok"
    assert len(calls) == 2
    assert "bad" in calls[0] and "good" in calls[1]

    # The failed highest-priority endpoint is now circuit-open, so only good is called.
    second = gateway.run_complete_sync(system="test", user="hello", capability="decision")
    assert second == "fallback ok"
    assert len(calls) == 3

    health = gateway.health()
    states = {item["endpoint_id"]: item for item in health}
    assert states["bad"]["state"] == "open"
    assert states["good"]["state"] == "closed"
    audit = list(reversed(store.list_llm_calls(limit=10)))
    assert [item["endpoint_id"] for item in audit[:3]] == ["bad", "good", "good"]


def test_gateway_reuses_one_http_client_within_event_loop(tmp_path, monkeypatch):
    created: list[int] = []

    def handler(request: httpx.Request) -> httpx.Response:
        return httpx.Response(200, json={"choices": [{"message": {"content": "ok"}}]})

    class MockClient(httpx.AsyncClient):
        def __init__(self, **kwargs: object) -> None:
            created.append(1)
            super().__init__(transport=httpx.MockTransport(handler), **kwargs)

    monkeypatch.setattr("cs_agent.llm.gateway.httpx.AsyncClient", MockClient)
    store = SQLiteStore(tmp_path / "shared-client.sqlite3")
    store.save_llm_endpoint(_endpoint("shared", priority=1, status=200))
    gateway = LLMGateway(store)

    async def scenario() -> None:
        assert await gateway.complete(system="s", user="one") == "ok"
        assert await gateway.complete(system="s", user="two") == "ok"

    asyncio.run(scenario())
    assert len(created) == 1


def test_llm_endpoint_crud_and_health_api():
    client = TestClient(app)
    _clear_endpoints(app.state.store)
    created = client.post("/v1/llm/endpoints", json=_endpoint("api-good", priority=10, status=200, name="API good"))
    assert created.status_code == 200
    endpoint_id = created.json()["endpoint_id"]

    listed = client.get("/v1/llm/endpoints").json()
    assert any(item["endpoint_id"] == endpoint_id for item in listed["items"])

    updated = client.put(
        f"/v1/llm/endpoints/{endpoint_id}",
        json={**_endpoint("ignored", priority=5, status=200), "enabled": False},
    )
    assert updated.status_code == 200
    assert updated.json()["priority"] == 5
    assert updated.json()["enabled"] is False

    health = client.get("/v1/llm/health").json()
    assert any(item["endpoint_id"] == endpoint_id for item in health["items"])

    deleted = client.delete(f"/v1/llm/endpoints/{endpoint_id}")
    assert deleted.status_code == 200
    assert not any(item["endpoint_id"] == endpoint_id for item in client.get("/v1/llm/endpoints").json()["items"])


def test_gateway_requires_capability_match(monkeypatch):
    def handler(request: httpx.Request) -> httpx.Response:
        return httpx.Response(200, json={"choices": [{"message": {"content": "should not happen"}}]})

    class MockClient(httpx.AsyncClient):
        def __init__(self, **kwargs: object) -> None:
            super().__init__(transport=httpx.MockTransport(handler), **kwargs)

    monkeypatch.setattr("cs_agent.llm.gateway.httpx.AsyncClient", MockClient)
    store = __import__("cs_agent.main", fromlist=["runtime"]).runtime.store
    _clear_endpoints(store)
    endpoint = _endpoint("summary-only", priority=1, status=200)
    endpoint["capabilities"] = ["summary"]
    store.save_llm_endpoint(endpoint)
    gateway = LLMGateway(store)
    with pytest.raises(RuntimeError, match="no_llm_endpoint_available"):
        gateway.run_complete_sync(system="test", user="hello", capability="decision")
