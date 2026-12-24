"""Reviewable knowledge proposal and approval workflow."""

from __future__ import annotations

from datetime import UTC, datetime
from typing import Any
from uuid import uuid4

from cs_agent.schemas import KnowledgeUnit
from cs_agent.storage.sqlite import SQLiteStore


class KnowledgeWorkflowError(ValueError):
    """A proposal operation is invalid or conflicts with current state."""

    def __init__(self, code: str, message: str) -> None:
        super().__init__(message)
        self.code = code
        self.message = message


class KnowledgeWorkflowService:
    """Draft, approve, reject, and archive knowledge through proposals."""

    def __init__(self, store: SQLiteStore) -> None:
        self.store = store

    def create_proposal(self, request: dict[str, Any]) -> dict[str, Any]:
        """Create a proposal for a new, updated, or archived knowledge item."""

        operation = request.get("operation")
        if operation not in {"create", "update", "archive"}:
            raise KnowledgeWorkflowError("VALIDATION_ERROR", "operation is invalid")
        title = str(request.get("title") or "").strip()
        content = str(request.get("content") or "").strip()
        if not title:
            raise KnowledgeWorkflowError("VALIDATION_ERROR", "title is required")
        if operation != "archive" and not content:
            raise KnowledgeWorkflowError("VALIDATION_ERROR", "content is required")

        base = None
        if operation in {"update", "archive"}:
            base_id = str(request.get("base_knowledge_id") or "").strip()
            if not base_id:
                raise KnowledgeWorkflowError("VALIDATION_ERROR", "base_knowledge_id is required")
            base = self.store.get_knowledge(base_id)
            if base is None:
                raise KnowledgeWorkflowError("NOT_FOUND", "base knowledge not found")
            expected_version = request.get("expected_version")
            if expected_version is not None and int(expected_version) != base.version:
                raise KnowledgeWorkflowError("VERSION_CONFLICT", "knowledge version has changed")

        if operation == "create":
            proposed = KnowledgeUnit(
                knowledge_id=f"kn_{uuid4().hex[:16]}",
                tenant_id="default",
                shop_ids=_scope_ids(request.get("shop_ids")),
                product_ids=_scope_ids(request.get("product_ids")),
                kind=request.get("kind", "unknown"),
                title=title,
                trigger=str(request.get("trigger") or ""),
                content=content,
                notes=str(request.get("notes") or ""),
                conditions=list(request.get("conditions") or []),
                constraints=list(request.get("constraints") or []),
                variables=list(request.get("variables") or []),
                risk_flags=list(request.get("risk_flags") or []),
                status="draft",
                source=None,
                version=1,
                created_at=datetime.now(UTC),
            )
        else:
            assert base is not None
            update = {
                "kind": request.get("kind", base.kind),
                "title": title,
                "trigger": str(request.get("trigger") or base.trigger),
                "content": content or base.content,
                "notes": str(request.get("notes") or base.notes),
                "shop_ids": _scope_ids(request.get("shop_ids")) or base.shop_ids,
                "product_ids": _scope_ids(request.get("product_ids")) or base.product_ids,
                "conditions": list(request.get("conditions") or base.conditions),
                "constraints": list(request.get("constraints") or base.constraints),
                "variables": list(request.get("variables") or base.variables),
                "risk_flags": list(request.get("risk_flags") or base.risk_flags),
            }
            proposed = base.model_copy(update={**update, "status": "draft" if operation == "update" else "archived"})

        proposal = {
            "proposal_id": f"knp_{uuid4().hex}",
            "tenant_id": "default",
            "operation": operation,
            "status": "proposed",
            "base_knowledge_id": base.knowledge_id if base else None,
            "proposed_payload": proposed.model_dump(mode="json"),
            "reason": str(request.get("reason") or ""),
            "evidence_event_ids": list(request.get("evidence_event_ids") or []),
            "expected_version": request.get("expected_version"),
            "created_at": datetime.now(UTC).isoformat(),
            "decided_at": None,
            "decided_by": None,
        }
        self.store.save_knowledge_proposal(proposal)
        self.store.add_audit(
            actor="knowledge-workflow",
            action="knowledge.proposal_created",
            object_type="knowledge_proposal",
            object_id=proposal["proposal_id"],
            details={"operation": operation, "title": title},
        )
        return proposal

    def list_proposals(self, status: str | None = None, limit: int = 100) -> list[dict[str, Any]]:
        return [self._public(item) for item in self.store.list_knowledge_proposals(status, limit)]

    def approve(self, proposal_id: str, decided_by: str = "operator") -> dict[str, Any]:
        """Approve a proposal and publish the resulting knowledge version."""

        proposal = self.store.get_knowledge_proposal(proposal_id)
        if proposal is None:
            raise KnowledgeWorkflowError("NOT_FOUND", "proposal not found")
        if proposal["status"] != "proposed":
            raise KnowledgeWorkflowError("CONFLICT", "proposal has already been decided")
        proposed = KnowledgeUnit.model_validate_json(proposal["proposed_payload"])
        if proposal["operation"] == "create":
            proposed = proposed.model_copy(update={"status": "published", "version": 1})
        elif proposal["operation"] == "update":
            base = self.store.get_knowledge(str(proposal["base_knowledge_id"]))
            if base is None:
                raise KnowledgeWorkflowError("NOT_FOUND", "base knowledge not found")
            proposed = proposed.model_copy(update={"status": "published", "version": base.version + 1})
        else:
            base = self.store.get_knowledge(str(proposal["base_knowledge_id"]))
            if base is None:
                raise KnowledgeWorkflowError("NOT_FOUND", "base knowledge not found")
            proposed = base.model_copy(update={"status": "archived", "version": base.version + 1})
        saved = self.store.add_knowledge(proposed)
        proposal = self.store.update_knowledge_proposal_status(
            proposal_id, "approved", decided_by=decided_by, applied_knowledge_id=saved.knowledge_id
        )
        self.store.add_audit(
            actor=decided_by,
            action="knowledge.proposal_approved",
            object_type="knowledge_proposal",
            object_id=proposal_id,
            details={"knowledge_id": saved.knowledge_id, "version": saved.version},
        )
        return self._public(proposal or {}, applied_knowledge_id=saved.knowledge_id)

    def approve_imported(self, knowledge_id: str, decided_by: str = "operator") -> KnowledgeUnit:
        """Approve an already imported draft without changing its content."""

        unit = self.store.get_knowledge(knowledge_id)
        if unit is None:
            raise KnowledgeWorkflowError("NOT_FOUND", "knowledge not found")
        if unit.status == "published":
            return unit
        next_version = unit.version if unit.status == "draft" else unit.version + 1
        published = unit.model_copy(update={"status": "published", "version": next_version})
        saved = self.store.add_knowledge(published)
        self.store.add_audit(
            actor=decided_by,
            action="knowledge.imported_approved",
            object_type="knowledge_unit",
            object_id=saved.knowledge_id,
            details={"version": saved.version},
        )
        return saved

    def reject(self, proposal_id: str, decided_by: str = "operator", reason: str = "") -> dict[str, Any]:
        proposal = self.store.get_knowledge_proposal(proposal_id)
        if proposal is None:
            raise KnowledgeWorkflowError("NOT_FOUND", "proposal not found")
        if proposal["status"] != "proposed":
            raise KnowledgeWorkflowError("CONFLICT", "proposal has already been decided")
        proposal = self.store.update_knowledge_proposal_status(proposal_id, "rejected", decided_by=decided_by)
        self.store.add_audit(
            actor=decided_by,
            action="knowledge.proposal_rejected",
            object_type="knowledge_proposal",
            object_id=proposal_id,
            details={"reason": reason},
        )
        return self._public(proposal or {})

    def _public(self, item: dict[str, Any], *, applied_knowledge_id: str | None = None) -> dict[str, Any]:
        payload = json_loads(item.get("proposed_payload") or "{}")
        return {
            "proposal_id": item.get("proposal_id"),
            "tenant_id": item.get("tenant_id"),
            "operation": item.get("operation"),
            "status": item.get("status"),
            "base_knowledge_id": item.get("base_knowledge_id"),
            "proposed_payload": payload,
            "reason": item.get("reason") or "",
            "evidence_event_ids": json_loads(item.get("evidence_event_ids") or "[]"),
            "expected_version": item.get("expected_version"),
            "created_at": item.get("created_at"),
            "decided_at": item.get("decided_at"),
            "decided_by": item.get("decided_by"),
            "applied_knowledge_id": applied_knowledge_id or payload.get("applied_knowledge_id"),
        }


def _scope_ids(value: Any) -> list[str]:
    """Normalize optional shop/product scope identifiers."""

    if not isinstance(value, list):
        return []
    cleaned: list[str] = []
    for item in value[:50]:
        if isinstance(item, str):
            text = item.strip()
        elif isinstance(item, int) and not isinstance(item, bool):
            text = str(item)
        else:
            continue
        if text and text not in cleaned:
            cleaned.append(text[:100])
    return cleaned


def json_loads(raw: Any) -> Any:
    import json

    if isinstance(raw, (dict, list)):
        return raw
    try:
        return json.loads(raw)
    except (TypeError, json.JSONDecodeError):
        return []
