"""Overlay WebSocket session loop shared by console and native agent clients."""

from __future__ import annotations

from datetime import UTC, datetime

from fastapi import HTTPException, WebSocket, WebSocketDisconnect

from cs_agent.api.deps import authorize_overlay, get_store
from cs_agent.overlay.hub import OverlayHub


async def handle_overlay_socket(
    websocket: WebSocket,
    token: str | None,
    session_key: str | None,
    last_sequence: int,
    last_cursor: int = 0,
) -> None:
    """Stream decision pushes to a connected overlay client and collect acks/actions."""

    store = get_store()
    try:
        authorize_overlay(token)
    except HTTPException:
        await websocket.close(code=4401)
        return
    hub: OverlayHub = websocket.app.state.overlay_hub
    await hub.connect(websocket, session_key or "*")
    try:
        replay = (
            store.list_overlay_pushes_after_cursor(last_cursor)
            if last_cursor > 0
            else store.list_overlay_pushes(session_key, last_sequence)
        )
        for item in replay:
            await websocket.send_json(item["payload"])
        while True:
            message = await websocket.receive_json()
            message_type = str(message.get("type") or "")
            push_id = str(message.get("push_id") or "")
            if message_type in {"ack", "action"} and push_id:
                action = str(message.get("action") or "") if message_type == "action" else None
                store.acknowledge_overlay_push(push_id, action or None)
                store.add_audit(
                    actor="overlay",
                    action=f"overlay.{action or 'ack'}",
                    object_type="overlay_push",
                    object_id=push_id,
                    details={"session_key": session_key},
                )
                await websocket.send_json({"type": "ack", "push_id": push_id, "action": action})
            elif message_type in {"sync", "cache_state"}:
                # Full-duplex cache reconciliation.  Per-session sequences are
                # not contiguous across sessions, so MAX(sequence) hides gaps.
                # Return the newest 5 pushes per reported session for idempotent
                # merge by push_id, and let the global cursor drive replay.
                requested = message.get("sessions")
                requested_items = requested if isinstance(requested, list) else []
                bounded_items = requested_items[:500]
                synced = 0
                for entry in bounded_items:
                    if not isinstance(entry, dict):
                        continue
                    entry_key = str(entry.get("session_key") or "").strip()
                    if not entry_key:
                        continue
                    for item in store.list_latest_overlay_pushes(entry_key, limit=5):
                        await websocket.send_json(item["payload"])
                        synced += 1
                await websocket.send_json(
                    {
                        "type": "sync_complete",
                        "requested_sessions": len(bounded_items),
                        "sent_pushes": synced,
                        "server_time": datetime.now(UTC).isoformat(),
                    }
                )
            elif message_type == "ping":
                await websocket.send_json({"type": "pong", "server_time": datetime.now(UTC).isoformat()})
    except WebSocketDisconnect:
        return
    finally:
        await hub.disconnect(websocket, session_key or "*")
