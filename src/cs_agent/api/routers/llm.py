"""LLM configuration and multi-endpoint gateway management endpoints."""

from __future__ import annotations

import time
from uuid import uuid4

from fastapi import APIRouter, Depends, HTTPException

from cs_agent.api.deps import get_store
from cs_agent.llm.gateway import LLMGateway
from cs_agent.llm.legacy import LLMService
from cs_agent.schemas import LLMConfigResponse, LLMConfigUpdate
from cs_agent.storage.sqlite import SQLiteStore

router = APIRouter()


def _normalize_llm_endpoint(payload: dict[str, object], endpoint_id: str | None = None) -> dict[str, object]:
    endpoint_id = endpoint_id or f"llm_{uuid4().hex[:12]}"
    provider = str(payload.get("provider") or "openai_compatible")
    if provider not in {"openai_compatible", "ollama"}:
        raise HTTPException(status_code=422, detail="provider must be openai_compatible or ollama")
    base_url = str(payload.get("base_url") or "").strip().rstrip("/")
    model = str(payload.get("model") or "").strip()
    name = str(payload.get("name") or "").strip() or endpoint_id
    if not base_url or not model:
        raise HTTPException(status_code=422, detail="base_url and model are required")
    return {
        "endpoint_id": endpoint_id,
        "name": name,
        "provider": provider,
        "base_url": base_url,
        "model": model,
        "capabilities": [str(item) for item in (payload.get("capabilities") or ["decision"]) if str(item)],
        "priority": max(1, int(payload.get("priority") or 100)),
        "max_concurrency": max(1, int(payload.get("max_concurrency") or 1)),
        "timeout_ms": max(100, int(payload.get("timeout_ms") or 8000)),
        "privacy_class": str(payload.get("privacy_class") or "local"),
        "enabled": bool(payload.get("enabled", True)),
        "api_key_env": str(payload.get("api_key_env") or "") or None,
    }


@router.get("/v1/llm/config", response_model=LLMConfigResponse)
async def llm_config(store: SQLiteStore = Depends(get_store)) -> LLMConfigResponse:
    """Return model endpoint settings without exposing the API key."""

    return LLMService(store).safe_config()


@router.put("/v1/llm/config", response_model=LLMConfigResponse)
async def update_llm_config(update: LLMConfigUpdate, store: SQLiteStore = Depends(get_store)) -> LLMConfigResponse:
    """Persist model endpoint settings locally."""

    return LLMService(store).save(update)


@router.post("/v1/llm/test")
async def test_llm_config(store: SQLiteStore = Depends(get_store)) -> dict[str, object]:
    """Perform a short model endpoint connectivity test."""

    return await LLMService(store).test()


@router.get("/v1/llm/endpoints")
async def list_llm_endpoints(store: SQLiteStore = Depends(get_store)) -> dict[str, object]:
    """List configured LLM endpoints without exposing API keys."""

    items = store.list_llm_endpoints()
    return {"items": items, "total": len(items)}


@router.post("/v1/llm/endpoints")
async def create_llm_endpoint(
    payload: dict[str, object], store: SQLiteStore = Depends(get_store)
) -> dict[str, object]:
    """Add one prioritized LLM endpoint."""

    return store.save_llm_endpoint(_normalize_llm_endpoint(payload))


@router.put("/v1/llm/endpoints/{endpoint_id}")
async def update_llm_endpoint(
    endpoint_id: str, payload: dict[str, object], store: SQLiteStore = Depends(get_store)
) -> dict[str, object]:
    """Update one LLM endpoint; existing API key environment name is replaced."""

    existing = store.get_llm_endpoint(endpoint_id)
    if existing is None:
        raise HTTPException(status_code=404, detail="endpoint not found")
    return store.save_llm_endpoint(_normalize_llm_endpoint(payload, endpoint_id))


@router.delete("/v1/llm/endpoints/{endpoint_id}")
async def delete_llm_endpoint(endpoint_id: str, store: SQLiteStore = Depends(get_store)) -> dict[str, object]:
    """Remove one LLM endpoint from routing."""

    if not store.delete_llm_endpoint(endpoint_id):
        raise HTTPException(status_code=404, detail="endpoint not found")
    return {"endpoint_id": endpoint_id, "deleted": True}


@router.get("/v1/llm/health")
async def llm_gateway_health(store: SQLiteStore = Depends(get_store)) -> dict[str, object]:
    """Return endpoint circuit-breaker health and call audit tail."""

    gateway = LLMGateway.for_store(store)
    return {"items": gateway.health(), "recent_calls": store.list_llm_calls(20)}


@router.post("/v1/llm/endpoints/{endpoint_id}/test")
async def test_llm_endpoint(endpoint_id: str, store: SQLiteStore = Depends(get_store)) -> dict[str, object]:
    """Test one configured endpoint directly."""

    endpoint = store.get_llm_endpoint(endpoint_id)
    if endpoint is None:
        raise HTTPException(status_code=404, detail="endpoint not found")
    started = time.perf_counter()
    try:
        text = await LLMGateway(store)._call(endpoint, system="连接测试", user="请回复：连接成功。")
        store.record_llm_call(
            endpoint_id=endpoint_id, purpose="test", status="ok",
            latency_ms=round((time.perf_counter() - started) * 1000, 2), response_chars=len(text),
        )
        return {"ok": True, "message": "端点连接成功。", "preview": text[:120]}
    except Exception as exc:  # noqa: BLE001 - API returns a safe test result
        store.record_llm_call(
            endpoint_id=endpoint_id, purpose="test", status="failed",
            latency_ms=round((time.perf_counter() - started) * 1000, 2), error_code=type(exc).__name__,
        )
        return {"ok": False, "message": f"端点连接失败：{type(exc).__name__}"}
