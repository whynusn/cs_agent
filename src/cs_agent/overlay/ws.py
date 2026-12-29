"""Overlay WebSocket session loop shared by console and native agent clients."""

from __future__ import annotations

from datetime import UTC, datetime

from fastapi import HTTPException, WebSocket, WebSocketDisconnect

from cs_agent.api.deps import authorize_overlay, get_store
from cs_agent.overlay.focus import FOCUS_CLEARED_STATES, apply_focus_update
from cs_agent.overlay.hub import OverlayHub

_REPLAY_BATCH = 200
_REPLAY_MAX_BATCHES = 10
_SESSION_SYNC_BATCH = 100
_SESSION_SYNC_MAX_BATCHES = 5


async def _replay_after_cursor(websocket: WebSocket, store, cursor: int) -> tuple[int, int]:
    """Page through pending pushes using the global cursor until caught up."""

    sent = 0
    for _ in range(_REPLAY_MAX_BATCHES):
        batch = store.list_overlay_pushes_after_cursor(cursor, limit=_REPLAY_BATCH)
        if not batch:
            break
        for item in batch:
            await websocket.send_json(item["payload"])
        sent += len(batch)
        cursor = int(batch[-1]["payload"]["cursor"])
        if len(batch) < _REPLAY_BATCH:
            break
    return cursor, sent


async def _sync_session(websocket: WebSocket, store, entry_key: str, last_sequence: int) -> int:
    """Send every push newer than the client's per-session sequence."""

    if last_sequence <= 0:
        items = store.list_latest_overlay_pushes(entry_key, limit=5)
        for item in items:
            await websocket.send_json(item["payload"])
        return len(items)
    sent = 0
    sequence = last_sequence
    for _ in range(_SESSION_SYNC_MAX_BATCHES):
        batch = store.list_overlay_pushes(
            entry_key, after_sequence=sequence, limit=_SESSION_SYNC_BATCH
        )
        if not batch:
            break
        for item in batch:
            await websocket.send_json(item["payload"])
        sent += len(batch)
        sequence = int(batch[-1]["payload"]["sequence"])
        if len(batch) < _SESSION_SYNC_BATCH:
            break
    return sent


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
        authorize_overlay(token, websocket.headers)
    except HTTPException:
        await websocket.close(code=4401)
        return
    hub: OverlayHub = websocket.app.state.overlay_hub
    await hub.connect(websocket, session_key or "*")
    try:
        if last_cursor > 0:
            await _replay_after_cursor(websocket, store, last_cursor)
        else:
            for item in store.list_overlay_pushes(session_key, last_sequence):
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
            elif message_type == "focus":
                # Real-time focus sync over T5 so scheduler priority does not
                # wait for the next T7 batch upload.
                state = str(message.get("state") or "").strip().lower()
                focused = message.get("focused")
                requested = str(message.get("session_key") or "").strip() or None
                if focused is False or state in FOCUS_CLEARED_STATES:
                    requested = None
                await apply_focus_update(
                    hub,
                    getattr(websocket.app.state, "decision_scheduler", None),
                    requested,
                    source="ws",
                )
                store.add_audit(
                    actor="overlay",
                    action="overlay.focus",
                    object_type="session",
                    object_id=requested or "none",
                    details={"source": "ws", "state": state},
                )
                await websocket.send_json(
                    {"type": "focus_ack", "session_key": requested, "state": state}
                )
            elif message_type in {"sync", "cache_state"}:
                # Full-duplex cache reconciliation. A `sync` carrying only
                # last_cursor pages through every pending push beyond the
                # 200-row replay window; `sessions` entries use per-session
                # last_sequence to send all missing pushes, not just newest 5.
                requested = message.get("sessions")
                requested_items = requested if isinstance(requested, list) else []
                bounded_items = requested_items[:500]
                synced = 0
                if bounded_items:
                    for entry in bounded_items:
                        if not isinstance(entry, dict):
                            continue
                        entry_key = str(entry.get("session_key") or "").strip()
                        if not entry_key:
                            continue
                        raw_sequence = entry.get("last_sequence")
                        last_seq = (
                            int(raw_sequence)
                            if isinstance(raw_sequence, (int, str))
                            and str(raw_sequence).isdigit()
                            else 0
                        )
                        synced += await _sync_session(websocket, store, entry_key, last_seq)
                elif message_type == "sync":
                    sync_cursor = int(message.get("last_cursor") or 0)
                    if sync_cursor > 0:
                        _, synced = await _replay_after_cursor(websocket, store, sync_cursor)
                await websocket.send_json(
                    {
                        "type": "sync_complete",
                        "requested_sessions": len(bounded_items),
                        "sent_pushes": synced,
                        "max_cursor": store.max_push_cursor(),
                        "focus_session_key": hub.focused_session_key,
                        "server_time": datetime.now(UTC).isoformat(),
                    }
                )
            elif message_type == "ping":
                await websocket.send_json(
                    {
                        "type": "pong",
                        "focus_session_key": hub.focused_session_key,
                        "max_cursor": store.max_push_cursor(),
                        "server_time": datetime.now(UTC).isoformat(),
                    }
                )
    except WebSocketDisconnect:
        return
    finally:
        await hub.disconnect(websocket, session_key or "*")
