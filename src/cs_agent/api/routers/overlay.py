"""Overlay push delivery endpoints: HTTP fallback, cache bootstrap, and WebSocket."""

from __future__ import annotations

from datetime import UTC, datetime

from fastapi import APIRouter, Depends, HTTPException, Query, Request, WebSocket

from cs_agent.api.deps import authorize_overlay, get_store
from cs_agent.overlay.ws import handle_overlay_socket
from cs_agent.storage.sqlite import SQLiteStore

router = APIRouter()


@router.get("/v1/overlay/pushes")
async def list_overlay_pushes(
    request: Request,
    session_key: str | None = Query(default=None),
    after_sequence: int = Query(default=0, ge=0),
    token: str | None = Query(default=None),
    limit: int = Query(default=100, ge=1, le=500),
    store: SQLiteStore = Depends(get_store),
) -> dict[str, object]:
    """Poll pending overlay pushes; useful as a WebSocket fallback."""

    authorize_overlay(token, request.headers)
    items = store.list_overlay_pushes(session_key, after_sequence, limit)
    return {
        "items": [item["payload"] for item in items],
        "total": len(items),
        "last_sequence": max((int(item["sequence"]) for item in items), default=after_sequence),
    }


@router.get("/v1/overlay/recent-cache")
async def recent_overlay_cache(
    request: Request,
    token: str | None = Query(default=None),
    limit: int = Query(default=100, ge=1, le=500),
    store: SQLiteStore = Depends(get_store),
) -> dict[str, object]:
    """Return a bootstrap snapshot of recent sessions and their newest pushes.

    The interaction layer uses this to render the last known reply instantly when
    the operator switches conversations.  It is only a cache bootstrap; live
    correctness is still reconciled by per-session push sequences and revisions.
    """

    authorize_overlay(token, request.headers)
    items = store.list_recent_session_cache(limit)
    return {
        "items": items,
        "total": len(items),
        "server_time": datetime.now(UTC).isoformat(),
    }


@router.post("/v1/overlay/pushes/{push_id}/action")
async def overlay_push_action(
    push_id: str,
    payload: dict[str, object],
    request: Request,
    token: str | None = Query(default=None),
    store: SQLiteStore = Depends(get_store),
) -> dict[str, object]:
    """Record an overlay action over HTTP; the WebSocket path is optional."""

    authorize_overlay(token, request.headers)
    action = str(payload.get("action") or "").strip()
    if action not in {"copy", "edit", "confirm", "dismiss", "report"}:
        raise HTTPException(status_code=422, detail="action must be copy, edit, confirm, dismiss or report")
    acknowledged = store.acknowledge_overlay_push(push_id, action)
    if not acknowledged:
        raise HTTPException(status_code=404, detail="push not found or already acknowledged")
    store.add_audit(
        actor="overlay",
        action=f"overlay.{action}",
        object_type="overlay_push",
        object_id=push_id,
        details={"transport": "http"},
    )
    return {"push_id": push_id, "action": action, "accepted": True}


@router.websocket("/v1/overlay/ws")
async def overlay_websocket(
    websocket: WebSocket,
    token: str | None = Query(default=None),
    session_key: str | None = Query(default=None),
    last_sequence: int = Query(default=0, ge=0),
    last_cursor: int = Query(default=0, ge=0),
) -> None:
    """Stream decision pushes to the Overlay Companion and collect acks/actions."""

    await handle_overlay_socket(websocket, token, session_key, last_sequence, last_cursor)
