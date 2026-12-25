"""Reviewable knowledge proposal and approval workflow."""

from __future__ import annotations

from datetime import UTC, datetime
from typing import Any
from uuid import uuid4

from cs_agent.schemas import KnowledgeUnit
from cs_agent.storage.sqlite import SQLiteStore

# Fields that an update proposal may override, including explicit clearing ("", []).
_UPDATE_FIELDS = (
    "kind",
    "title",
    "trigger",
    "content",
    "notes",
    "conditions",
    "constraints",
    "variables",
    "risk_flags",
    "application_mode",
    "template_mode",
    "intent",
    "layer",
    "priority",
    "params",
)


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
        """Create a proposal for a new, updated, or archived knowledge item.

        Update semantics: a key omitted from ``request`` (or explicitly ``None``)
        keeps ``base``'s value; ``""`` or ``[]`` explicitly clears that field.
        """

        operation = request.get("operation")
        if operation not in {"create", "update", "archive"}:
            raise KnowledgeWorkflowError("VALIDATION_ERROR", "operation is invalid")
        raw_title = request.get("title")
        title = str(raw_title).strip() if raw_title is not None else ""
        raw_content = request.get("content")
        content = str(raw_content).strip() if raw_content is not None else ""

        base = None
        tenant_id = str(request.get("tenant_id") or "default")
        if operation in {"update", "archive"}:
            base_id = str(request.get("base_knowledge_id") or "").strip()
            if not base_id:
                raise KnowledgeWorkflowError("VALIDATION_ERROR", "base_knowledge_id is required")
            base = self.store.get_knowledge(base_id)
            if base is None:
                raise KnowledgeWorkflowError("NOT_FOUND", "base knowledge not found")
            tenant_id = base.tenant_id
            if operation == "update" and not title:
                title = base.title
            expected_version = request.get("expected_version")
            if expected_version is not None and int(expected_version) != base.version:
                raise KnowledgeWorkflowError("VERSION_CONFLICT", "knowledge version has changed")
        elif not title:
            raise KnowledgeWorkflowError("VALIDATION_ERROR", "title is required")
        if operation == "create" and not content:
            raise KnowledgeWorkflowError("VALIDATION_ERROR", "content is required")

        if operation == "create":
            values: dict[str, Any] = {
                "knowledge_id": f"kn_{uuid4().hex[:16]}",
                "tenant_id": tenant_id,
                "shop_ids": _scope_ids(request.get("shop_ids")),
                "product_ids": _scope_ids(request.get("product_ids")),
                "kind": request.get("kind") or "unknown",
                "title": title,
                "trigger": str(request.get("trigger") or ""),
                "content": content,
                "notes": str(request.get("notes") or ""),
                "conditions": list(request.get("conditions") or []),
                "constraints": list(request.get("constraints") or []),
                "variables": list(request.get("variables") or []),
                "risk_flags": list(request.get("risk_flags") or []),
                "status": "draft",
                "source": None,
                "version": 1,
                "created_at": datetime.now(UTC),
            }
            for key in ("application_mode", "template_mode", "intent", "layer", "priority", "params"):
                if request.get(key) is not None:
                    values[key] = request[key]
            proposed = KnowledgeUnit(**values)
        else:
            assert base is not None
            update: dict[str, Any] = {}
            for key in _UPDATE_FIELDS:
                value = request.get(key)
                if value is not None:
                    update[key] = value
            for scope_key in ("shop_ids", "product_ids"):
                value = request.get(scope_key)
                if value is not None:
                    update[scope_key] = _scope_ids(value)
            update["title"] = title
            if operation == "update" and "content" not in update:
                update["content"] = base.content
            proposed = base.model_copy(
                update={**update, "status": "draft" if operation == "update" else "archived"}
            )

        proposal = {
            "proposal_id": f"knp_{uuid4().hex}",
            "tenant_id": tenant_id,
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
        """Approve a proposal and publish the resulting knowledge version.

        ``store.add_knowledge`` owns version numbering (content changes bump by
        one, unchanged content keeps version); never pre-increment here.
        """

        proposal = self.store.get_knowledge_proposal(proposal_id)
        if proposal is None:
            raise KnowledgeWorkflowError("NOT_FOUND", "proposal not found")
        if proposal["status"] != "proposed":
            raise KnowledgeWorkflowError("CONFLICT", "proposal has already been decided")
        proposed = KnowledgeUnit.model_validate_json(proposal["proposed_payload"])
        expected_version = proposal.get("expected_version")
        if proposal["operation"] == "create":
            proposed = proposed.model_copy(update={"status": "published"})
        elif proposal["operation"] == "update":
            base = self.store.get_knowledge(str(proposal["base_knowledge_id"]))
            if base is None:
                raise KnowledgeWorkflowError("NOT_FOUND", "base knowledge not found")
            if expected_version is not None and int(expected_version) != base.version:
                raise KnowledgeWorkflowError("VERSION_CONFLICT", "knowledge version has changed")
            proposed = proposed.model_copy(update={"status": "published", "source_key": base.source_key})
        else:
            base = self.store.get_knowledge(str(proposal["base_knowledge_id"]))
            if base is None:
                raise KnowledgeWorkflowError("NOT_FOUND", "base knowledge not found")
            proposed = base.model_copy(update={"status": "archived"})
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
        """Approve an already imported draft without changing its content version."""

        unit = self.store.get_knowledge(knowledge_id)
        if unit is None:
            raise KnowledgeWorkflowError("NOT_FOUND", "knowledge not found")
        if unit.status == "published":
            return unit
        published = unit.model_copy(update={"status": "published"})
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
