"""FastAPI routes for the first vertical slice."""

import asyncio
import contextlib
import json
import mimetypes
from io import BytesIO
from pathlib import Path
from uuid import uuid4

from fastapi import APIRouter, Depends, File, Query, UploadFile
from fastapi.responses import StreamingResponse

from cs_agent.ingestion.xlsx import import_workbook, summarize_units
from cs_agent.schemas import (
    AttachmentUploadResponse,
    DecisionRequest,
    DecisionResponse,
    KnowledgeChangeRequest,
    KnowledgeChangeResponse,
    KnowledgeImportResponse,
    KnowledgeListResponse,
    LLMConfigResponse,
    LLMConfigUpdate,
    PlatformEvent,
    PlatformEventResponse,
)
from cs_agent.services.decision import DecisionService
from cs_agent.services.knowledge import KnowledgeService
from cs_agent.services.llm import LLMService
from cs_agent.services.platform import PlatformEventService
from cs_agent.storage.sqlite import SQLiteStore

router = APIRouter()


def get_store() -> SQLiteStore:
    """Resolve the store from the application state."""

    from cs_agent.main import runtime

    return runtime.store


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
    for unit in units:
        store.add_knowledge(unit)
    kind_counts, clarification_count = summarize_units(units)
    return KnowledgeImportResponse(
        source_file=file.filename or "uploaded.xlsx",
        imported_count=len(units),
        kind_counts=kind_counts,
        clarification_count=clarification_count,
        knowledge_ids=[unit.knowledge_id for unit in units],
    )


@router.post("/v1/attachments", response_model=AttachmentUploadResponse)
async def upload_attachment(file: UploadFile = File(...)) -> AttachmentUploadResponse:
    """Store a small console image for the next decision request."""
    content_type = file.content_type or mimetypes.guess_type(file.filename or "")[0] or ""
    if not content_type.startswith("image/"):
        from fastapi import HTTPException
        raise HTTPException(status_code=415, detail="目前只支持上传图片。")
    contents = await file.read()
    if len(contents) > 10 * 1024 * 1024:
        from fastapi import HTTPException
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
async def list_knowledge(store: SQLiteStore = Depends(get_store)) -> KnowledgeListResponse:
    """List the current tenant's imported knowledge."""

    items = store.list_knowledge()
    return KnowledgeListResponse(items=items, total=len(items))


@router.post("/v1/knowledge/changesets", response_model=KnowledgeChangeResponse)
async def change_knowledge(
    request: KnowledgeChangeRequest, store: SQLiteStore = Depends(get_store)
) -> KnowledgeChangeResponse:
    """Handle a user-initiated natural-language knowledge operation."""

    return KnowledgeService(store).handle_change(request)


@router.post("/v1/platform/events", response_model=PlatformEventResponse)
async def ingest_platform_event(event: PlatformEvent, store: SQLiteStore = Depends(get_store)) -> PlatformEventResponse:
    """Accept a normalized event from any platform adapter."""

    return PlatformEventService(store).ingest(event)


@router.post("/v1/context/decision", response_model=DecisionResponse)
async def build_decision_context(request: DecisionRequest, store: SQLiteStore = Depends(get_store)) -> DecisionResponse:
    """Build a grounded local recommendation and operator signals."""

    return await DecisionService(store).decide(request)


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
                result = await DecisionService(store).decide(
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
