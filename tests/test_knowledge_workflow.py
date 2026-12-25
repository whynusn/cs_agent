"""Knowledge proposal workflow tests (isolated per-test SQLite store)."""

from __future__ import annotations

import asyncio
from collections.abc import Iterator
from uuid import uuid4

import pytest
from fastapi.testclient import TestClient

from cs_agent.api.deps import get_store
from cs_agent.decision.hybrid import HybridDecisionService
from cs_agent.main import app
from cs_agent.schemas import DecisionRequest
from cs_agent.storage.sqlite import SQLiteStore


@pytest.fixture
def isolated_store(tmp_path, monkeypatch) -> Iterator[SQLiteStore]:
    store = SQLiteStore(tmp_path / f"workflow-{uuid4().hex}.sqlite3")
    monkeypatch.setitem(app.dependency_overrides, get_store, lambda: store)
    try:
        yield store
    finally:
        app.dependency_overrides.pop(get_store, None)


def _client() -> TestClient:
    return TestClient(app)


def _create_payload() -> dict:
    marker = uuid4().hex[:8]
    return {
        "operation": "create",
        "kind": "template",
        "title": "测试知识提案",
        "trigger": "测试触发词",
        "content": "测试知识内容",
        "notes": "测试备注",
        "conditions": ["测试条件"],
        "constraints": ["测试约束"],
        "variables": [],
        "risk_flags": [],
        "reason": "TDD 测试创建",
        "payload": {"marker": marker},
    }


def test_proposal_preserves_shop_and_product_scope(isolated_store: SQLiteStore):
    client = _client()
    marker = uuid4().hex[:8]
    payload = _create_payload()
    payload.update(
        {
            "title": f"范围知识-{marker}",
            "trigger": f"范围触发-{marker}",
            "shop_ids": ["shop-1"],
            "product_ids": ["sku-1"],
        }
    )
    created = client.post("/v1/knowledge/proposals", json=payload).json()
    assert created["proposed_payload"]["shop_ids"] == ["shop-1"]
    assert created["proposed_payload"]["product_ids"] == ["sku-1"]
    approved = client.post(f"/v1/knowledge/proposals/{created['proposal_id']}/approve")
    assert approved.status_code == 200
    items = client.get("/v1/knowledge", params={"status": "published"}).json()["items"]
    item = next(item for item in items if item["title"] == f"范围知识-{marker}")
    assert item["shop_ids"] == ["shop-1"]
    assert item["product_ids"] == ["sku-1"]


def test_create_approve_and_reject_proposals(isolated_store: SQLiteStore):
    client = _client()
    created = client.post("/v1/knowledge/proposals", json=_create_payload())
    assert created.status_code == 200
    proposal = created.json()
    assert proposal["status"] == "proposed"
    assert proposal["operation"] == "create"

    approved = client.post(f"/v1/knowledge/proposals/{proposal['proposal_id']}/approve")
    assert approved.status_code == 200
    assert approved.json()["status"] == "approved"

    rejected_payload = _create_payload()
    rejected_payload["title"] = "测试拒绝提案"
    rejected = client.post("/v1/knowledge/proposals", json=rejected_payload)
    assert rejected.status_code == 200
    rejected_id = rejected.json()["proposal_id"]
    reject = client.post(f"/v1/knowledge/proposals/{rejected_id}/reject", json={"reason": "测试拒绝"})
    assert reject.status_code == 200
    assert reject.json()["status"] == "rejected"

    proposals = client.get("/v1/knowledge/proposals").json()["items"]
    statuses = {item["proposal_id"]: item["status"] for item in proposals}
    assert statuses[proposal["proposal_id"]] == "approved"
    assert statuses[rejected_id] == "rejected"


def test_approved_proposal_enters_published_knowledge(isolated_store: SQLiteStore):
    client = _client()
    payload = _create_payload()
    payload["title"] = "发布流程测试知识"
    payload["content"] = "发布流程测试内容"
    proposal = client.post("/v1/knowledge/proposals", json=payload).json()
    approved = client.post(f"/v1/knowledge/proposals/{proposal['proposal_id']}/approve").json()
    assert approved["applied_knowledge_id"]

    items = client.get("/v1/knowledge", params={"status": "published"}).json()["items"]
    assert any(item["title"] == "发布流程测试知识" for item in items)


def test_imported_knowledge_requires_approval_before_decision_use(isolated_store: SQLiteStore):
    client = _client()
    marker = f"仅审批后可用 {uuid4().hex}"
    created = client.post(
        "/v1/knowledge/proposals",
        json={
            "operation": "create",
            "kind": "template",
            "title": marker,
            "trigger": "唯一审批触发词",
            "content": "审批后才应进入检索。",
            "status": "draft",
            "reason": "模拟 Excel 导入草稿",
        },
    )
    assert created.status_code == 200
    proposal = created.json()
    assert proposal["proposed_payload"]["status"] == "draft"
    assert proposal["proposed_payload"]["title"] == marker
    approved_items = client.get("/v1/knowledge", params={"status": "published"}).json()["items"]
    assert not any(item["title"] == marker for item in approved_items)

    approved = client.post(f"/v1/knowledge/proposals/{proposal['proposal_id']}/approve")
    assert approved.status_code == 200
    approved_items = client.get("/v1/knowledge", params={"status": "published"}).json()["items"]
    assert any(item["title"] == marker for item in approved_items)


def test_proposal_approval_is_idempotent_guard(isolated_store: SQLiteStore):
    client = _client()
    payload = _create_payload()
    payload["title"] = "重复审批守卫"
    proposal = client.post("/v1/knowledge/proposals", json=payload).json()
    proposal_id = proposal["proposal_id"]
    assert client.post(f"/v1/knowledge/proposals/{proposal_id}/approve").status_code == 200
    repeat = client.post(f"/v1/knowledge/proposals/{proposal_id}/approve")
    assert repeat.status_code == 409


def test_decision_retrieval_uses_only_approved_knowledge(isolated_store: SQLiteStore):
    marker = uuid4().hex
    proposal = client_post_proposal(
        title=f"未审批知识 {marker}",
        trigger=marker,
        content=f"{marker} 的专属处理规则",
    )
    knowledge_id = proposal["proposed_payload"]["knowledge_id"]
    request = DecisionRequest(
        platform="manual", shop_id="workflow-test", conversation_id=f"conv-{marker}",
        message=marker, order_ids=["order-1"],
    )
    service = HybridDecisionService(isolated_store)
    before = asyncio.run(service.decide(request))
    assert knowledge_id not in before.evidence_ids

    assert _client().post(f"/v1/knowledge/proposals/{proposal['proposal_id']}/approve").status_code == 200
    after = asyncio.run(service.decide(request))
    assert knowledge_id in after.evidence_ids


def client_post_proposal(*, title: str, trigger: str, content: str) -> dict:
    response = _client().post(
        "/v1/knowledge/proposals",
        json={
            "operation": "create", "kind": "template", "title": title,
            "trigger": trigger, "content": content, "status": "draft",
            "reason": "决策检索隔离测试",
        },
    )
    assert response.status_code == 200
    return response.json()
