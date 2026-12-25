"""Overlay push persistence and fan-out for saved decisions."""

from __future__ import annotations

import logging
from datetime import UTC, datetime, timedelta
from typing import Any

from cs_agent.core.logging import log_event
from cs_agent.overlay.hub import OverlayHub
from cs_agent.storage.sqlite import SQLiteStore

LOGGER = logging.getLogger(__name__)


async def create_and_publish_push(
    store: SQLiteStore,
    hub: OverlayHub,
    *,
    session_id: str,
    session_key: str,
    decision_id: str,
    payload: dict[str, Any],
    revision: int,
) -> dict[str, Any]:
    """Persist an overlay push for a saved decision and fan it out to subscribers."""

    now = datetime.now(UTC)
    push_payload = {
        "type": "decision",
        "session_id": session_id,
        "session_key": session_key,
        "decision_id": decision_id,
        "trace_id": payload.get("trace_id"),
        "sequence": revision,
        "expires_at": (now + timedelta(seconds=30)).isoformat(),
        "replace_key": f"{session_id}:{revision}",
        "decision": payload,
    }
    push = store.save_overlay_push(
        session_id=session_id,
        session_key=session_key,
        decision_id=decision_id,
        payload=push_payload,
        expires_at=push_payload["expires_at"],
    )
    await hub.publish(push["payload"])
    log_event(
        LOGGER,
        logging.INFO,
        "decision.push.created",
        session_id=session_id,
        decision_id=decision_id,
        push_id=str(push["push_id"]),
        sequence=revision,
    )
    return push
