"""Standard event ingestion endpoints for collectors and the native agent."""

from __future__ import annotations

import asyncio
import mimetypes
import os
import re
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


def _fact_signature(
    store: SQLiteStore,
    *,
    conversation_id: str,
    platform: str,
    shop_id: str,
    account_id: str | None,
) -> tuple[tuple[str, ...], ...]:
    """Snapshot order/logistics facts that affect an existing decision draft."""

    if not conversation_id:
        return ()
    conversation = store.get_conversation(
        conversation_id,
        platform=platform or None,
        shop_id=shop_id or None,
        account_id=(account_id or "") if (platform and shop_id) else None,
    ) or {}
    by_order = conversation.get("facts_by_order")
    if not isinstance(by_order, dict):
        return ()
    signature: list[tuple[str, ...]] = []
    for order_id, entry in sorted(by_order.items()):
        if not isinstance(entry, dict):
            continue
        for kind in ("order", "logistics"):
            fact = entry.get(kind)
            if not isinstance(fact, dict):
                continue
            nodes = fact.get("nodes")
            signature.append(
                (
                    str(order_id),
                    kind,
                    str(fact.get("status") or ""),
                    str(fact.get("amount") or ""),
                    str(fact.get("mail_no") or ""),
                    str(fact.get("company") or ""),
                    str(len(nodes)) if isinstance(nodes, list) else "0",
                )
            )
    return tuple(signature)


def _should_recompute_for_fact_change(
    store: SQLiteStore,
    session_id: str,
    before: tuple[tuple[str, ...], ...],
    after: tuple[tuple[str, ...], ...],
) -> bool:
    """Only recompute an existing draft when facts actually changed, outside cooldown."""

    if before == after or not after or not session_id:
        return False
    decisions = store.list_decisions(session_id, limit=1)
    if not decisions:
        return False
    cooldown = float(os.getenv("CS_AGENT_FACT_RECOMPUTE_COOLDOWN_S", "10"))
    try:
        created = datetime.fromisoformat(str(decisions[0]["created_at"]))
        if created.tzinfo is None:
            created = created.replace(tzinfo=UTC)
        if (datetime.now(UTC) - created).total_seconds() < cooldown:
            return False
    except (ValueError, TypeError, KeyError):
        return False
    return True


@router.post("/v1/platform/events", response_model=PlatformEventResponse)
async def ingest_platform_event(
    event: PlatformEvent, request: Request, store: SQLiteStore = Depends(get_store)
) -> PlatformEventResponse:
    """Accept a normalized event from a local collector or platform adapter."""

    collector_id = authenticate_collector(request, event.collector_id)
    if collector_id and not event.collector_id:
        event.collector_id = collector_id
    before = _fact_signature(
        store,
        conversation_id=event.conversation_id,
        platform=event.platform,
        shop_id=event.shop_id,
        account_id=event.operator_account,
    )
    result = IngestionService(store).ingest_legacy(event)
    schedulable = bool(result.session_id) and result.session_state not in {"provisional", "ambiguous"}
    fact_changed = _should_recompute_for_fact_change(
        store,
        result.session_id,
        before,
        _fact_signature(
            store,
            conversation_id=event.conversation_id,
            platform=event.platform,
            shop_id=event.shop_id,
            account_id=event.operator_account,
        ),
    ) if schedulable else False
    if schedulable and (fact_changed or not is_outbound_customer_service_message(event)):
        schedule_decision(request, result.session_id, result.context_revision)
    elif schedulable:
        refresh_pending_decision(request, result.session_id, result.context_revision)
    return result


def _ingest_batch_sync(
    store: SQLiteStore, batch: EventBatchRequest
) -> tuple[list[str], list[str], list[dict[str, object]], list[tuple[str, str, int | None]]]:
    """Persist one collector batch atomically and collect follow-up scheduling actions."""

    service = IngestionService(store)
    accepted: list[str] = []
    duplicates: list[str] = []
    rejected: list[dict[str, object]] = []
    actions: list[tuple[str, str, int | None]] = []
    with store.transaction():
        for event in batch.events:
            event_id = str(event.get("event_id") or "") if isinstance(event, dict) else ""
            payload = event.get("payload") if isinstance(event, dict) else None
            payload = payload if isinstance(payload, dict) else {}
            before = _fact_signature(
                store,
                conversation_id=str(payload.get("conversation_id") or ""),
                platform=str(payload.get("platform") or ""),
                shop_id=str(payload.get("shop_id") or ""),
                account_id=str(payload.get("account_id") or payload.get("operator_account") or ""),
            )
            try:
                with store.transaction():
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
                fact_changed = _should_recompute_for_fact_change(
                    store,
                    result.session_id,
                    before,
                    _fact_signature(
                        store,
                        conversation_id=str(payload.get("conversation_id") or ""),
                        platform=str(payload.get("platform") or ""),
                        shop_id=str(payload.get("shop_id") or ""),
                        account_id=str(payload.get("account_id") or payload.get("operator_account") or ""),
                    ),
                )
                if (
                    event.get("message_type") == "platform.message.created"
                    and not is_outbound_customer_service_message(event)
                ) or fact_changed:
                    actions.append(("schedule", str(result.session_id), result.context_revision))
                else:
                    actions.append(("refresh", str(result.session_id), result.context_revision))
    return accepted, duplicates, rejected, actions


@router.post("/v1/platform/events/batch", response_model=EventBatchResponse)
async def ingest_platform_event_batch(
    batch: EventBatchRequest, request: Request, store: SQLiteStore = Depends(get_store)
) -> EventBatchResponse:
    """Accept a collector batch and acknowledge each event independently."""

    authenticate_collector(request)
    accepted, duplicates, rejected, actions = await asyncio.to_thread(_ingest_batch_sync, store, batch)
    for kind, session_id, revision in actions:
        if kind == "schedule":
            schedule_decision(request, session_id, revision)
        else:
            refresh_pending_decision(request, session_id, revision)
    return EventBatchResponse(
        batch_id=batch.batch_id or f"batch_{uuid4().hex[:12]}",
        accepted=accepted,
        duplicates=duplicates,
        rejected=rejected,
        server_time=datetime.now(UTC),
    )


async def _upload_image_bytes(attachment_id: str, file: UploadFile) -> AttachmentUploadResponse:
    content_type = file.content_type or mimetypes.guess_type(file.filename or "")[0] or ""
    if not content_type.startswith("image/"):
        raise HTTPException(status_code=415, detail="目前只支持上传图片。")
    contents = await file.read()
    if len(contents) > 10 * 1024 * 1024:
        raise HTTPException(status_code=413, detail="图片不能超过 10 MB。")
    root = Path(os.getenv("CS_AGENT_ATTACHMENT_DIR", "data/attachments"))
    root.mkdir(parents=True, exist_ok=True)
    suffix = Path(file.filename or "image").suffix.lower() or ".img"
    await _write_attachment(root / f"{attachment_id}{suffix}", contents)
    return AttachmentUploadResponse(
        attachment_id=attachment_id, content_type=content_type,
        file_name=file.filename or f"{attachment_id}{suffix}", size=len(contents),
    )


async def _write_attachment(path: Path, contents: bytes) -> None:
    import asyncio

    await asyncio.to_thread(path.write_bytes, contents)


@router.post("/v1/attachments", response_model=AttachmentUploadResponse)
async def upload_attachment(file: UploadFile = File(...)) -> AttachmentUploadResponse:
    """Store a small console image for the next decision request."""

    return await _upload_image_bytes(f"att_{uuid4().hex}", file)


@router.post("/v1/attachments/{attachment_id}", response_model=AttachmentUploadResponse)
async def upload_collector_attachment(
    attachment_id: str, request: Request, file: UploadFile = File(...)
) -> AttachmentUploadResponse:
    """Bind collector-prefetched image bytes to an event ``att_*`` id."""

    authenticate_collector(request)
    if not re.fullmatch(r"att_[0-9A-Za-z_-]{1,64}", attachment_id):
        raise HTTPException(status_code=400, detail="attachment_id 格式不合法。")
    return await _upload_image_bytes(attachment_id, file)
