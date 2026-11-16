"""Knowledge import, review workflow, and natural-language change endpoints."""

from __future__ import annotations

from io import BytesIO

from fastapi import APIRouter, Depends, File, HTTPException, Query, UploadFile

from cs_agent.api.deps import get_store
from cs_agent.knowledge.service import KnowledgeService
from cs_agent.knowledge.workflow import KnowledgeWorkflowError, KnowledgeWorkflowService
from cs_agent.knowledge.xlsx_import import import_workbook, summarize_units
from cs_agent.schemas import (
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
