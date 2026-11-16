"""FastAPI routes for the first vertical slice."""

import asyncio
import contextlib
import json
import mimetypes
import os
import secrets
import time
from datetime import UTC, datetime
from io import BytesIO
from pathlib import Path
from uuid import uuid4

from fastapi import APIRouter, Depends, File, HTTPException, Query, Request, UploadFile, WebSocket, WebSocketDisconnect
from fastapi.responses import StreamingResponse

from cs_agent.ingestion.xlsx import import_workbook, summarize_units
from cs_agent.schemas import (
    AttachmentUploadResponse,
    CollectorHeartbeat,
    DecisionRequest,
    DecisionResponse,
    EventBatchRequest,
    EventBatchResponse,
    KnowledgeChangeRequest,
    KnowledgeChangeResponse,
    KnowledgeImportResponse,
    KnowledgeListResponse,
    KnowledgeProposalListResponse,
    KnowledgeProposalRequest,
    KnowledgeProposalResponse,
    LLMConfigResponse,
    LLMConfigUpdate,
    PlatformEvent,
    PlatformEventResponse,
    SessionFocusCandidate,
    SessionFocusResolveRequest,
    SessionFocusResolveResponse,
    SessionResolveRequest,
    SessionResolveResponse,
)
from cs_agent.services.agent_runtime import LangGraphDecisionService, create_decision_service
from cs_agent.services.agent_tools import default_tool_registry
from cs_agent.services.ingestion import EventValidationError, IngestionService
from cs_agent.services.knowledge import KnowledgeService
from cs_agent.services.knowledge_workflow import KnowledgeWorkflowError, KnowledgeWorkflowService
from cs_agent.services.llm import LLMService
from cs_agent.services.overlay import OverlayHub
from cs_agent.services.sessions import SessionService
from cs_agent.storage.sqlite import SQLiteStore

router = APIRouter()


def get_store() -> SQLiteStore:
    """Resolve the store from the application state."""

    from cs_agent.main import runtime

    return runtime.store


def _authenticate_collector(request: Request, provided_collector_id: str | None = None) -> str | None:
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


def _is_outbound_customer_service_message(event: object) -> bool:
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


def _schedule_decision(request: Request, session_id: str | None, revision: int | None) -> None:
    """Hand a newly accepted session revision to the batching scheduler."""

    if not session_id:
        return
    scheduler = getattr(request.app.state, "decision_scheduler", None)
    if scheduler is not None:
        asyncio.create_task(scheduler.submit(session_id, revision))


def _authorize_overlay(token: str | None) -> None:
    """Enforce the optional per-install overlay token."""

    expected = (os.getenv("CS_AGENT_OVERLAY_TOKEN") or "").strip()
    if expected and not secrets.compare_digest(token or "", expected):
        raise HTTPException(status_code=401, detail="overlay token is invalid")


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


@router.post("/v1/knowledge/import/xlsx", response_model=KnowledgeImportResponse)
async def import_xlsx(file: UploadFile = File(...), store: SQLiteStore = Depends(get_store)) -> KnowledgeImportResponse:
    """Import rows from an Excel knowledge source into draft units."""

    contents = await file.read()
    units = import_workbook(BytesIO(contents), file.filename or "uploaded.xlsx")
    saved_units = [store.add_knowledge(unit) for unit in units]
    kind_counts, clarification_count = summarize_units(units)
    return KnowledgeImportResponse(
        source_file=file.filename or "uploaded.xlsx",
        imported_count=len(units),
        kind_counts=kind_counts,
        clarification_count=clarification_count,
        knowledge_ids=[unit.knowledge_id for unit in saved_units],
    )


@router.post("/v1/attachments", response_model=AttachmentUploadResponse)
async def upload_attachment(file: UploadFile = File(...)) -> AttachmentUploadResponse:
    """Store a small console image for the next decision request."""
    content_type = file.content_type or mimetypes.guess_type(file.filename or "")[0] or ""
    if not content_type.startswith("image/"):
        raise HTTPException(status_code=415, detail="目前只支持上传图片。")
    contents = await file.read()
    if len(contents) > 10 * 1024 * 1024:
        raise HTTPException(status_code=413, detail="图片不能超过 10 MB。")
    attachment_id = f"att_{uuid4().hex}"
    root = Path("data/attachments")
    root.mkdir(parents=True, exist_ok=True)
    suffix = Path(file.filename or "image").suffix.lower() or ".img"
    (root / f"{attachment_id}{suffix}").write_bytes(contents)
    return AttachmentUploadResponse(
        attachment_id=attachment_id, content_type=content_type,
        file_name=file.filename or f"{attachment_id}{suffix}", size=len(contents),
    )


@router.get("/v1/knowledge", response_model=KnowledgeListResponse)
async def list_knowledge(
    status: str | None = Query(default=None), store: SQLiteStore = Depends(get_store)
) -> KnowledgeListResponse:
    """List the current tenant's imported knowledge."""

    items = store.list_knowledge(status=status)
    return KnowledgeListResponse(items=items, total=len(items))


@router.post("/v1/knowledge/proposals", response_model=KnowledgeProposalResponse)
async def create_knowledge_proposal(
    request: KnowledgeProposalRequest, store: SQLiteStore = Depends(get_store)
) -> KnowledgeProposalResponse:
    """Create a reviewable knowledge proposal."""

    return KnowledgeProposalResponse(**KnowledgeWorkflowService(store).create_proposal(request.model_dump()))


@router.get("/v1/knowledge/proposals", response_model=KnowledgeProposalListResponse)
async def list_knowledge_proposals(
    status: str | None = Query(default=None), store: SQLiteStore = Depends(get_store)
) -> KnowledgeProposalListResponse:
    """List knowledge proposals for human review."""

    items = KnowledgeWorkflowService(store).list_proposals(status)
    return KnowledgeProposalListResponse(items=items, total=len(items))


@router.post("/v1/knowledge/proposals/{proposal_id}/approve", response_model=KnowledgeProposalResponse)
async def approve_knowledge_proposal(
    proposal_id: str, store: SQLiteStore = Depends(get_store)
) -> KnowledgeProposalResponse:
    """Approve and publish one knowledge proposal."""

    try:
        result = KnowledgeWorkflowService(store).approve(proposal_id)
    except KnowledgeWorkflowError as exc:
        status_code = {"NOT_FOUND": 404, "CONFLICT": 409, "VERSION_CONFLICT": 409}.get(exc.code, 400)
        raise HTTPException(status_code=status_code, detail=exc.message) from exc
    return KnowledgeProposalResponse(**result)


@router.post("/v1/knowledge/proposals/{proposal_id}/reject", response_model=KnowledgeProposalResponse)
async def reject_knowledge_proposal(
    proposal_id: str, reason: str = "", store: SQLiteStore = Depends(get_store)
) -> KnowledgeProposalResponse:
    """Reject one knowledge proposal."""

    try:
        result = KnowledgeWorkflowService(store).reject(proposal_id, reason=reason)
    except KnowledgeWorkflowError as exc:
        status_code = {"NOT_FOUND": 404, "CONFLICT": 409}.get(exc.code, 400)
        raise HTTPException(status_code=status_code, detail=exc.message) from exc
    return KnowledgeProposalResponse(**result)


@router.post("/v1/knowledge/{knowledge_id}/approve", response_model=KnowledgeListResponse)
async def approve_imported_knowledge(
    knowledge_id: str, store: SQLiteStore = Depends(get_store)
) -> KnowledgeListResponse:
    """Approve one imported draft so it can enter decision retrieval."""

    try:
        KnowledgeWorkflowService(store).approve_imported(knowledge_id)
    except KnowledgeWorkflowError as exc:
        raise HTTPException(status_code=404 if exc.code == "NOT_FOUND" else 400, detail=exc.message) from exc
    items = store.list_knowledge(status="published")
    return KnowledgeListResponse(items=items, total=len(items))


@router.post("/v1/knowledge/changesets", response_model=KnowledgeChangeResponse)
async def change_knowledge(
    request: KnowledgeChangeRequest, store: SQLiteStore = Depends(get_store)
) -> KnowledgeChangeResponse:
    """Handle a user-initiated natural-language knowledge operation."""

    return KnowledgeService(store).handle_change(request)


@router.post("/v1/platform/events", response_model=PlatformEventResponse)
async def ingest_platform_event(
    event: PlatformEvent, request: Request, store: SQLiteStore = Depends(get_store)
) -> PlatformEventResponse:
    """Accept a normalized event from a local collector or platform adapter."""

    collector_id = _authenticate_collector(request, event.collector_id)
    if collector_id and not event.collector_id:
        event.collector_id = collector_id
    result = IngestionService(store).ingest_legacy(event)
    if not _is_outbound_customer_service_message(event):
        _schedule_decision(request, result.session_id, result.context_revision)
    return result


@router.post("/v1/platform/events/batch", response_model=EventBatchResponse)
async def ingest_platform_event_batch(
    batch: EventBatchRequest, request: Request, store: SQLiteStore = Depends(get_store)
) -> EventBatchResponse:
    """Accept a collector batch and acknowledge each event independently."""

    _authenticate_collector(request)
    service = IngestionService(store)
    accepted: list[str] = []
    duplicates: list[str] = []
    rejected: list[dict[str, object]] = []
    for event in batch.events:
        event_id = str(event.get("event_id") or "") if isinstance(event, dict) else ""
        try:
            result = service.ingest_standard(event)
        except EventValidationError as exc:
            rejected.append({"event_id": event_id, "code": exc.code, "message": exc.message})
            continue
        except Exception as exc:  # noqa: BLE001 - batch reports failures per event
            rejected.append(
                {"event_id": event_id, "code": "PROCESSING_ERROR", "message": f"{type(exc).__name__}"}
            )
            continue
        if result.duplicate:
            duplicates.append(result.event_id or event_id)
        elif result.accepted:
            accepted.append(result.event_id or event_id)
            if not _is_outbound_customer_service_message(event):
                _schedule_decision(request, result.session_id, result.context_revision)
    return EventBatchResponse(
        batch_id=batch.batch_id or f"batch_{uuid4().hex[:12]}",
        accepted=accepted,
        duplicates=duplicates,
        rejected=rejected,
        server_time=datetime.now(UTC),
    )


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

    _authorize_overlay(token)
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

    _authorize_overlay(token)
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
    token: str | None = Query(default=None),
    store: SQLiteStore = Depends(get_store),
) -> dict[str, object]:
    """Record an overlay action over HTTP; the WebSocket path is optional."""

    _authorize_overlay(token)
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
) -> None:
    """Stream decision pushes to the Overlay Companion and collect acks/actions."""

    store = get_store()
    try:
        _authorize_overlay(token)
    except HTTPException:
        await websocket.close(code=4401)
        return
    hub: OverlayHub = websocket.app.state.overlay_hub
    await hub.connect(websocket, session_key or "*")
    try:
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
            elif message_type in {"sync", "cache_state"}:
                # Full-duplex cache reconciliation.  The client reports the
                # highest contiguous per-session push sequence it has; the server
                # replies only with later pushes.  Timestamps are not used as the
                # authority because LLM latency and clock skew make them ambiguous.
                requested = message.get("sessions")
                requested_items = requested if isinstance(requested, list) else []
                synced = 0
                for entry in requested_items[:50]:
                    if not isinstance(entry, dict):
                        continue
                    entry_key = str(entry.get("session_key") or "").strip()
                    if not entry_key:
                        continue
                    try:
                        after_sequence = max(0, int(entry.get("last_sequence") or 0))
                    except (TypeError, ValueError):
                        after_sequence = 0
                    missing = store.list_overlay_pushes(entry_key, after_sequence, limit=200)
                    for item in missing:
                        await websocket.send_json(item["payload"])
                        synced += 1
                await websocket.send_json(
                    {
                        "type": "sync_complete",
                        "requested_sessions": len(requested_items[:50]),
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


@router.post("/v1/platform/collectors/heartbeat")
async def collector_heartbeat(heartbeat: CollectorHeartbeat, request: Request) -> dict[str, object]:
    """Track a local collector instance's latest liveness metadata."""

    collector_id = _authenticate_collector(request, heartbeat.collector_id) or heartbeat.collector_id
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


@router.get("/v1/debug/overlay-hub")
async def debug_overlay_hub() -> dict[str, object]:
    """Return live Overlay WebSocket connection counts for troubleshooting."""

    from cs_agent.main import runtime

    return runtime.overlay_hub.snapshot()


@router.get("/v1/agent/tools")
async def list_agent_tools() -> dict[str, object]:
    """List tools available to the LangGraph decision runtime."""

    items = default_tool_registry().describe_tools()
    return {"items": items, "total": len(items)}


@router.get("/v1/agent/graph")
async def describe_agent_graph() -> dict[str, object]:
    """Return the current agent graph and registered tools for diagnostics."""

    return {
        "runtime": os.getenv("CS_AGENT_AGENT_RUNTIME", "langgraph"),
        "graph": LangGraphDecisionService.graph_definition(),
        "tools": default_tool_registry().describe_tools(),
    }


@router.post("/v1/context/decision", response_model=DecisionResponse)
async def build_decision_context(request: DecisionRequest, store: SQLiteStore = Depends(get_store)) -> DecisionResponse:
    """Build a grounded local recommendation and operator signals."""

    return await create_decision_service(store).decide(request)


@router.post("/v1/context/decision/stream")
async def stream_decision_context(request: DecisionRequest, store: SQLiteStore = Depends(get_store)) -> StreamingResponse:
    """Stream decision stages and model deltas as server-sent events."""

    async def events():
        queue: asyncio.Queue[dict[str, object] | None] = asyncio.Queue()

        async def stage(message: str) -> None:
            await queue.put({"event": "stage", "data": {"message": message}})

        async def token(delta: str) -> None:
            await queue.put({"event": "token", "data": {"text": delta}})

        async def partial(data: dict[str, object]) -> None:
            await queue.put({"event": "partial", "data": data})

        async def produce() -> None:
            try:
                result = await create_decision_service(store).decide(
                    request, on_stage=stage, on_token=token, on_partial=partial
                )
                await queue.put({"event": "result", "data": result.model_dump(mode="json")})
            except Exception as exc:  # noqa: BLE001 - stream must close with a safe client error
                await queue.put({"event": "error", "data": {"message": f"决策生成失败：{type(exc).__name__}"}})
            finally:
                await queue.put(None)

        task = asyncio.create_task(produce())
        try:
            while True:
                item = await queue.get()
                if item is None:
                    break
                yield f"event: {item['event']}\ndata: {json.dumps(item['data'], ensure_ascii=False)}\n\n"
        finally:
            if not task.done():
                task.cancel()
                with contextlib.suppress(asyncio.CancelledError):
                    await task

    return StreamingResponse(
        events(),
        media_type="text/event-stream",
        headers={"Cache-Control": "no-cache", "X-Accel-Buffering": "no"},
    )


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

    from cs_agent.services.llm_gateway import LLMGateway

    gateway = LLMGateway(store)
    return {"items": gateway.health(), "recent_calls": store.list_llm_calls(20)}


@router.post("/v1/llm/endpoints/{endpoint_id}/test")
async def test_llm_endpoint(endpoint_id: str, store: SQLiteStore = Depends(get_store)) -> dict[str, object]:
    """Test one configured endpoint directly."""

    from cs_agent.services.llm_gateway import LLMGateway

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
