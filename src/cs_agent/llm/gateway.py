"""Multi-endpoint LLM routing with health, fallback, and call auditing."""

from __future__ import annotations

import asyncio
import json
import logging
import os
import threading
import time
import weakref
from collections import defaultdict
from dataclasses import dataclass
from typing import Any

import httpx

from cs_agent.core.logging import log_event
from cs_agent.storage.sqlite import SQLiteStore

LOGGER = logging.getLogger(__name__)


def _chunks(text: str, size: int = 12):
    for index in range(0, len(text), size):
        yield text[index : index + size]


class NoLLMEndpointAvailable(RuntimeError):
    """Raised when no healthy endpoint matches the requested capability."""


@dataclass(slots=True)
class CircuitState:
    failures: int = 0
    opened_at: float | None = None


_SHARED_GATEWAYS_LOCK = threading.Lock()
_SHARED_GATEWAYS: weakref.WeakKeyDictionary[SQLiteStore, LLMGateway] = weakref.WeakKeyDictionary()


class LLMGateway:
    """Route model requests across prioritized OpenAI-compatible/Ollama endpoints."""

    def __init__(
        self,
        store: SQLiteStore,
        *,
        circuit_threshold: int = 3,
        circuit_open_seconds: float = 30.0,
    ) -> None:
        self.store = store
        self.circuit_threshold = circuit_threshold
        self.circuit_open_seconds = circuit_open_seconds
        self._circuits: dict[str, CircuitState] = defaultdict(CircuitState)
        self._semaphores: dict[str, asyncio.Semaphore] = {}
        self._semaphore_limits: dict[str, int] = {}
        self._in_flight: dict[str, int] = defaultdict(int)
        self._clients: weakref.WeakKeyDictionary[asyncio.AbstractEventLoop, httpx.AsyncClient] = (
            weakref.WeakKeyDictionary()
        )
        self._client_lock = threading.Lock()
        self.last_model_name: str | None = None

    def _http_client(self) -> httpx.AsyncClient:
        """Return one shared AsyncClient per running event loop."""

        loop = asyncio.get_running_loop()
        with self._client_lock:
            client = self._clients.get(loop)
            if client is None or client.is_closed:
                client = httpx.AsyncClient()
                self._clients[loop] = client
            return client

    async def aclose(self) -> None:
        """Close the pooled client bound to the current event loop."""

        loop = asyncio.get_running_loop()
        with self._client_lock:
            client = self._clients.pop(loop, None)
        if client is not None and not client.is_closed:
            await client.aclose()

    def _semaphore_for(self, endpoint: dict[str, Any]) -> asyncio.Semaphore:
        """Return a per-endpoint semaphore that tracks configured concurrency."""

        endpoint_id = str(endpoint["endpoint_id"])
        limit = max(1, int(endpoint.get("max_concurrency") or 1))
        if endpoint_id not in self._semaphores or self._semaphore_limits.get(endpoint_id) != limit:
            self._semaphores[endpoint_id] = asyncio.Semaphore(limit)
            self._semaphore_limits[endpoint_id] = limit
        return self._semaphores[endpoint_id]

    @classmethod
    def for_store(cls, store: SQLiteStore) -> LLMGateway:
        """Return the shared gateway per store so circuit breakers survive across calls."""

        with _SHARED_GATEWAYS_LOCK:
            gateway = _SHARED_GATEWAYS.get(store)
            if gateway is None:
                gateway = cls(store)
                _SHARED_GATEWAYS[store] = gateway
            return gateway

    def health(self) -> list[dict[str, Any]]:
        """Return routing health for every configured endpoint."""

        now = time.monotonic()
        items: list[dict[str, Any]] = []
        for endpoint in self.store.list_llm_endpoints():
            state = self._circuits.get(endpoint["endpoint_id"], CircuitState())
            open_until = state.opened_at + self.circuit_open_seconds if state.opened_at else 0
            current = "open" if state.opened_at and now < open_until else "closed"
            items.append(
                {
                    "endpoint_id": endpoint["endpoint_id"],
                    "name": endpoint["name"],
                    "priority": endpoint["priority"],
                    "enabled": endpoint["enabled"],
                    "capabilities": endpoint["capabilities"],
                    "state": current,
                    "failures": state.failures,
                    "max_concurrency": max(1, int(endpoint.get("max_concurrency") or 1)),
                    "in_flight": self._in_flight.get(str(endpoint["endpoint_id"]), 0),
                }
            )
        return items

    async def complete(
        self,
        *,
        system: str,
        user: str | list[dict[str, Any]],
        capability: str = "decision",
        purpose: str = "decision",
    ) -> str:
        """Complete a prompt through the first healthy, capability-matched endpoint."""

        endpoints = [
            endpoint for endpoint in self.store.list_llm_endpoints(enabled_only=True)
            if capability in (endpoint.get("capabilities") or [])
        ]
        endpoints.sort(key=lambda item: (int(item.get("priority", 100)), str(item["endpoint_id"])))
        now = time.monotonic()
        candidates: list[dict[str, Any]] = []
        for endpoint in endpoints:
            state = self._circuits[endpoint["endpoint_id"]]
            open_until = state.opened_at + self.circuit_open_seconds if state.opened_at else 0
            if state.opened_at and now < open_until:
                continue
            candidates.append(endpoint)
        if not candidates:
            raise NoLLMEndpointAvailable("no_llm_endpoint_available")

        last_error: Exception | None = None
        for endpoint in candidates:
            started = time.perf_counter()
            endpoint_id = str(endpoint["endpoint_id"])
            try:
                async with self._semaphore_for(endpoint):
                    self._in_flight[endpoint_id] += 1
                    try:
                        content = await self._call(endpoint, system=system, user=user)
                    finally:
                        self._in_flight[endpoint_id] -= 1
                self._record_success(endpoint_id)
                self.last_model_name = str(endpoint["model"])
                self.store.record_llm_call(
                    endpoint_id=endpoint_id,
                    purpose=purpose,
                    status="ok",
                    latency_ms=round((time.perf_counter() - started) * 1000, 2),
                    response_chars=len(content),
                )
                return content
            except Exception as exc:  # noqa: BLE001 - try the next endpoint
                last_error = exc
                self._record_failure(endpoint_id)
                self.store.record_llm_call(
                    endpoint_id=endpoint_id,
                    purpose=purpose,
                    status="failed",
                    latency_ms=round((time.perf_counter() - started) * 1000, 2),
                    error_code=type(exc).__name__,
                )
                log_event(
                    LOGGER,
                    logging.WARNING,
                    "llm.gateway.endpoint_failed",
                    endpoint_id=endpoint_id,
                    error_type=type(exc).__name__,
                )
        raise NoLLMEndpointAvailable(f"all_llm_endpoints_failed:{type(last_error).__name__ if last_error else 'unknown'}")

    def run_complete_sync(
        self,
        *,
        system: str,
        user: str | list[dict[str, Any]],
        capability: str = "decision",
        purpose: str = "decision",
    ) -> str:
        """Synchronous helper for scripts and tests."""

        return asyncio.run(self.complete(system=system, user=user, capability=capability, purpose=purpose))

    async def complete_with_legacy_fallback(
        self,
        *,
        system: str,
        user: str | list[dict[str, Any]],
        capability: str = "decision",
        purpose: str = "decision",
    ) -> str:
        """Use configured multi-endpoints first, then the single legacy endpoint."""

        from cs_agent.llm.legacy import LLMService

        self.last_model_name = None
        if self.store.list_llm_endpoints(enabled_only=True):
            try:
                return await self.complete(system=system, user=user, capability=capability, purpose=purpose)
            except NoLLMEndpointAvailable:
                pass
        legacy = LLMService(self.store)
        text = await legacy.complete(system=system, user=user)
        self.last_model_name = legacy.config().model
        return text

    def _candidate_endpoints(self, capability: str) -> list[dict[str, Any]]:
        endpoints = [
            endpoint for endpoint in self.store.list_llm_endpoints(enabled_only=True)
            if capability in (endpoint.get("capabilities") or [])
        ]
        endpoints.sort(key=lambda item: (int(item.get("priority", 100)), str(item["endpoint_id"])))
        now = time.monotonic()
        candidates: list[dict[str, Any]] = []
        for endpoint in endpoints:
            state = self._circuits[endpoint["endpoint_id"]]
            open_until = state.opened_at + self.circuit_open_seconds if state.opened_at else 0
            if state.opened_at and now < open_until:
                continue
            candidates.append(endpoint)
        return candidates

    async def complete_turn(
        self,
        *,
        system: str,
        messages: list[dict[str, Any]],
        tools: list[dict[str, Any]] | None = None,
        capability: str = "decision",
        purpose: str = "tool_turn",
    ) -> dict[str, Any]:
        """Run one non-streaming tool-planning turn across healthy multi-endpoints.

        Returns a normalized message dict with ``content``, ``tool_calls``,
        ``wire_message`` and ``native_tools`` (False when the endpoint rejected
        native ``tools`` and was retried without them). Raises
        :class:`NoLLMEndpointAvailable` when no multi-endpoint succeeds so the
        caller can fall back to its JSON-action protocol via
        ``complete_with_legacy_fallback``.
        """

        full_messages = [{"role": "system", "content": system}, *messages]
        candidates = self._candidate_endpoints(capability)
        if not candidates:
            raise NoLLMEndpointAvailable("no_llm_endpoint_available")
        last_error: Exception | None = None
        for endpoint in candidates:
            started = time.perf_counter()
            endpoint_id = str(endpoint["endpoint_id"])
            try:
                async with self._semaphore_for(endpoint):
                    self._in_flight[endpoint_id] += 1
                    try:
                        result = await self._call_message(endpoint, messages=full_messages, tools=tools)
                    finally:
                        self._in_flight[endpoint_id] -= 1
                content = str(result.get("content") or "")
                if not content and not result.get("tool_calls"):
                    raise RuntimeError("llm_empty_response")
                self._record_success(endpoint_id)
                self.last_model_name = str(endpoint["model"])
                self.store.record_llm_call(
                    endpoint_id=endpoint_id,
                    purpose=purpose,
                    status="ok",
                    latency_ms=round((time.perf_counter() - started) * 1000, 2),
                    response_chars=len(content),
                )
                return result
            except Exception as exc:  # noqa: BLE001 - try next endpoint
                last_error = exc
                self._record_failure(endpoint_id)
                self.store.record_llm_call(
                    endpoint_id=endpoint_id,
                    purpose=purpose,
                    status="failed",
                    latency_ms=round((time.perf_counter() - started) * 1000, 2),
                    error_code=type(exc).__name__,
                )
        raise NoLLMEndpointAvailable(f"all_llm_endpoints_failed:{type(last_error).__name__ if last_error else 'unknown'}")

    async def _call_message(
        self, endpoint: dict[str, Any], *, messages: list[dict[str, Any]], tools: list[dict[str, Any]] | None = None
    ) -> dict[str, Any]:
        """Perform one non-streaming chat call supporting native tools, with safe fallback."""

        from cs_agent.llm.legacy import _extract_message_from_body, _to_ollama_messages

        provider = str(endpoint["provider"])
        is_ollama = provider == "ollama"
        base_url = str(endpoint["base_url"]).rstrip("/")
        model = str(endpoint["model"])
        api_key = os.getenv(str(endpoint.get("api_key_env") or ""), "") if endpoint.get("api_key_env") else ""

        async def post_with(use_tools: list[dict[str, Any]] | None) -> dict[str, Any]:
            wire_messages = _to_ollama_messages(messages) if is_ollama else messages
            if is_ollama:
                url = base_url + "/api/chat"
                payload: dict[str, Any] = {"model": model, "messages": wire_messages, "stream": False}
                headers: dict[str, str] = {}
            else:
                url = base_url + "/chat/completions"
                payload = {"model": model, "messages": wire_messages, "temperature": 0.1, "stream": False}
                headers = {"Authorization": f"Bearer {api_key}"} if api_key else {}
            if use_tools:
                payload["tools"] = use_tools
            timeout_ms = int(endpoint.get("timeout_ms", 8000))
            response = await self._http_client().post(
                url, json=payload, headers=headers, timeout=max(timeout_ms, 1) / 1000
            )
            response.raise_for_status()
            return response.json()

        try:
            body = await post_with(tools)
            result = _extract_message_from_body(body, is_ollama=is_ollama)
            result["native_tools"] = True
            return result
        except httpx.HTTPStatusError as exc:
            if tools and exc.response.status_code in {400, 404, 422}:
                # Endpoint/model does not support native tool calling: retry once
                # without tools so the caller can use its JSON action protocol.
                body = await post_with(None)
                result = _extract_message_from_body(body, is_ollama=is_ollama)
                result["native_tools"] = False
                return result
            raise

    async def stream_with_legacy_fallback(
        self,
        *,
        system: str,
        user: str | list[dict[str, Any]],
        capability: str = "decision",
        purpose: str = "decision",
    ):
        """Stream text deltas with real SSE/NDJSON across multi-endpoints, then legacy."""

        from cs_agent.llm.legacy import LLMService

        self.last_model_name = None
        candidates = self._candidate_endpoints(capability)
        for endpoint in candidates:
            started = time.perf_counter()
            endpoint_id = str(endpoint["endpoint_id"])
            yielded_any = False
            try:
                async with self._semaphore_for(endpoint):
                    self._in_flight[endpoint_id] += 1
                    try:
                        async for delta in self._stream(endpoint, system=system, user=user):
                            if delta:
                                yielded_any = True
                                self._record_success(endpoint_id)
                                self.last_model_name = str(endpoint["model"])
                                yield delta
                    finally:
                        self._in_flight[endpoint_id] -= 1
                self._record_success(endpoint_id)
                self.store.record_llm_call(
                    endpoint_id=endpoint_id,
                    purpose=purpose,
                    status="ok",
                    latency_ms=round((time.perf_counter() - started) * 1000, 2),
                    response_chars=0,
                )
                return
            except Exception as exc:  # noqa: BLE001 - fall over before first token only
                self._record_failure(endpoint_id)
                self.store.record_llm_call(
                    endpoint_id=endpoint_id,
                    purpose=purpose,
                    status="failed",
                    latency_ms=round((time.perf_counter() - started) * 1000, 2),
                    error_code=type(exc).__name__,
                )
                log_event(
                    LOGGER,
                    logging.WARNING,
                    "llm.gateway.stream_endpoint_failed",
                    endpoint_id=endpoint_id,
                    error_type=type(exc).__name__,
                )
                if yielded_any:
                    # Never retry mid-stream and duplicate already-emitted tokens.
                    raise
        legacy = LLMService(self.store)
        legacy_model = legacy.config().model
        async for delta in legacy.stream_complete(system=system, user=user):
            if delta:
                self.last_model_name = legacy_model
            yield delta

    async def _stream(self, endpoint: dict[str, Any], *, system: str, user: str | list[dict[str, Any]]):
        """Yield real streaming deltas from one OpenAI SSE or Ollama NDJSON endpoint."""

        from cs_agent.llm.legacy import _to_ollama_messages

        provider = str(endpoint["provider"])
        is_ollama = provider == "ollama"
        base_url = str(endpoint["base_url"]).rstrip("/")
        model = str(endpoint["model"])
        api_key = os.getenv(str(endpoint.get("api_key_env") or ""), "") if endpoint.get("api_key_env") else ""
        base_messages = [{"role": "system", "content": system}, {"role": "user", "content": user}]
        if is_ollama:
            url = base_url + "/api/chat"
            payload: dict[str, Any] = {
                "model": model,
                "messages": _to_ollama_messages(base_messages),
                "stream": True,
            }
            headers: dict[str, str] = {}
        else:
            url = base_url + "/chat/completions"
            payload = {
                "model": model,
                "messages": base_messages,
                "temperature": 0.1,
                "stream": True,
            }
            headers = {"Authorization": f"Bearer {api_key}"} if api_key else {}
        timeout_ms = int(endpoint.get("timeout_ms", 8000))
        async with self._http_client().stream(
            "POST", url, json=payload, headers=headers, timeout=max(timeout_ms, 1) / 1000
        ) as response:
                response.raise_for_status()
                async for line in response.aiter_lines():
                    stripped = line.strip()
                    if not stripped:
                        continue
                    if is_ollama:
                        data = stripped
                    else:
                        if not stripped.startswith("data:"):
                            continue
                        data = stripped[5:].strip()
                    if not data or data == "[DONE]":
                        continue
                    try:
                        body = json.loads(data)
                    except json.JSONDecodeError:
                        continue
                    if is_ollama:
                        delta = ((body.get("message") or {}).get("content") or "")
                    else:
                        choices = body.get("choices") or []
                        delta = (((choices[0] if choices else {}).get("delta") or {}).get("content") or "")
                    if delta:
                        yield str(delta)

    async def _call(
        self, endpoint: dict[str, Any], *, system: str, user: str | list[dict[str, Any]]
    ) -> str:
        provider = str(endpoint["provider"])
        base_url = str(endpoint["base_url"]).rstrip("/")
        model = str(endpoint["model"])
        api_key = os.getenv(str(endpoint.get("api_key_env") or ""), "") if endpoint.get("api_key_env") else ""
        if provider == "ollama":
            from cs_agent.llm.legacy import _to_ollama_messages

            url = base_url + "/api/chat"
            payload: dict[str, Any] = {
                "model": model,
                "messages": _to_ollama_messages(
                    [{"role": "system", "content": system}, {"role": "user", "content": user}]
                ),
                "stream": False,
            }
            headers: dict[str, str] = {}
        else:
            url = base_url + "/chat/completions"
            payload = {
                "model": model,
                "messages": [{"role": "system", "content": system}, {"role": "user", "content": user}],
                "temperature": 0.1,
                "stream": False,
            }
            headers = {"Authorization": f"Bearer {api_key}"} if api_key else {}
        timeout_ms = int(endpoint.get("timeout_ms", 8000))
        response = await self._http_client().post(
            url, json=payload, headers=headers, timeout=max(timeout_ms, 1) / 1000
        )
        response.raise_for_status()
        body = response.json()
        if provider == "ollama":
            content = ((body.get("message") or {}).get("content") or "").strip()
        else:
            choices = body.get("choices") or []
            content = (((choices[0] if choices else {}).get("message") or {}).get("content") or "").strip()
        if not content:
            raise RuntimeError("llm_empty_response")
        return content

    def _record_success(self, endpoint_id: str) -> None:
        self._circuits[endpoint_id] = CircuitState()

    def _record_failure(self, endpoint_id: str) -> None:
        state = self._circuits[endpoint_id]
        state.failures += 1
        if state.failures >= self.circuit_threshold and state.opened_at is None:
            state.opened_at = time.monotonic()
