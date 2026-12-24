"""Native-agent upstream endpoints: async focus-history reporting (trunk T7)."""

from __future__ import annotations

from datetime import UTC, datetime
from uuid import uuid4

from fastapi import APIRouter, Depends, Query, Request

from cs_agent.api.deps import authenticate_collector, get_store
from cs_agent.schemas import FocusHistoryBatch
from cs_agent.storage.sqlite import SQLiteStore

router = APIRouter()


@router.post("/v1/agent/focus-history")
async def upload_focus_history(
    batch: FocusHistoryBatch, request: Request, store: SQLiteStore = Depends(get_store)
) -> dict[str, object]:
    """Accept a batch of focus observations from the native interaction agent."""

    authenticate_collector(request)
    entries = [entry.model_dump(mode="json") for entry in batch.entries]
    stored = store.add_focus_history_entries(entries)
    focus_key = next(
        (
            entry.session_key
            for entry in reversed(batch.entries)
            if entry.session_key and entry.state in {"active", "focused", "open"}
        ),
        None,
    )
    scheduler = getattr(request.app.state, "decision_scheduler", None)
    if focus_key and scheduler is not None:
        setter = getattr(scheduler, "set_focused_session", None)
        if setter is not None:
            await setter(focus_key)
    return {
        "accepted": stored,
        "batch_id": batch.batch_id or f"fhbatch_{uuid4().hex[:12]}",
        "server_time": datetime.now(UTC).isoformat(),
    }


@router.get("/v1/agent/focus-history")
async def list_focus_history(
    limit: int = Query(default=100, ge=1, le=500), store: SQLiteStore = Depends(get_store)
) -> dict[str, object]:
    """Return recent focus observations for console diagnostics."""

    items = store.list_focus_history(limit)
    return {"items": items, "total": len(items)}
