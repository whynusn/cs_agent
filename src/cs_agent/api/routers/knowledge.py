"""Knowledge import, review workflow, and natural-language change endpoints."""

from __future__ import annotations

from io import BytesIO
from typing import Any

from fastapi import APIRouter, Depends, File, HTTPException, Query, UploadFile

from cs_agent.api.deps import get_store
from cs_agent.knowledge.service import KnowledgeService
from cs_agent.knowledge.workflow import KnowledgeWorkflowError, KnowledgeWorkflowService
from cs_agent.knowledge.xlsx_import import import_workbook, summarize_units
from cs_agent.schemas import (
    KnowledgeApproveBatchRequest,
    KnowledgeApproveBatchResponse,
    KnowledgeChangeRequest,
    KnowledgeChangeResponse,
    KnowledgeImportResponse,
    KnowledgeListResponse,
    KnowledgeProposalListResponse,
    KnowledgeProposalRequest,
    KnowledgeProposalResponse,
)
from cs_agent.storage.sqlite import SQLiteStore

router = APIRouter()


def _proposal_payload_from_unit(base_id: str, unit, reason: str, expected_version: int | None = None) -> dict[str, Any]:
    data = unit.model_dump(exclude={"knowledge_id", "version", "created_at", "source_key", "status"})
    return {
        "operation": "update",
        "base_knowledge_id": base_id,
        "tenant_id": unit.tenant_id,
        "expected_version": expected_version,
        "status": "draft",
        "reason": reason,
        **data,
    }


@router.post("/v1/knowledge/import/xlsx", response_model=KnowledgeImportResponse)
async def import_xlsx(
    file: UploadFile = File(...),
    tenant_id: str = Query(default="default"),
    shop_id: str | None = Query(default=None),
    product_ids: list[str] | None = Query(default=None),
    auto_publish: bool = Query(default=False),
    store: SQLiteStore = Depends(get_store),
) -> KnowledgeImportResponse:
    """Compile Excel rows into draft knowledge units (or publish when auto_publish=True).

    Idempotent per source row: unchanged rows are skipped without version bumps;
    edits to already-published rows create ``update`` proposals rather than
    knocking live rules back to draft.
    """

    contents = await file.read()
    filename = file.filename or "uploaded.xlsx"
    units = import_workbook(
        BytesIO(contents),
        filename,
        tenant_id=tenant_id,
        shop_id=shop_id,
        product_ids=product_ids,
    )
    workflow = KnowledgeWorkflowService(store)
    knowledge_ids: list[str] = []
    proposal_ids: list[str] = []
    skipped = 0
    updated = 0
    published = 0
    new_drafts = 0
    for unit in units:
        existing = (
            store.find_knowledge_by_source_key(unit.tenant_id, unit.source_key)
            if unit.source_key
            else None
        )
        if existing is None:
            saved = store.add_knowledge(unit)
            new_drafts += 1
            if auto_publish:
                saved = workflow.approve_imported(saved.knowledge_id)
                published += 1
            knowledge_ids.append(saved.knowledge_id)
            continue
        same_content = (
            store._knowledge_content_fingerprint(existing)
            == store._knowledge_content_fingerprint(unit)
        )
        if existing.status == "published":
            if same_content and not (shop_id and shop_id not in existing.shop_ids):
                skipped += 1
                continue
            proposal = workflow.create_proposal(
                _proposal_payload_from_unit(
                    existing.knowledge_id,
                    unit,
                    "Excel 重新导入产生内容变更，需审批后更新线上规则",
                    expected_version=existing.version,
                )
            )
            proposal_ids.append(proposal["proposal_id"])
            knowledge_ids.append(existing.knowledge_id)
            continue
        # Draft (or archived) row: version only when content actually changed.
        saved = store.add_knowledge(unit.model_copy(update={"status": "draft"}))
        if not same_content:
            updated += 1
        if auto_publish:
            saved = workflow.approve_imported(saved.knowledge_id)
            published += 1
        knowledge_ids.append(saved.knowledge_id)

    kind_counts, clarification_count = summarize_units(units)
    return KnowledgeImportResponse(
        source_file=filename,
        imported_count=len(knowledge_ids),
        kind_counts=kind_counts,
        clarification_count=clarification_count,
        knowledge_ids=knowledge_ids,
        skipped_count=skipped,
        updated_count=new_drafts + updated,
        published_count=published,
        proposal_ids=proposal_ids,
    )


@router.post("/v1/knowledge/approve-batch", response_model=KnowledgeApproveBatchResponse)
async def approve_knowledge_batch(
    request: KnowledgeApproveBatchRequest, store: SQLiteStore = Depends(get_store)
) -> KnowledgeApproveBatchResponse:
    """Approve multiple reviewed draft knowledge units at once."""

    workflow = KnowledgeWorkflowService(store)
    target_ids: list[str] = list(dict.fromkeys(request.knowledge_ids))
    if request.source_file and request.include_all_matching_drafts:
        for unit in store.list_knowledge(status="draft"):
            if (
                unit.source
                and unit.source.file_name == request.source_file
                and unit.knowledge_id not in target_ids
            ):
                target_ids.append(unit.knowledge_id)
    approved: list[str] = []
    skipped: list[str] = []
    for knowledge_id in target_ids:
        try:
            saved = workflow.approve_imported(knowledge_id)
            approved.append(saved.knowledge_id)
        except KnowledgeWorkflowError:
            skipped.append(knowledge_id)
    return KnowledgeApproveBatchResponse(
        approved_count=len(approved), approved_ids=approved, skipped_ids=skipped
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

    payload = request.model_dump(exclude_unset=True)
    return KnowledgeProposalResponse(**KnowledgeWorkflowService(store).create_proposal(payload))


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


@router.get("/v1/knowledge/{knowledge_id}/history")
async def get_knowledge_history(
    knowledge_id: str, store: SQLiteStore = Depends(get_store)
) -> dict[str, object]:
    """Return immutable recorded versions of a knowledge unit."""

    items = store.get_knowledge_history(knowledge_id)
    return {"items": [item.model_dump(mode="json") for item in items], "total": len(items)}


@router.post("/v1/knowledge/changesets", response_model=KnowledgeChangeResponse)
async def change_knowledge(
    request: KnowledgeChangeRequest, store: SQLiteStore = Depends(get_store)
) -> KnowledgeChangeResponse:
    """Handle a user-initiated natural-language knowledge operation."""

    return KnowledgeService(store).handle_change(request)
