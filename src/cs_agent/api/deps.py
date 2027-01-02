"""Shared FastAPI dependencies and request-scoped helpers."""

from __future__ import annotations

import asyncio
import os
import secrets
from collections.abc import Mapping

from fastapi import HTTPException, Request

from cs_agent.storage.sqlite import SQLiteStore


def get_store() -> SQLiteStore:
    """Resolve the store from the application state."""

    from cs_agent.main import runtime

    return runtime.store


def authenticate_collector(request: Request, provided_collector_id: str | None = None) -> str | None:
    """Validate optional collector token/id headers and return the collector id."""

    expected_token = (os.getenv("CS_AGENT_COLLECTOR_TOKEN") or "").strip()
    if expected_token:
        supplied_token = request.headers.get("x-collector-token") or ""
        if not secrets.compare_digest(supplied_token, expected_token):
            raise HTTPException(status_code=401, detail="collector token is invalid")

    configured_ids = {
        item.strip()
        for item in (os.getenv("CS_AGENT_COLLECTOR_IDS") or "").split(",")
        if item.strip()
    }
    collector_id = request.headers.get("x-collector-id") or provided_collector_id
    if configured_ids and (not collector_id or collector_id not in configured_ids):
        raise HTTPException(status_code=403, detail="collector id is not allowed")

    configured_shop = (os.getenv("CS_AGENT_COLLECTOR_SHOP_ID") or "").strip()
    header_shop = (request.headers.get("x-shop-id") or "").strip()
    if configured_shop and header_shop and header_shop != configured_shop:
        raise HTTPException(status_code=403, detail="collector shop is not allowed")
    return collector_id


def authorize_overlay(token: str | None, headers: Mapping[str, str] | None = None) -> None:
    """Enforce the optional per-install overlay token.

    Prefer `X-Overlay-Token` or `Authorization: Bearer` headers so tokens stay
    out of URLs; keep the query parameter for browser WebSocket clients.
    """

    expected = (os.getenv("CS_AGENT_OVERLAY_TOKEN") or "").strip()
    if not expected:
        return
    supplied = (token or "").strip()
    if not supplied and headers is not None:
        supplied = (headers.get("x-overlay-token") or "").strip()
        if not supplied:
            authorization = (headers.get("authorization") or "").strip()
            if authorization.lower().startswith("bearer "):
                supplied = authorization[7:].strip()
    if not secrets.compare_digest(supplied, expected):
        raise HTTPException(status_code=401, detail="overlay token is invalid")


def is_outbound_customer_service_message(event: object) -> bool:
    """Whether an event is an operator reply that should not trigger a new AI draft."""

    # FastAPI supplies a PlatformEvent model for the single-event endpoint, while
    # the batch endpoint supplies the original JSON dictionaries.
    payload = getattr(event, "payload", None)
    if payload is None and isinstance(event, dict):
        payload = event.get("payload")
    if not isinstance(payload, dict):
        return False
    direction = str(payload.get("direction") or "").strip().lower()
    actor = payload.get("actor") if isinstance(payload.get("actor"), dict) else {}
    return direction == "out" or str(actor.get("type") or "").strip().lower() in {"agent", "operator", "customer_service"}


def schedule_decision(request: Request, session_id: str | None, revision: int | None) -> None:
    """Hand a newly accepted session revision to the batching scheduler."""

    if not session_id:
        return
    scheduler = getattr(request.app.state, "decision_scheduler", None)
    if scheduler is not None:
        asyncio.create_task(scheduler.submit(session_id, revision))


def refresh_pending_decision(request: Request, session_id: str | None, revision: int | None) -> None:
    """Re-schedule a pending decision when facts or an outbound reply change context."""

    if not session_id:
        return
    scheduler = getattr(request.app.state, "decision_scheduler", None)
    refresh = getattr(scheduler, "refresh_if_pending", None)
    if refresh is not None:
        asyncio.create_task(refresh(session_id, revision))
