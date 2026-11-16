"""Canonical session resolution and console session listing endpoints."""

from __future__ import annotations

from fastapi import APIRouter, Depends, HTTPException, Query

from cs_agent.api.deps import get_store
from cs_agent.ingestion.sessions import SessionService
from cs_agent.schemas import (
    SessionFocusCandidate,
    SessionFocusResolveRequest,
    SessionFocusResolveResponse,
    SessionResolveRequest,
    SessionResolveResponse,
)
from cs_agent.storage.sqlite import SQLiteStore

router = APIRouter()


@router.post("/v1/sessions/resolve", response_model=SessionResolveResponse)
async def resolve_session(
    request: SessionResolveRequest, store: SQLiteStore = Depends(get_store)
) -> SessionResolveResponse:
    """Resolve the canonical platform/shop/account/conversation identity."""

    resolution = SessionService(store).resolve(
        platform=request.platform,
        shop_id=request.shop_id,
        account_id=request.account_id,
        conversation_id=request.conversation_id,
        evidence=request.evidence,
    )
    return SessionResolveResponse(**resolution.as_dict())


def _session_focus_candidate(row: dict[str, object], reason: str, confidence: float) -> SessionFocusCandidate:
    """Convert a stored session row into an interaction-layer focus candidate."""

    return SessionFocusCandidate(
        session_id=str(row.get("session_id") or ""),
        session_key=str(row.get("session_key") or ""),
        account_id=str(row.get("account_id") or "") or None,
        conversation_id=str(row.get("conversation_id") or "") or None,
        state=str(row.get("state") or "active"),
        last_seen_at=str(row.get("last_seen_at") or "") or None,  # type: ignore[arg-type]
        latest_push_sequence=int(row.get("latest_push_sequence") or 0),
        confidence=confidence,
        match_reason=[reason],
    )


@router.post("/v1/sessions/focus/resolve", response_model=SessionFocusResolveResponse)
async def resolve_session_focus(
    request: SessionFocusResolveRequest, store: SQLiteStore = Depends(get_store)
) -> SessionFocusResolveResponse:
    """Map an interaction-layer UIA focus observation to canonical sessions.

    This endpoint never schedules decisions.  It exists only so the presentation
    layer can subscribe to the business session currently shown by Qianniu.
    """

    platform = request.platform.strip()
    shop_id = request.shop_id.strip()
    if not platform or not shop_id:
        raise HTTPException(status_code=400, detail="platform and shop_id are required")

    conversation_id = (request.conversation_id or "").strip()
    account_id = (request.account_id or "").strip()
    buyer_id = (request.buyer_id or "").strip()
    if conversation_id and account_id:
        # A UIA focus observation is a presentation-layer routing hint.  It may
        # match an existing canonical session, but it must not create backend
        # session state; collector facts own session creation.
        existing = store.get_session_by_identity(platform, shop_id, account_id, conversation_id)
        if existing:
            latest_push = store.latest_overlay_push(str(existing["session_id"]))
            existing["latest_push_sequence"] = int(latest_push.get("sequence") or 0) if latest_push else 0
            return SessionFocusResolveResponse(
                matched=True,
                session_id=str(existing["session_id"]),
                session_key=str(existing["session_key"]),
                latest_push_sequence=existing["latest_push_sequence"],
                confidence=0.99,
                match_reason=["explicit_identity", "match_only"],
                candidates=[_session_focus_candidate(existing, "explicit_identity", 0.99)],
            )

    candidates: list[SessionFocusCandidate] = []
    seen: set[str] = set()

    def add_rows(rows: list[dict[str, object]], reason: str, confidence: float) -> None:
        for row in rows:
            session_id = str(row.get("session_id") or "")
            if not session_id or session_id in seen:
                continue
            seen.add(session_id)
            candidates.append(_session_focus_candidate(row, reason, confidence))

    if conversation_id:
        add_rows(
            store.find_sessions_with_push_sequence(platform, shop_id, conversation_id),
            "conversation_id",
            0.95,
        )
    if buyer_id:
        add_rows(store.find_sessions_by_participant(platform, shop_id, buyer_id), "buyer_actor_id", 0.85)
    if not candidates:
        hint = (request.hint_text or "").strip()
        for text in ([hint] if hint else []) + request.recent_texts:
            add_rows(store.find_sessions_by_message_text(platform, shop_id, text), "ui_message_hint", 0.55)
            if len(candidates) >= 20:
                break

    if len(candidates) == 1:
        best = candidates[0]
        return SessionFocusResolveResponse(
            matched=True,
            session_id=best.session_id,
            session_key=best.session_key,
            latest_push_sequence=best.latest_push_sequence,
            confidence=best.confidence,
            match_reason=best.match_reason,
            candidates=candidates,
        )

    return SessionFocusResolveResponse(matched=False, candidates=candidates[:20])


@router.get("/v1/sessions")
async def list_sessions(limit: int = Query(default=50, ge=1, le=200), store: SQLiteStore = Depends(get_store)) -> dict[str, object]:
    """List recent canonical sessions for the management console."""

    sessions = store.list_sessions(limit)
    return {"items": sessions, "total": len(sessions)}


@router.get("/v1/sessions/{session_id}/messages")
async def list_session_messages(
    session_id: str, limit: int = Query(default=50, ge=1, le=500), store: SQLiteStore = Depends(get_store)
) -> dict[str, object]:
    """Return ordered messages for one canonical session."""

    session = store.get_session(session_id)
    if session is None:
        raise HTTPException(status_code=404, detail="session not found")
    messages = store.list_session_messages(session_id, limit)
    return {"items": messages, "total": len(messages), "session": session}
