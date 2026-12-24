"""Standard event ingestion endpoints for collectors and the native agent."""

from __future__ import annotations

import mimetypes
import os
from datetime import UTC, datetime
from pathlib import Path
from uuid import uuid4

from fastapi import APIRouter, Depends, File, HTTPException, Request, UploadFile

from cs_agent.api.deps import (
    authenticate_collector,
    get_store,
    is_outbound_customer_service_message,
    refresh_pending_decision,
    schedule_decision,
)
from cs_agent.ingestion.service import EventValidationError, IngestionService
from cs_agent.schemas import (
    AttachmentUploadResponse,
    EventBatchRequest,
    EventBatchResponse,
    PlatformEvent,
    PlatformEventResponse,
)
from cs_agent.storage.sqlite import SQLiteStore

router = APIRouter()


@router.post("/v1/platform/events", response_model=PlatformEventResponse)
async def ingest_platform_event(
    event: PlatformEvent, request: Request, store: SQLiteStore = Depends(get_store)
) -> PlatformEventResponse:
    """Accept a normalized event from a local collector or platform adapter."""

    collector_id = authenticate_collector(request, event.collector_id)
    if collector_id and not event.collector_id:
        event.collector_id = collector_id
    result = IngestionService(store).ingest_legacy(event)
    schedulable = bool(result.session_id) and result.session_state not in {"provisional", "ambiguous"}
    if schedulable and not is_outbound_customer_service_message(event):
        schedule_decision(request, result.session_id, result.context_revision)
    elif schedulable:
        refresh_pending_decision(request, result.session_id, result.context_revision)
    return result


@router.post("/v1/platform/events/batch", response_model=EventBatchResponse)
async def ingest_platform_event_batch(
    batch: EventBatchRequest, request: Request, store: SQLiteStore = Depends(get_store)
) -> EventBatchResponse:
    """Accept a collector batch and acknowledge each event independently."""

    authenticate_collector(request)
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
            schedulable = bool(result.session_id) and result.session_state not in {
                "provisional",
                "ambiguous",
            }
            if not schedulable:
                continue
            if (
                event.get("message_type") == "platform.message.created"
                and not is_outbound_customer_service_message(event)
            ):
                schedule_decision(request, result.session_id, result.context_revision)
            else:
                refresh_pending_decision(request, result.session_id, result.context_revision)
    return EventBatchResponse(
        batch_id=batch.batch_id or f"batch_{uuid4().hex[:12]}",
        accepted=accepted,
        duplicates=duplicates,
        rejected=rejected,
        server_time=datetime.now(UTC),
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
    root = Path(os.getenv("CS_AGENT_ATTACHMENT_DIR", "data/attachments"))
    root.mkdir(parents=True, exist_ok=True)
    suffix = Path(file.filename or "image").suffix.lower() or ".img"
    (root / f"{attachment_id}{suffix}").write_bytes(contents)
    return AttachmentUploadResponse(
        attachment_id=attachment_id, content_type=content_type,
        file_name=file.filename or f"{attachment_id}{suffix}", size=len(contents),
    )
