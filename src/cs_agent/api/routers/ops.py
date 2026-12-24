"""Operations and diagnostics endpoints."""

from __future__ import annotations

import asyncio
import json
from datetime import UTC, datetime

from fastapi import APIRouter, Depends, Query, Request

from cs_agent.api.deps import authenticate_collector, get_store
from cs_agent.ingestion.reconciliation import reconcile_event_continuity
from cs_agent.ingestion.service import IngestionService
from cs_agent.schemas import CollectorHeartbeat
from cs_agent.storage.sqlite import SQLiteStore

router = APIRouter()


@router.get("/health")
async def health() -> dict[str, str]:
    """Return a liveness response."""

    return {"status": "ok", "service": "cs-agent"}


@router.get("/v1/logs/tail")
async def tail_logs(limit: int = Query(default=120, ge=1, le=500)) -> dict[str, object]:
    """Return recent already-redacted JSONL logs for the console."""

    from cs_agent.main import runtime

    path = runtime.log_file
    if not path.exists():
        return {"items": [], "count": 0}
    lines = path.read_text(encoding="utf-8").splitlines()[-limit:]
    items: list[dict[str, object]] = []
    for line in lines:
        try:
            item = json.loads(line)
        except json.JSONDecodeError:
            item = {"message": line}
        items.append(item)
    return {"items": items, "count": len(items)}


@router.get("/v1/platform/dead-letters")
async def list_dead_letters(
    limit: int = Query(default=100, ge=1, le=500), store: SQLiteStore = Depends(get_store)
) -> dict[str, object]:
    """List quarantined events for operations triage."""

    items = store.list_dead_letters(limit)
    return {"items": items, "total": len(items)}


@router.post("/v1/platform/dead-letters/{event_id}/replay")
async def replay_dead_letter(event_id: str, store: SQLiteStore = Depends(get_store)) -> dict[str, object]:
    """Replay one quarantined event through the standard processing path."""

    succeeded = IngestionService(store).replay_dead_letter(event_id)
    return {"event_id": event_id, "replayed": succeeded}


@router.post("/v1/platform/collectors/heartbeat")
async def collector_heartbeat(heartbeat: CollectorHeartbeat, request: Request) -> dict[str, object]:
    """Track a local collector instance's latest liveness metadata."""

    collector_id = authenticate_collector(request, heartbeat.collector_id) or heartbeat.collector_id
    from cs_agent.main import runtime

    record = heartbeat.model_dump(mode="json")
    record["collector_id"] = collector_id
    record["received_at"] = datetime.now(UTC).isoformat()
    runtime.collector_heartbeats[collector_id] = record
    return {"accepted": True, "collector_id": collector_id, "active_collectors": len(runtime.collector_heartbeats)}


@router.get("/v1/platform/collectors")
async def list_collectors() -> dict[str, object]:
    """List collectors that have sent a heartbeat since process start."""

    from cs_agent.main import runtime

    items = sorted(runtime.collector_heartbeats.values(), key=lambda item: item.get("received_at", ""))
    return {"items": items, "total": len(items)}


@router.get("/v1/platform/reconciliation")
async def event_continuity_reconciliation(
    producer_instance: str | None = Query(default=None),
    limit: int = Query(default=5000, ge=1, le=50000),
    store: SQLiteStore = Depends(get_store),
) -> dict[str, object]:
    """Report per-collector sequence gaps so lost captures are visible."""

    return reconcile_event_continuity(store, producer_instance=producer_instance, limit=limit)


@router.get("/v1/debug/overlay-hub")
async def debug_overlay_hub() -> dict[str, object]:
    """Return live Overlay WebSocket connection counts for troubleshooting."""

    from cs_agent.main import runtime

    return runtime.overlay_hub.snapshot()


@router.get("/v1/debug/async-tasks")
async def debug_async_tasks() -> dict:
    """Dump pending asyncio task stacks to diagnose hangs."""

    items = []
    for task in asyncio.all_tasks():
        if task.done():
            continue
        buffer = __import__("io").StringIO()
        task.print_stack(file=buffer)
        items.append({"name": task.get_name(), "stack": buffer.getvalue()[:1800]})
    return {"count": len(items), "tasks": items}
