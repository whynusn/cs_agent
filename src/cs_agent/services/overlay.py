"""Live push fan-out for the Windows Overlay Companion."""

from __future__ import annotations

import asyncio
import logging
from collections import defaultdict
from typing import Any

from fastapi import WebSocket

from cs_agent.core.logging import log_event

LOGGER = logging.getLogger(__name__)


class OverlayHub:
    """Keep overlay WebSocket connections and publish push envelopes."""

    def __init__(self) -> None:
        self._connections: dict[str, set[WebSocket]] = defaultdict(set)
        self._lock = asyncio.Lock()

    async def connect(self, websocket: WebSocket, session_key: str) -> None:
        await websocket.accept()
        async with self._lock:
            self._connections[session_key].add(websocket)
        log_event(
            LOGGER,
            logging.INFO,
            "overlay.client.connected",
            session_key=session_key,
            connection_count=self.connection_count(),
        )

    async def disconnect(self, websocket: WebSocket, session_key: str) -> None:
        async with self._lock:
            connections = self._connections.get(session_key)
            if connections:
                connections.discard(websocket)
                if not connections:
                    self._connections.pop(session_key, None)
        log_event(
            LOGGER,
            logging.INFO,
            "overlay.client.disconnected",
            session_key=session_key,
            connection_count=self.connection_count(),
        )

    async def publish(self, push: dict[str, Any]) -> int:
        """Send one push to its session and to wildcard monitoring clients."""

        targets: list[WebSocket] = []
        async with self._lock:
            for key in {str(push.get("session_key")), "*"}:
                targets.extend(self._connections.get(key, set()))
        delivered = 0
        for websocket in targets:
            try:
                await websocket.send_json(push)
                delivered += 1
            except Exception as exc:  # noqa: BLE001 - a dead client must not block others
                log_event(
                    LOGGER,
                    logging.DEBUG,
                    "overlay.push.client_failed",
                    error_type=type(exc).__name__,
                )
        log_event(
            LOGGER,
            logging.INFO if delivered else logging.WARNING,
            "overlay.push.published",
            push_id=str(push.get("push_id") or ""),
            session_key=str(push.get("session_key") or ""),
            sequence=int(push.get("sequence") or 0),
            delivered=delivered,
        )
        return delivered

    def connection_count(self, session_key: str | None = None) -> int:
        if session_key:
            return len(self._connections.get(session_key, set()))
        return sum(len(connections) for connections in self._connections.values())

    def snapshot(self) -> dict[str, Any]:
        """Return connection counts for diagnostics without exposing sockets."""

        return {
            "total": self.connection_count(),
            "wildcard": self.connection_count("*"),
            "sessions": {
                key: len(connections)
                for key, connections in sorted(self._connections.items())
                if connections
            },
        }
